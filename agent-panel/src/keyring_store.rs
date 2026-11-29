use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::fs;
use std::path::{Path, PathBuf};

pub const FAKE_KEYRING_ENV: &str = "AGENT_PANEL_FAKE_KEYRING_DIR";
const GO_KEYRING_BASE64_PREFIX: &str = "go-keyring-base64:";

fn fake_root() -> Option<PathBuf> {
    std::env::var_os(FAKE_KEYRING_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn validate_go_keyring_ref(service: &str, account: &str) -> Result<()> {
    if service.is_empty()
        || account.is_empty()
        || service.chars().chain(account.chars()).any(char::is_control)
    {
        bail!("Go keyring service and account must be non-empty and contain no control characters");
    }
    Ok(())
}

fn fake_secret_path(root: &Path, service: &str, account: &str) -> Result<PathBuf> {
    for part in [service, account] {
        if part.contains('/') || part.contains('\\') || part.contains("..") {
            bail!("invalid fake keyring component: {part}");
        }
    }
    Ok(root.join(format!("{service}__{account}.secret")))
}

fn trim_ascii_whitespace_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|idx| idx + 1)
        .unwrap_or(start);
    if start >= end {
        &[]
    } else {
        &bytes[start..end]
    }
}

/// Decode a Go keyring secret: if prefixed with `go-keyring-base64:`, base64-decode it;
/// otherwise trim leading/trailing whitespace and return the raw bytes.
pub fn decode_go_keyring_secret(bytes: &[u8]) -> Result<Vec<u8>> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim();
        if let Some(encoded) = trimmed.strip_prefix(GO_KEYRING_BASE64_PREFIX) {
            return STANDARD
                .decode(encoded.trim())
                .context("invalid go-keyring-base64 secret payload");
        }
        return Ok(trimmed.as_bytes().to_vec());
    }
    Ok(trim_ascii_whitespace_bytes(bytes).to_vec())
}

#[cfg(all(target_os = "linux", not(test)))]
const KEYRING_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(all(target_os = "linux", not(test)))]
fn run_with_timeout<T, F>(op_name: &'static str, f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(KEYRING_OP_TIMEOUT) {
        Ok(res) => res,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            bail!(
                "GNOME Keyring {op_name} timed out after {}s (keyring may be locked)",
                KEYRING_OP_TIMEOUT.as_secs()
            )
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            bail!("GNOME Keyring {op_name} worker terminated unexpectedly")
        }
    }
}

#[cfg(all(target_os = "linux", not(test)))]
fn go_collection(
    ss: &dbus_secret_service::SecretService,
) -> Result<dbus_secret_service::Collection<'_>> {
    if let Some(collection) = ss
        .get_all_collections()?
        .into_iter()
        .find(|collection| collection.path == "/org/freedesktop/secrets/collection/login")
    {
        return Ok(collection);
    }
    ss.get_default_collection()
        .context("could not find Go keyring's default collection")
}

