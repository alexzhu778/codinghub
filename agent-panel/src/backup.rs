use crate::keyring_store;
use crate::models::{AgentKind, BackupRecord};
use crate::providers::antigravity::{
    KEYRING_ACCOUNT as AGY_KEYRING_ACCOUNT, KEYRING_SERVICE as AGY_KEYRING_SERVICE,
    KEYRING_SNAPSHOT_KEY as AGY_KEYRING_SNAPSHOT_KEY,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::fs;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const AGY_KEYRING_BACKUP_FILENAME: &str = "__keyring_gemini_antigravity.json";

pub fn create_backup(
    data_dir: &Path,
    agent: AgentKind,
    reason: &str,
    files: &[PathBuf],
    base_dir: &Path,
) -> Result<BackupRecord> {
    let id = Uuid::new_v4().to_string();
    let short_id = &id[..8];
    let now = Utc::now();
    let timestamp = now.format("%Y%m%dT%H%M%SZ");
    let backup_dir = data_dir
        .join("backups")
        .join(agent.as_str())
        .join(format!("{timestamp}-{short_id}"));

    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("failed to create backup dir {}", backup_dir.display()))?;

    let mut backed_up_files = Vec::new();

    for src in files {
        if !src.exists() || !src.is_file() {
            continue;
        }
        let rel = match src.strip_prefix(base_dir) {
            Ok(r) => r.to_path_buf(),
            Err(_) => src
                .file_name()
                .map(PathBuf::from)
                .context("backup source path has no file name")?,
        };

        validate_relative_path(&rel)?;

        let dst = backup_dir.join(&rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create backup parent {}", parent.display()))?;
        }

        let bytes = fs::read(src)
            .with_context(|| format!("failed to read file for backup: {}", src.display()))?;
        atomic_write_file(&dst, &bytes, true)?;

        backed_up_files.push(rel.to_string_lossy().into_owned());
    }

    if agent == AgentKind::Antigravity {
        match keyring_store::read_go_secret(AGY_KEYRING_SERVICE, AGY_KEYRING_ACCOUNT) {
            Ok(Some(secret_bytes)) => {
                let normalized_bytes = keyring_store::decode_go_keyring_secret(&secret_bytes)
                    .unwrap_or(secret_bytes);
                let dst = backup_dir.join(AGY_KEYRING_BACKUP_FILENAME);
                atomic_write_file(&dst, &normalized_bytes, true)?;
                backed_up_files.push(AGY_KEYRING_SNAPSHOT_KEY.to_string());
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("failed to backup Antigravity GNOME Keyring entry: {e}");
            }
        }
    }

    Ok(BackupRecord {
        id,
        agent,
        reason: reason.to_string(),
        backup_dir: backup_dir.display().to_string(),
        files: backed_up_files,
        created_at: now.to_rfc3339(),
    })
}

pub fn restore_backup(backup: &BackupRecord, user_home: &Path) -> Result<()> {
    let backup_root = Path::new(&backup.backup_dir);
    if !backup_root.exists() {
        bail!("backup directory does not exist: {}", backup_root.display());
    }

    for rel_str in &backup.files {
        if rel_str == AGY_KEYRING_SNAPSHOT_KEY {
            let src = backup_root.join(AGY_KEYRING_BACKUP_FILENAME);
            if !src.exists() {
                bail!("backup keyring snapshot missing: {}", src.display());
            }
            let bytes = fs::read(&src)
                .with_context(|| format!("failed to read backup keyring file {}", src.display()))?;
            if let Err(err) =
                keyring_store::write_go_secret(AGY_KEYRING_SERVICE, AGY_KEYRING_ACCOUNT, &bytes)
            {
                if keyring_store::is_desktop_keyring_required(&err) {
                    return Err(err);
                }
                tracing::warn!(
                    "GNOME Keyring unavailable while restoring backup {}: {err}",
                    backup.id
                );
            }
            continue;
        }

        let rel = Path::new(rel_str);
        validate_relative_path(rel)?;

        let src = backup_root.join(rel);
        if !src.exists() {
            bail!("backup file missing: {}", src.display());
        }
        let dst = user_home.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create target parent {}", parent.display()))?;
        }
        let bytes =
            fs::read(&src).with_context(|| format!("failed to read backup file {}", src.display()))?;
        let is_secret = is_sensitive_filename(rel);
        atomic_write_file(&dst, &bytes, is_secret)?;
    }

    Ok(())
}

