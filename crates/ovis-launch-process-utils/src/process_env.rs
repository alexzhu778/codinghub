//! Process environment readers (1:1 port of `server/process-env.ts`).
//!
//! Uses injectable [`ovis_herdr_env::env_traits::CommandRunner`] and `proc_root` path so no host
//! processes are spawned implicitly.

use std::path::Path;

use ovis_herdr_env::env_traits::{CommandRequest, CommandRunner, Platform};

use crate::error::LaunchProcessError;

/// Default timeout in milliseconds for `ps -E` environment inspection.
pub const DEFAULT_PS_TIMEOUT_MS: u64 = 3_000;

/// Reads a Linux process's NUL-delimited `<proc_root>/<pid>/environ` entries.
///
/// Returns `Ok(None)` on non-Linux platforms or when the process/file cannot be read
/// (gone process or permission denied).
pub fn read_linux_environ(
    pid: u32,
    platform: Platform,
    proc_root: &Path,
) -> Result<Option<Vec<String>>, LaunchProcessError> {
    if !platform.is_linux() {
        return Ok(None);
    }
    let path = proc_root.join(pid.to_string()).join("environ");
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text.split('\0').map(str::to_string).collect())),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(LaunchProcessError::io(
            Some(path.display().to_string()),
            err,
        )),
    }
}

/// Looks up `NAME=value` in a NUL-split environment array; returns `None` when absent or empty.
#[must_use]
pub fn env_entry(entries: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let found = entries.iter().find(|entry| entry.starts_with(&prefix))?;
    let val = &found[prefix.len()..];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

/// Reads a process's `ps -E -ww -p <pid> -o command=` line via an injectable [`CommandRunner`].
///
/// Returns `Ok(None)` when `ps` exits non-zero or times out.
pub fn ps_environment_line(
    pid: u32,
    timeout_ms: u64,
    runner: &dyn CommandRunner,
) -> Result<Option<String>, LaunchProcessError> {
    let mut req = CommandRequest::new(
        "/bin/ps",
        vec![
            "-E".to_string(),
            "-ww".to_string(),
            "-p".to_string(),
            pid.to_string(),
            "-o".to_string(),
            "command=".to_string(),
        ],
    );
    req.timeout_ms = Some(timeout_ms);
    let output = runner.run(&req)?;
    if output.timed_out || output.code != Some(0) {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}
