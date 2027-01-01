use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StorePrimitivesError;
use crate::private_state::{
    PrivateStateWrite, create_private_dir_all, io_error_code, random_hex_6_bytes, sync_directory,
};

/// A shared state document on disk: absent, valid JSON, or non-JSON bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum StateDocument {
    Missing,
    Json { value: Value },
    Malformed,
}

/// Injectable filesystem operations for `state_document` (enabling deterministic fault-injection tests).
pub trait StateDocumentOps {
    fn read_bytes(&self, path: &Path) -> io::Result<Vec<u8>> {
        fs::read(path)
    }

    fn mkdir_private(&self, dir: &Path) -> io::Result<()> {
        create_private_dir_all(dir)
    }

    fn chmod_private(&self, path: &Path) -> io::Result<()> {
        #[cfg(unix)]
        {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            Ok(())
        }
    }

    fn hard_link(&self, src: &Path, dst: &Path) -> io::Result<()> {
        fs::hard_link(src, dst)
    }

    fn copy_exclusive(&self, src: &Path, dst: &Path) -> io::Result<()> {
        let mut reader = File::open(src)?;
        let mut open_opts = OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        open_opts.mode(0o600);
        let mut writer = open_opts.open(dst)?;
        io::copy(&mut reader, &mut writer)?;
        Ok(())
    }

