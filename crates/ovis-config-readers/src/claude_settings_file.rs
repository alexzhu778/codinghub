//! Port of `server/claude-settings-file.ts`.
//!
//! Writes Claude Code's inline `--settings` JSON to a SHA-256-named cache file with symlink/TOCTOU
//! verification on every directory component and file handle.

use std::collections::HashMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use thiserror::Error;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(unix)]
const O_NONBLOCK: i32 = libc::O_NONBLOCK;
#[cfg(unix)]
const O_NOFOLLOW: i32 = libc::O_NOFOLLOW;

#[derive(Debug, Error)]
pub enum SettingsFileError {
    #[error("Claude settings cache directory changed")]
    DirectoryChanged,
    #[error("Redirected Claude settings cache directory")]
    RedirectedDirectory,
    #[error("Redirected Claude settings cache entry")]
    RedirectedEntry,
    #[error("Non-regular Claude settings cache entry")]
    NonRegularEntry,
    #[error("Claude settings cache entry changed")]
    EntryChanged,
    #[error("Claude settings cache write changed")]
    WriteChanged,
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// Optional filesystem hooks allowing tests to simulate races and Windows-style `EPERM`/`EBUSY`.
pub trait SettingsFsOps {
    fn open_read(&self, path: &Path) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(O_NOFOLLOW | O_NONBLOCK);
        }
        opts.open(path)
    }

    fn open_create_new(&self, path: &Path) -> io::Result<File> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(O_NOFOLLOW);
        }
        opts.open(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn temp_suffix(&self) -> String {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{seq:016x}")
    }
}

/// Default real-filesystem implementation of [`SettingsFsOps`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultFsOps;

impl SettingsFsOps for DefaultFsOps {}

/// Where the files go: `ovis/claude settings` under `%LOCALAPPDATA%` (or `<home>/AppData/Local`).
pub fn claude_settings_dir(env: &HashMap<String, String>, home: &str) -> String {
    let base = env
        .get("LOCALAPPDATA")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join("AppData").join("Local"));
    base.join("ovis")
        .join("claude settings")
        .to_string_lossy()
        .into_owned()
}

/// Claude Code's own test for reading a `--settings` value as JSON rather than as a file's path.
pub fn is_inline_json(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with('{') && trimmed.ends_with('}')
}

/// `args` with each inline JSON `--settings` value (`--settings <json>` or `--settings=<json>`)
/// replaced by the path `write` gives a file holding that text. Every other argument is kept, and
/// nothing after a bare `--` is read as a flag.
pub fn settings_file_args<F>(args: &[String], mut write: F) -> Vec<String>
where
    F: FnMut(&str) -> String,
{
    let mut rewritten = Vec::with_capacity(args.len());
    let mut at = 0;
    while at < args.len() {
        let arg = &args[at];
        if arg == "--" {
            rewritten.extend_from_slice(&args[at..]);
            break;
        }
        if arg == "--settings" && at + 1 < args.len() {
            at += 1;
            let value = &args[at];
            rewritten.push(arg.clone());
            if is_inline_json(value) {
                rewritten.push(write(value));
            } else {
                rewritten.push(value.clone());
            }
        } else if let Some(rest) = arg.strip_prefix("--settings=")
            && is_inline_json(rest)
        {
            rewritten.push(format!("--settings={}", write(rest)));
        } else {
            rewritten.push(arg.clone());
        }
        at += 1;
    }
    rewritten
}