/// Read a Go-keyring compatible secret from `AGENT_PANEL_FAKE_KEYRING_DIR` (if set)
/// or Linux GNOME Keyring / Secret Service.
///
/// NOTE: Synchronous D-Bus call — inside async handlers, use `read_go_secret_async` or
/// `tokio::task::spawn_blocking`. Never triggers an interactive unlock prompt when the
/// keyring is locked; instead returns a fast error so callers can fall back to file storage.
pub fn read_go_secret(service: &str, account: &str) -> Result<Option<Vec<u8>>> {
    validate_go_keyring_ref(service, account)?;
    if let Some(root) = fake_root() {
        let path = fake_secret_path(&root, service, account)?;
        if !path.exists() {
            return Ok(None);
        }
        let bytes = fs::read(&path)
            .with_context(|| format!("failed to read fake keyring secret {}", path.display()))?;
        return Ok(Some(bytes));
    }

    // Never touch the host's real GNOME Keyring during unit tests unless explicitly
    // routed to AGENT_PANEL_FAKE_KEYRING_DIR.
    #[cfg(test)]
    {
        return Ok(None);
    }

    #[cfg(all(target_os = "linux", not(test)))]
    {
        let service_owned = service.to_string();
        let account_owned = account.to_string();
        run_with_timeout("read", move || {
            use dbus_secret_service::{EncryptionType, SecretService};
            use std::collections::HashMap;

            let ss = SecretService::connect(EncryptionType::Dh)
                .context("failed to connect to Linux Secret Service (D-Bus)")?;
            let collection = go_collection(&ss)?;
            if collection
                .is_locked()
                .context("failed to check GNOME Keyring lock state")?
            {
                bail!("GNOME Keyring collection is locked");
            }
            let items = collection.search_items(HashMap::from([
                ("service", service_owned.as_str()),
                ("username", account_owned.as_str()),
            ]))?;
            match items.into_iter().next() {
                Some(item) => {
                    if item
                        .is_locked()
                        .context("failed to check GNOME Keyring item lock state")?
                    {
                        bail!("GNOME Keyring item is locked");
                    }
                    let secret = item
                        .get_secret()
                        .context("failed to read GNOME Keyring item secret")?;
                    Ok(Some(secret))
                }
                None => Ok(None),
            }
        })
    }

    #[cfg(all(not(target_os = "linux"), not(test)))]
    {
        bail!("Go keyring Secret Service is only supported on Linux")
    }
}

/// Write a Go-keyring compatible secret into `AGENT_PANEL_FAKE_KEYRING_DIR` (if set)
/// or Linux GNOME Keyring / Secret Service.
///
/// NOTE: Synchronous D-Bus call — inside async handlers, use `write_go_secret_async` or
/// `tokio::task::spawn_blocking`. Never blocks on an interactive unlock dialog when the
/// keyring is locked.
pub fn write_go_secret(service: &str, account: &str, secret: &[u8]) -> Result<()> {
    validate_go_keyring_ref(service, account)?;
    if let Some(root) = fake_root() {
        let path = fake_secret_path(&root, service, account)?;
        return crate::backup::atomic_write_file(&path, secret, true);
    }

    // Never touch the host's real GNOME Keyring during unit tests unless explicitly
    // routed to AGENT_PANEL_FAKE_KEYRING_DIR.
    #[cfg(test)]
    {
        let _ = secret;
        return Ok(());
    }

    #[cfg(all(target_os = "linux", not(test)))]
    {
        let service_owned = service.to_string();
        let account_owned = account.to_string();
        let secret_owned = secret.to_vec();
        run_with_timeout("write", move || {
            use dbus_secret_service::{EncryptionType, SecretService};
            use std::collections::HashMap;

            let ss = SecretService::connect(EncryptionType::Dh)
                .context("failed to connect to Linux Secret Service (D-Bus)")?;
            let collection = go_collection(&ss)?;
            if collection
                .is_locked()
                .context("failed to check GNOME Keyring lock state")?
            {
                bail!("GNOME Keyring collection is locked");
            }
            let attributes = HashMap::from([
                ("service", service_owned.as_str()),
                ("username", account_owned.as_str()),
            ]);
            let items = collection.search_items(attributes.clone())?;
            match items.into_iter().next() {
                Some(item) => {
                    if item
                        .is_locked()
                        .context("failed to check GNOME Keyring item lock state")?
                    {
                        bail!("GNOME Keyring item is locked");
                    }
                    item.set_secret(&secret_owned, "text/plain; charset=utf-8")
                        .context("failed to update GNOME Keyring item secret")?;
                }
                None => {
                    collection
                        .create_item(
                            &format!("Password for '{account_owned}' on '{service_owned}'"),
                            attributes,
                            &secret_owned,
                            true,
                            "text/plain; charset=utf-8",
                        )
                        .context("failed to create GNOME Keyring item")?;
                }
            }
            Ok(())
        })
    }

    #[cfg(all(not(target_os = "linux"), not(test)))]
    {
        let _ = secret;
        bail!("Go keyring Secret Service is only supported on Linux")
    }
}

pub fn has_dbus_session() -> bool {
    if fake_root().is_some() {
        return true;
    }
    if let Some(addr) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        return !addr.is_empty();
    }
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() && PathBuf::from(xdg).join("bus").exists() {
            return true;
        }
    }
    false
}