pub fn atomic_write_file(path: &Path, bytes: &[u8], mode_0600: bool) -> Result<()> {
    let parent = path.parent().context("target file has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_name = format!(".{file_name}.tmp.{}.{}", std::process::id(), Uuid::new_v4().simple());
    let tmp_path = parent.join(tmp_name);

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = if mode_0600 { 0o600 } else { 0o644 };
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(mode)
            .open(&tmp_path)
            .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        fs::write(&tmp_path, bytes)?;
    }

    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to rename {} -> {}", tmp_path.display(), path.display()))?;
    Ok(())
}

fn validate_relative_path(rel: &Path) -> Result<()> {
    if rel.is_absolute() {
        bail!("refusing absolute path in backup: {}", rel.display());
    }
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("invalid path component in backup: {}", rel.display());
            }
        }
    }
    Ok(())
}

fn is_sensitive_filename(rel: &Path) -> bool {
    let name = rel
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    matches!(
        name,
        ".credentials.json"
            | "auth.json"
            | "oauth_creds.json"
            | ".env"
            | ".claude.json"
            | "antigravity-oauth-token"
            | "jetski-standalone-oauth-token"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keyring_store;
    use crate::keyring_store::test_support::use_fake_keyring;
    use tempfile::tempdir;

    #[test]
    fn backup_and_restore_roundtrip() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();

        let creds = claude_dir.join(".credentials.json");
        let settings = claude_dir.join("settings.json");
        fs::write(&creds, br#"{"token":"old-secret"}"#).unwrap();
        fs::write(&settings, br#"{"theme":"dark"}"#).unwrap();

        let record = create_backup(
            &data_dir,
            AgentKind::Claude,
            "activate_profile",
            &[creds.clone(), settings.clone(), claude_dir.join("missing.json")],
            &home,
        )
        .unwrap();

        assert_eq!(record.files.len(), 2);

        // Overwrite live files
        fs::write(&creds, br#"{"token":"new-secret"}"#).unwrap();
        fs::write(&settings, br#"{"theme":"light"}"#).unwrap();

        restore_backup(&record, &home).unwrap();
        assert_eq!(fs::read_to_string(&creds).unwrap(), r#"{"token":"old-secret"}"#);
        assert_eq!(fs::read_to_string(&settings).unwrap(), r#"{"theme":"dark"}"#);
    }

    #[test]
    fn antigravity_backup_and_restore_includes_keyring() {
        let tmp = tempdir().unwrap();
        let _kr = use_fake_keyring(&tmp.path().join("fake_keyring"));
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        let app_dir = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&app_dir).unwrap();

        let settings = app_dir.join("settings.json");
        fs::write(&settings, br#"{"theme":"dark"}"#).unwrap();

        let old_kr = br#"{"token":{"refresh_token":"old-rt"}}"#;
        keyring_store::write_go_secret(AGY_KEYRING_SERVICE, AGY_KEYRING_ACCOUNT, old_kr).unwrap();

        let record = create_backup(
            &data_dir,
            AgentKind::Antigravity,
            "activate_profile",
            &[settings.clone()],
            &home,
        )
        .unwrap();

        assert!(record.files.contains(&AGY_KEYRING_SNAPSHOT_KEY.to_string()));
        assert!(Path::new(&record.backup_dir)
            .join(AGY_KEYRING_BACKUP_FILENAME)
            .exists());

        // Overwrite keyring and settings
        keyring_store::write_go_secret(
            AGY_KEYRING_SERVICE,
            AGY_KEYRING_ACCOUNT,
            br#"{"token":{"refresh_token":"new-rt"}}"#,
        )
        .unwrap();
        fs::write(&settings, br#"{"theme":"light"}"#).unwrap();

        restore_backup(&record, &home).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), r#"{"theme":"dark"}"#);
        let restored_kr =
            keyring_store::read_go_secret(AGY_KEYRING_SERVICE, AGY_KEYRING_ACCOUNT)
                .unwrap()
                .unwrap();
        assert_eq!(restored_kr, old_kr);
    }
}