/// Fallible variant of [`settings_file_args`].
pub fn try_settings_file_args<F, E>(args: &[String], mut write: F) -> Result<Vec<String>, E>
where
    F: FnMut(&str) -> Result<String, E>,
{
    let mut rewritten = Vec::with_capacity(args.len());
    let mut at = 0;
    while at < args.len() {
        let arg = &args[at];
        if arg == "--" {
            rewritten.extend_from_slice(&args[at..]);
            break;
        }
        if arg == "--settings" && at + 1 < args.len() {
            at += 1;
            let value = &args[at];
            rewritten.push(arg.clone());
            if is_inline_json(value) {
                rewritten.push(write(value)?);
            } else {
                rewritten.push(value.clone());
            }
        } else if let Some(rest) = arg.strip_prefix("--settings=")
            && is_inline_json(rest)
        {
            rewritten.push(format!("--settings={}", write(rest)?));
        } else {
            rewritten.push(arg.clone());
        }
        at += 1;
    }
    Ok(rewritten)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileId {
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
fn file_id(meta: &Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

#[cfg(not(unix))]
fn file_id(_meta: &Metadata) -> FileId {
    FileId { dev: 0, ino: 1 }
}

/// Lexically resolves `path` against `current_dir` without following symlinks (like Node's `path.resolve`).
fn resolve_lexical(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    Ok(out)
}

struct DirGuard {
    folders: Vec<(PathBuf, FileId)>,
}

impl DirGuard {
    fn create(dir: &Path) -> Result<Self, SettingsFileError> {
        let absolute = resolve_lexical(dir)?;
        let mut folder = PathBuf::new();
        let mut folders: Vec<(PathBuf, FileId)> = Vec::new();

        for comp in absolute.components() {
            match comp {
                Component::Prefix(p) => {
                    folder.push(p.as_os_str());
                    continue;
                }
                Component::RootDir => {
                    folder.push(comp.as_os_str());
                    continue;
                }
                Component::CurDir | Component::ParentDir => continue,
                Component::Normal(part) => {
                    check_folders(&folders)?;
                    folder.push(part);
                    create_dir_0700(&folder)?;
                    let stat = fs::symlink_metadata(&folder)?;
                    if !stat.is_dir() || stat.file_type().is_symlink() {
                        return Err(SettingsFileError::RedirectedDirectory);
                    }
                    folders.push((folder.clone(), file_id(&stat)));
                }
            }
        }
        Ok(Self { folders })
    }

    fn check(&self) -> Result<(), SettingsFileError> {
        check_folders(&self.folders)
    }
}

fn check_folders(folders: &[(PathBuf, FileId)]) -> Result<(), SettingsFileError> {
    for (path, id) in folders {
        let now = fs::symlink_metadata(path)?;
        if !now.is_dir() || now.file_type().is_symlink() || file_id(&now) != *id {
            return Err(SettingsFileError::DirectoryChanged);
        }
    }
    Ok(())
}

fn create_dir_0700(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn holds<O: SettingsFsOps>(
    path: &Path,
    text: &str,
    dir_guard: &DirGuard,
    ops: &O,
) -> Result<bool, SettingsFileError> {
    dir_guard.check()?;
    let named = fs::symlink_metadata(path)?;
    if !named.is_file() || named.file_type().is_symlink() {
        return Err(SettingsFileError::RedirectedEntry);
    }
    let named_id = file_id(&named);

    let mut file = ops.open_read(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(SettingsFileError::NonRegularEntry);
    }
    let opened_id = file_id(&opened);

    let again = fs::symlink_metadata(path)?;
    dir_guard.check()?;
    if opened_id.ino == 0
        || opened_id != named_id
        || !again.is_file()
        || file_id(&again) != opened_id
    {
        return Err(SettingsFileError::EntryChanged);
    }

    let mut content = String::new();
    file.read_to_string(&mut content)?;

    let after = fs::symlink_metadata(path)?;
    dir_guard.check()?;
    if !after.is_file() || file_id(&after) != opened_id {
        return Err(SettingsFileError::EntryChanged);
    }
    Ok(content == text)
}

fn write_new<O: SettingsFsOps>(
    file_path: &Path,
    json: &str,
    dir_guard: &DirGuard,
    ops: &O,
) -> Result<(), SettingsFileError> {
    dir_guard.check()?;
    let mut file = ops.open_create_new(file_path)?;
    dir_guard.check()?;
    let opened = file.metadata()?;
    let named = fs::symlink_metadata(file_path)?;
    if !opened.is_file() || !named.is_file() || file_id(&opened) != file_id(&named) {
        return Err(SettingsFileError::EntryChanged);
    }
    file.write_all(json.as_bytes())?;
    Ok(())
}

/// Computes lowercase SHA-256 hex digest of `text`.
pub fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// The path of a file in `dir` holding `json` (or other text, under another `suffix`), named by its sha256.
pub fn settings_file(json: &str, dir: &Path, suffix: &str) -> Result<PathBuf, SettingsFileError> {
    settings_file_with_ops(json, dir, suffix, &DefaultFsOps)
}

/// Variant of [`settings_file`] accepting custom [`SettingsFsOps`] hooks.
pub fn settings_file_with_ops<O: SettingsFsOps>(
    json: &str,
    dir: &Path,
    suffix: &str,
    ops: &O,
) -> Result<PathBuf, SettingsFileError> {
    let resolved_dir = resolve_lexical(dir)?;
    let path = resolved_dir.join(format!("{}{}", sha256_hex(json), suffix));
    let dir_guard = DirGuard::create(&resolved_dir)?;

    match write_new(&path, json, &dir_guard, ops) {
        Ok(()) => {
            if !holds(&path, json, &dir_guard, ops)? {
                return Err(SettingsFileError::WriteChanged);
            }
            return Ok(path);
        }
        Err(SettingsFileError::Io(ref err)) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }

    if holds(&path, json, &dir_guard, ops)? {
        return Ok(path);
    }

    let temporary = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        ops.temp_suffix()
    ));

    let replace_result: Result<(), SettingsFileError> = (|| {
        write_new(&temporary, json, &dir_guard, ops)?;
        dir_guard.check()?;
        // Refuse an entry changed to a link while its replacement was being written.
        let _ = holds(&path, json, &dir_guard, ops)?;
        ops.rename(&temporary, &path)?;
        Ok(())
    })();

    if let Err(err) = replace_result {
        let _ = ops.remove_file(&temporary);
        if !holds(&path, json, &dir_guard, ops)? {
            return Err(err);
        }
    }

    if !holds(&path, json, &dir_guard, ops)? {
        return Err(SettingsFileError::WriteChanged);
    }
    Ok(path)
}

/// `args` as herdr's `agent.start` should get them for a `kind` agent on `platform`.
pub fn agent_start_args(kind: &str, args: &[String], platform: &str, dir: &Path) -> Vec<String> {
    agent_start_args_with_ops(kind, args, platform, dir, &DefaultFsOps, |msg| {
        eprintln!("{msg}");
    })
}

/// Variant of [`agent_start_args`] with custom [`SettingsFsOps`] and error-log sink.
pub fn agent_start_args_with_ops<O, L>(
    kind: &str,
    args: &[String],
    platform: &str,
    dir: &Path,
    ops: &O,
    mut on_error: L,
) -> Vec<String>
where
    O: SettingsFsOps,
    L: FnMut(String),
{
    if platform != "win32" || kind != "claude" {
        return args.to_vec();
    }
    match try_settings_file_args(args, |json| {
        settings_file_with_ops(json, dir, ".json", ops).map(|p| p.to_string_lossy().into_owned())
    }) {
        Ok(rewritten) => rewritten,
        Err(err) => {
            on_error(format!("claude --settings file: {err}"));
            args.to_vec()
        }
    }
}