/// Returns `true` when a keyring write failure should be treated as fatal (fake keyring active
/// or Linux desktop with an active, unlocked D-Bus Secret Service). Returns `false` in headless,
/// no-D-Bus, locked-keyring, or timed-out environments so callers can log a warning and fall back
/// to file storage (matching `agy` CLI's own fallback behavior).
pub fn is_desktop_keyring_required(err: &anyhow::Error) -> bool {
    if fake_root().is_some() {
        return true;
    }
    if !has_dbus_session() {
        return false;
    }
    let msg = format!("{err:#}").to_ascii_lowercase();
    let soft_fallback = msg.contains("serviceunknown")
        || msg.contains("namehasnoowner")
        || msg.contains("org.freedesktop.secrets was not provided")
        || msg.contains("no such file or directory")
        || msg.contains("is locked")
        || msg.contains("timed out");
    !soft_fallback
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::FAKE_KEYRING_ENV;
    use std::ffi::OsString;
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard};

    static FAKE_KEYRING_LOCK: Mutex<()> = Mutex::new(());

    pub struct FakeKeyringGuard {
        _lock: MutexGuard<'static, ()>,
        prev: Option<OsString>,
    }

    impl Drop for FakeKeyringGuard {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(FAKE_KEYRING_ENV, v),
                None => std::env::remove_var(FAKE_KEYRING_ENV),
            }
        }
    }

    pub fn use_fake_keyring(dir: &Path) -> FakeKeyringGuard {
        let lock = FAKE_KEYRING_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::fs::create_dir_all(dir).expect("create fake keyring dir");
        let prev = std::env::var_os(FAKE_KEYRING_ENV);
        std::env::set_var(FAKE_KEYRING_ENV, dir);
        FakeKeyringGuard { _lock: lock, prev }
    }

    pub fn clear_fake_keyring() -> FakeKeyringGuard {
        let lock = FAKE_KEYRING_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os(FAKE_KEYRING_ENV);
        std::env::remove_var(FAKE_KEYRING_ENV);
        FakeKeyringGuard { _lock: lock, prev }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use tempfile::tempdir;

    #[test]
    fn decode_go_keyring_secret_handles_base64_and_plain() {
        let json = br#"{"token":{"refresh_token":"rt-123"}}"#;
        let encoded = format!("  go-keyring-base64:{}  \n", STANDARD.encode(json));
        let decoded = decode_go_keyring_secret(encoded.as_bytes()).unwrap();
        assert_eq!(decoded, json);

        let plain = b"  {\"token\":{\"access_token\":\"at-1\"}} \n";
        let decoded_plain = decode_go_keyring_secret(plain).unwrap();
        assert_eq!(decoded_plain, br#"{"token":{"access_token":"at-1"}}"#);
    }

    #[test]
    fn fake_keyring_roundtrip_and_isolation() {
        let tmp = tempdir().unwrap();
        let _guard = test_support::use_fake_keyring(tmp.path());

        assert_eq!(read_go_secret("gemini", "antigravity").unwrap(), None);

        let secret = br#"{"token":{"access_token":"at","refresh_token":"rt"}}"#;
        write_go_secret("gemini", "antigravity", secret).unwrap();

        let secret_file = tmp.path().join("gemini__antigravity.secret");
        assert!(secret_file.exists());
        assert_eq!(
            read_go_secret("gemini", "antigravity").unwrap().as_deref(),
            Some(secret.as_slice())
        );
    }

    #[test]
    fn rejects_control_chars_and_empty_names() {
        assert!(read_go_secret("", "antigravity").is_err());
        assert!(write_go_secret("gemini", "bad\nname", b"x").is_err());
    }

    #[test]
    fn locked_or_timed_out_keyring_allows_soft_fallback() {
        let _guard = test_support::clear_fake_keyring();
        let locked_err = anyhow::anyhow!("GNOME Keyring collection is locked");
        assert!(!is_desktop_keyring_required(&locked_err));

        let timeout_err = anyhow::anyhow!("GNOME Keyring write timed out after 2s");
        assert!(!is_desktop_keyring_required(&timeout_err));
    }
}
