//! C750-grade Unix Domain Socket safety guard for `codinghub-ovisd`:
//! 1. Hard-refuses touching host `/run/user/<uid>/codinghub-*` when `CODINGHUB_TEST=1`
//!    or `$HOME` differs from the real system account home looked up by `getuid()` + `/etc/passwd`.
//! 2. Connect-probes any existing socket before unlinking; refuses to hijack a live listener.
//! 3. Records `(dev, ino)` after bind and unlinks on `Drop` ONLY if `(dev, ino)` still matches.

use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub struct UnixSocketGuard {
    path: PathBuf,
    owned_id: Option<(u64, u64)>,
}

impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let Some((expected_dev, expected_ino)) = self.owned_id else {
                return;
            };
            if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
                if meta.dev() == expected_dev && meta.ino() == expected_ino {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }
}

fn is_temp_path(p: &Path) -> bool {
    let raw = p.to_string_lossy();
    raw.starts_with("/tmp/") || raw.starts_with("/var/tmp/")
}

#[cfg(unix)]
fn parse_passwd_home_for_uid(passwd_content: &str, uid: u32) -> Option<PathBuf> {
    let uid_str = uid.to_string();
    for line in passwd_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let _user = fields.next()?;
        let _pw = fields.next()?;
        let entry_uid = fields.next()?;
        let _gid = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        if entry_uid == uid_str && !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    None
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(unix)]
fn system_account_home_dir() -> Option<PathBuf> {
    let uid = current_uid();
    let content = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd_home_for_uid(&content, uid)
}

pub fn assert_isolated_unix_socket_if_test(sock_path: &Path) -> Result<()> {
    let test_mode = std::env::var("CODINGHUB_TEST").ok().as_deref() == Some("1");
    let raw = sock_path.to_string_lossy();
    let is_run_user_codinghub = raw.starts_with("/run/user/") && raw.contains("/codinghub-");
    if test_mode && !is_temp_path(sock_path) {
        anyhow::bail!(
            "[CODINGHUB_TEST_GUARD] CODINGHUB_TEST=1 refuses non-temp unix socket: {}",
            sock_path.display()
        );
    }
    #[cfg(unix)]
    if is_run_user_codinghub || system_account_home_dir().is_some_and(|sh| sock_path.starts_with(sh.join(".local/state/codinghub/run"))) {
        if let (Ok(eh), Some(sh)) = (std::env::var("HOME"), system_account_home_dir()) {
            let trimmed = eh.trim();
            if !trimmed.is_empty() && Path::new(trimmed) != sh.as_path() {
                anyhow::bail!(
                    "[CODINGHUB_TEST_GUARD] isolated HOME ({}) != system home ({}) refuses host unix socket: {}",
                    trimmed,
                    sh.display(),
                    sock_path.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn bind_unix_socket_safely(
    sock_path: &Path,
) -> Result<(tokio::net::UnixListener, UnixSocketGuard)> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    assert_isolated_unix_socket_if_test(sock_path)?;
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() || std::fs::symlink_metadata(sock_path).is_ok() {
        match std::os::unix::net::UnixStream::connect(sock_path) {
            Ok(_) => {
                anyhow::bail!(
                    "unix socket {} is already active (live process responded); refusing to unlink or hijack",
                    sock_path.display()
                );
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                let _ = std::fs::remove_file(sock_path);
            }
            Err(err) => {
                anyhow::bail!(
                    "cannot verify existing unix socket {} ({}); refusing to unlink",
                    sock_path.display(),
                    err
                );
            }
        }
    }
    let unix_listener = tokio::net::UnixListener::bind(sock_path)
        .with_context(|| format!("bind unix socket {}", sock_path.display()))?;
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600)).with_context(
        || format!("chmod 0600 on unix socket {}", sock_path.display()),
    )?;
    let owned_id = std::fs::symlink_metadata(sock_path)
        .ok()
        .map(|m| (m.dev(), m.ino()));
    Ok((
        unix_listener,
        UnixSocketGuard {
            path: sock_path.to_path_buf(),
            owned_id,
        },
    ))
}