    fn flush_existing(&self, path: &Path) -> io::Result<()> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        file.sync_all()
    }

    fn write_exclusive_temp(&self, temp_path: &Path, text: &str) -> io::Result<()> {
        let mut open_opts = OpenOptions::new();
        open_opts.write(true).create_new(true);
        #[cfg(unix)]
        open_opts.mode(0o600);
        let mut file = open_opts.open(temp_path)?;
        let res = (|| -> io::Result<()> {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(err) = res {
            let _ = self.remove_force(temp_path);
            return Err(err);
        }
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn unlink(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn remove_force(&self, path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn sync_dir(&self, dir: &Path) -> PrivateStateWrite {
        sync_directory(dir, current_platform())
    }
}

/// Default filesystem implementation of [`StateDocumentOps`].
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultStateDocumentOps;

impl StateDocumentOps for DefaultStateDocumentOps {}

pub(crate) fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

/// Reads a state document from `path`.
///
/// Returns `Ok(StateDocument::Missing)` on `ENOENT`, `Ok(StateDocument::Malformed)` if the
/// file bytes are not valid UTF-8 JSON, and `Err(StorePrimitivesError::Io(_))` on other I/O errors.
pub fn read_state_document(path: &Path) -> Result<StateDocument, StorePrimitivesError> {
    read_state_document_with_ops(path, &DefaultStateDocumentOps)
}

/// Reads a state document using custom [`StateDocumentOps`].
pub fn read_state_document_with_ops(
    path: &Path,
    ops: &dyn StateDocumentOps,
) -> Result<StateDocument, StorePrimitivesError> {
    let bytes = match ops.read_bytes(path) {
        Ok(b) => b,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(StateDocument::Missing),
        Err(err) => return Err(StorePrimitivesError::Io(err)),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(StateDocument::Malformed);
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(value) => Ok(StateDocument::Json { value }),
        Err(_) => Ok(StateDocument::Malformed),
    }
}

/// Returns `<path>.bad`.
pub fn damaged_copy(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".bad");
    PathBuf::from(os)
}

/// Formats an ISO-8601 timestamp string for safe Windows/POSIX filenames by replacing `:` and `.` with `-`.
pub fn format_corrupt_timestamp(iso_utc: &str) -> String {
    iso_utc.replace([':', '.'], "-")
}

/// Produces the current UTC timestamp in `YYYY-MM-DDTHH:MM:SS.mmmZ` format without external crates.
pub fn current_utc_iso_millis() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Moves a non-JSON document aside to `<path>.corrupt-<timestamp>` (0600), preserving bytes untouched.
pub fn set_aside_damaged_now(path: &Path) -> Result<PathBuf, StorePrimitivesError> {
    let now = current_utc_iso_millis();
    set_aside_damaged(path, &now)
}

/// Moves a non-JSON document aside using an explicit ISO-8601 UTC timestamp string.
pub fn set_aside_damaged(path: &Path, now_iso_utc: &str) -> Result<PathBuf, StorePrimitivesError> {
    set_aside_damaged_with_ops(path, now_iso_utc, &DefaultStateDocumentOps)
}

/// Moves a non-JSON document aside using custom [`StateDocumentOps`].
pub fn set_aside_damaged_with_ops(
    path: &Path,
    now_iso_utc: &str,
    ops: &dyn StateDocumentOps,
) -> Result<PathBuf, StorePrimitivesError> {
    let base_name = format!(
        "{}.corrupt-{}",
        path.display(),
        format_corrupt_timestamp(now_iso_utc)
    );
    let mut aside = PathBuf::from(&base_name);

    let result: Result<(), io::Error> = (|| {
        ops.chmod_private(path)?;
        let mut attempt = 1u32;
        while !keep_as(path, &aside, ops)? {
            if attempt > 99 {
                return Err(io::Error::new(ErrorKind::AlreadyExists, "too many copies"));
            }
            aside = PathBuf::from(format!("{base_name}-{attempt}"));
            attempt += 1;
        }
        if let Err(err) = ops.flush_existing(&aside) {
            let _ = ops.remove_force(&aside);
            return Err(err);
        }
        let dir = path.parent().unwrap_or_else(|| Path::new("."));
        let _ = ops.sync_dir(dir);
        if let Err(err) = ops.unlink(path) {
            let _ = ops.remove_force(&aside);
            return Err(err);
        }
        let _ = ops.sync_dir(dir);
        Ok(())
    })();

    if let Err(err) = result {
        let file = path.file_name().map_or_else(
            || path.display().to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        let target = aside.file_name().map_or_else(
            || aside.display().to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        let reason = io_error_code(&err);
        let message = format!("{file} is not JSON and cannot be set aside as {target} ({reason})");
        return Err(StorePrimitivesError::DamagedPreservationFailed {
            file,
            target,
            reason,
            message,
        });
    }

    Ok(aside)
}

fn keep_as(path: &Path, aside: &Path, ops: &dyn StateDocumentOps) -> io::Result<bool> {
    match ops.hard_link(path, aside) {
        Ok(()) => return Ok(true),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(_) => {}
    }
    match ops.copy_exclusive(path, aside) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err),
    }
    if let Err(err) = ops.chmod_private(aside) {
        let _ = ops.remove_force(aside);
        return Err(err);
    }
    Ok(true)
}

/// Returns `true` iff `path` exists, parses as JSON, and its compact JSON serialization equals `text`.
pub fn holds_document(path: &Path, text: &str) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    serde_json::to_string(&val).is_ok_and(|s| s == text)
}

/// Atomically replaces `path` with `text` via an exclusively created private temporary file.
///
/// When `keep_damaged` is `true`, the existing file at `path` is first chmod'd to `0600` and
/// renamed to `<path>.bad`; if that preservation fails, the write is refused and `path` is left untouched.
pub fn write_state_document(
    path: &Path,
    text: &str,
    keep_damaged: bool,
) -> Result<(), StorePrimitivesError> {
    write_state_document_with_ops(path, text, keep_damaged, &DefaultStateDocumentOps)
}

/// Atomically replaces `path` with `text` using custom [`StateDocumentOps`].
pub fn write_state_document_with_ops(
    path: &Path,
    text: &str,
    keep_damaged: bool,
    ops: &dyn StateDocumentOps,
) -> Result<(), StorePrimitivesError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    ops.mkdir_private(dir)?;

    let temporary = PathBuf::from(format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_hex_6_bytes(&path.to_string_lossy())
    ));

    ops.write_exclusive_temp(&temporary, text)?;

    if keep_damaged {
        let backup = damaged_copy(path);
        let preserve_res = (|| -> io::Result<()> {
            ops.chmod_private(path)?;
            ops.rename(path, &backup)?;
            Ok(())
        })();
        if let Err(err) = preserve_res {
            let _ = ops.remove_force(&temporary);
            let file = path.file_name().map_or_else(
                || path.display().to_string(),
                |s| s.to_string_lossy().into_owned(),
            );
            let target = backup.file_name().map_or_else(
                || backup.display().to_string(),
                |s| s.to_string_lossy().into_owned(),
            );
            let reason = io_error_code(&err);
            let message = format!(
                "Cannot keep the damaged {file} as {target} ({reason}), so it was not replaced"
            );
            return Err(StorePrimitivesError::DamagedPreservationFailed {
                file,
                target,
                reason,
                message,
            });
        }
    }

    if let Err(err) = ops.rename(&temporary, path) {
        let _ = ops.remove_force(&temporary);
        return Err(StorePrimitivesError::Io(err));
    }

    let _ = ops.sync_dir(dir);
    Ok(())
}
