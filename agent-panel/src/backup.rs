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
        restore_base_dir: Some(base_dir.display().to_string()),
    })
}

pub fn restore_backup(backup: &BackupRecord, user_home: &Path) -> Result<()> {
    restore_backup_in(backup, user_home, None)
}

pub fn restore_backup_in(
    backup: &BackupRecord,
    user_home: &Path,
    data_dir: Option<&Path>,
) -> Result<()> {
    let backup_root = Path::new(&backup.backup_dir);
    if !backup_root.exists() {
        bail!("backup directory does not exist: {}", backup_root.display());
    }
    let resolved_data_dir: Option<PathBuf> = data_dir
        .map(PathBuf::from)
        .or_else(|| infer_data_dir_from_backup_dir(backup_root));
    let restore_root = resolve_restore_root(backup, user_home, resolved_data_dir.as_deref())?;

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
        let dst = restore_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create target parent {}", parent.display()))?;
        }
        let bytes =
            fs::read(&src).with_context(|| format!("failed to read backup file {}", src.display()))?;
        atomic_write_file(&dst, &bytes, true)?;
    }

    Ok(())
}

fn allowed_account_api_dir(data_dir: &Path, agent: AgentKind) -> PathBuf {
    // D-104 (C931): 与 config::agent_api_shared_dir 同源定名（此处独立推导须同步）。
    match agent {
        AgentKind::Claude => data_dir.join("claude-accounts").join("account-api"),
        AgentKind::Codex => data_dir.join("codex-accounts").join("account-api"),
        AgentKind::Antigravity => data_dir.join("antigravity-accounts").join("account-api"),
        other => data_dir.join("accounts").join(other.as_str()).join("account-api"),
    }
}

/// 旧根（D-104 改名前）：仅供识别存量备份记录，永不作为写入落点。
fn legacy_account_api_dir(data_dir: &Path, agent: AgentKind) -> Option<PathBuf> {
    match agent {
        AgentKind::Claude | AgentKind::Codex | AgentKind::Antigravity => Some(
            data_dir
                .join("accounts")
                .join(agent.as_str())
                .join("account-api"),
        ),
        _ => None,
    }
}

fn allowed_account_api_dirs(data_dir: &Path, agent: AgentKind) -> Vec<PathBuf> {
    let mut dirs = vec![allowed_account_api_dir(data_dir, agent)];
    if let Some(legacy) = legacy_account_api_dir(data_dir, agent) {
        dirs.push(legacy);
    }
    dirs
}

fn infer_data_dir_from_backup_dir(backup_dir: &Path) -> Option<PathBuf> {
    for ancestor in backup_dir.ancestors() {
        if ancestor.file_name().map(|n| n == "backups").unwrap_or(false) {
            return ancestor.parent().map(Path::to_path_buf);
        }
    }
    None
}

fn normalize_path_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push("/"),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn resolve_restore_root(
    backup: &BackupRecord,
    user_home: &Path,
    data_dir: Option<&Path>,
) -> Result<PathBuf> {
    let Some(raw) = backup
        .restore_base_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(user_home.to_path_buf());
    };
    let normalized = normalize_path_lexically(Path::new(raw));
    if let Some(data_dir) = data_dir {
        let api_dir = normalize_path_lexically(&allowed_account_api_dir(data_dir, backup.agent));
        for allowed in allowed_account_api_dirs(data_dir, backup.agent) {
            let allowed_norm = normalize_path_lexically(&allowed);
            if normalized == allowed_norm || normalized.starts_with(&allowed_norm) {
                // C931/D-104：Claude/Codex 旧根记录只识别不落盘——重映射到新根同相对位置；
                // Antigravity 遗留根保持既有原样返回语义。
                let remap_to_primary = matches!(backup.agent, AgentKind::Claude | AgentKind::Codex)
                    && allowed_norm != api_dir;
                if remap_to_primary {
                    let rel = normalized.strip_prefix(&allowed_norm).unwrap_or(Path::new(""));
                    return Ok(api_dir.join(rel));
                }
                return Ok(normalized);
            }
        }
        let data_norm = normalize_path_lexically(data_dir);
        if normalized == data_norm || normalized.starts_with(&data_norm) {
            bail!(
                "restore_base_dir {:?} is inside data_dir but outside the allowed account-api directory {}",
                raw,
                api_dir.display()
            );
        }
    }
    let home_norm = normalize_path_lexically(user_home);
    if normalized == home_norm || normalized.starts_with(&home_norm) {
        return Ok(normalized);
    }
    bail!(
        "restore_base_dir {:?} is outside allowed restore roots (user_home or account-api directory)",
        raw
    )
}

pub fn atomic_write_file(path: &Path, bytes: &[u8], mode_0600: bool) -> Result<()> {
    // C945 / D-110「无变化零写入」：目标为普通文件且现有字节与待写完全相同时，
    // 不做临时文件+重命名（不触发 IN_MOVED_TO、不刷新 mtime）；仅在权限位
    // 与要求不一致时就地收紧（chmod 不改变 mtime）。面板共享副本每次重启/换号
    // 全量同步 settings.json/config.toml 时由此天然零写。
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_file() {
            if let Ok(existing) = fs::read(path) {
                if existing == bytes {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let desired = if mode_0600 { 0o600 } else { 0o644 };
                        if meta.permissions().mode() & 0o777 != desired {
                            fs::set_permissions(
                                path,
                                fs::Permissions::from_mode(desired),
                            )
                            .with_context(|| {
                                format!("failed to tighten permissions for {}", path.display())
                            })?;
                        }
                    }
                    return Ok(());
                }
            }
        }
    }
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

#[allow(dead_code)]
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
            | "settings.json"
            | "config.toml"
            | "models.json"
            | "providers.json"
            | "oauth_token.json"
            | "kimi-code.json"
            | "credentials.json"
            | "opencode.json"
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
    fn atomic_write_same_content_preserves_mtime_and_inode() {
        // C945 / D-110：同内容写零重命名——mtime 与 inode 均不变；内容变化才真正写入。
        use std::time::{Duration, SystemTime};
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        atomic_write_file(&path, br#"{"theme":"dark"}"#, true).unwrap();
        let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let past = SystemTime::now() - Duration::from_secs(3600);
        f.set_modified(past).unwrap();
        drop(f);
        let before_meta = fs::metadata(&path).unwrap();
        #[cfg(unix)]
        let before_ino = {
            use std::os::unix::fs::MetadataExt;
            before_meta.ino()
        };
        atomic_write_file(&path, br#"{"theme":"dark"}"#, true).unwrap();
        let after_meta = fs::metadata(&path).unwrap();
        assert_eq!(
            after_meta.modified().unwrap(),
            before_meta.modified().unwrap(),
            "same-content atomic write must not touch mtime"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(after_meta.ino(), before_ino, "same-content write must not rename-replace the file");
        }
        atomic_write_file(&path, br#"{"theme":"light"}"#, true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), br#"{"theme":"light"}"#);
        assert_ne!(fs::metadata(&path).unwrap().modified().unwrap(), before_meta.modified().unwrap());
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

    #[cfg(unix)]
    fn file_mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn account_api_backup_restores_exactly_to_account_api_not_user_home() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let api_dir = data_dir.join("claude-accounts").join("account-api");
        fs::create_dir_all(&api_dir).unwrap();
        let settings = api_dir.join("settings.json");
        fs::write(&settings, br#"{"apiKey":"old-account-api-key"}"#).unwrap();

        let record = create_backup(
            &data_dir,
            AgentKind::Claude,
            "activate:account-api",
            &[settings.clone()],
            &api_dir,
        )
        .unwrap();
        assert_eq!(
            record.restore_base_dir.as_deref(),
            Some(api_dir.display().to_string().as_str())
        );
        assert_eq!(record.files, vec!["settings.json".to_string()]);

        fs::write(&settings, br#"{"apiKey":"new-account-api-key"}"#).unwrap();
        // Legacy entry point infers data_dir from backup_dir.
        restore_backup(&record, &home).unwrap();
        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            r#"{"apiKey":"old-account-api-key"}"#
        );
        assert!(
            !home.join("settings.json").exists(),
            "account-api backup must never scatter into user_home root"
        );

        // Explicit data_dir entry point behaves identically.
        fs::write(&settings, br#"{"apiKey":"third-key"}"#).unwrap();
        restore_backup_in(&record, &home, Some(&data_dir)).unwrap();
        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            r#"{"apiKey":"old-account-api-key"}"#
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&settings), 0o600);
    }

    #[test]
    fn antigravity_account_api_root_is_allowed_restore_target() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let api_dir = data_dir.join("antigravity-accounts").join("account-api");
        fs::create_dir_all(&api_dir).unwrap();
        let staged = api_dir.join("settings.json");
        fs::write(&staged, br#"{"staged":true}"#).unwrap();

        // Stage a backup manually so this test exercises restore-root
        // validation only (no keyring involvement).
        let backup_dir = data_dir
            .join("backups")
            .join("antigravity")
            .join("20260101T000000Z-deadbeef");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join("settings.json"), br#"{"restored":true}"#).unwrap();
        let record = BackupRecord {
            id: "agy-api-1".into(),
            agent: AgentKind::Antigravity,
            reason: "activate:agy".into(),
            backup_dir: backup_dir.display().to_string(),
            files: vec!["settings.json".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
            restore_base_dir: Some(api_dir.display().to_string()),
        };
        restore_backup_in(&record, &home, Some(&data_dir)).unwrap();
        assert_eq!(fs::read_to_string(&staged).unwrap(), r#"{"restored":true}"#);
        assert!(!home.join("settings.json").exists());
    }

    #[test]
    fn legacy_claude_restore_base_remaps_to_d104_dir() {
        // C931/D-104：改名前记录的 restore_base_dir=accounts/claude/account-api
        // 只能被识别并重映射到新根 claude-accounts/account-api，旧根永不落盘。
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let legacy_api_dir = data_dir.join("accounts").join("claude").join("account-api");
        let new_api_dir = data_dir.join("claude-accounts").join("account-api");
        fs::create_dir_all(&legacy_api_dir).unwrap();
        fs::create_dir_all(&new_api_dir).unwrap();

        let backup_dir = data_dir
            .join("backups")
            .join("claude")
            .join("20260101T000000Z-deadbeef");
        fs::create_dir_all(&backup_dir).unwrap();
        fs::write(backup_dir.join("settings.json"), br#"{"restored":true}"#).unwrap();
        let record = BackupRecord {
            id: "legacy-claude-1".into(),
            agent: AgentKind::Claude,
            reason: "activate:legacy".into(),
            backup_dir: backup_dir.display().to_string(),
            files: vec!["settings.json".into()],
            created_at: "2026-01-01T00:00:00Z".into(),
            restore_base_dir: Some(legacy_api_dir.display().to_string()),
        };
        restore_backup_in(&record, &home, Some(&data_dir)).unwrap();
        assert_eq!(
            fs::read_to_string(new_api_dir.join("settings.json")).unwrap(),
            r#"{"restored":true}"#
        );
        assert!(
            !legacy_api_dir.join("settings.json").exists(),
            "legacy account-api root must never be a restore write target"
        );
        assert!(!home.join("settings.json").exists());
    }

    #[test]
    fn out_of_bounds_restore_base_dir_is_rejected() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let api_dir = data_dir.join("claude-accounts").join("account-api");
        fs::create_dir_all(&api_dir).unwrap();
        let settings = api_dir.join("settings.json");
        fs::write(&settings, br#"{"k":"old"}"#).unwrap();
        let base_record = create_backup(
            &data_dir,
            AgentKind::Claude,
            "activate:evil",
            &[settings.clone()],
            &api_dir,
        )
        .unwrap();

        let evil_outside = tmp.path().join("evil");
        let mut evil = base_record.clone();
        evil.restore_base_dir = Some(evil_outside.display().to_string());
        assert!(restore_backup(&evil, &home).is_err());
        assert!(!evil_outside.join("settings.json").exists());

        // Traversal escaping user_home must normalize outside and reject.
        let mut traversal = base_record.clone();
        traversal.restore_base_dir = Some(format!("{}/../evil", home.display()));
        assert!(restore_backup(&traversal, &home).is_err());

        // Inside data_dir but outside account-api must also reject.
        let mut wrong_data_subdir = base_record.clone();
        wrong_data_subdir.restore_base_dir =
            Some(data_dir.join("accounts/claude/evil").display().to_string());
        assert!(restore_backup(&wrong_data_subdir, &home).is_err());

        // Absolute system path rejects.
        let mut absolute = base_record;
        absolute.restore_base_dir = Some("/etc/evil".into());
        assert!(restore_backup(&absolute, &home).is_err());
    }

    #[test]
    fn legacy_backup_without_restore_base_restores_to_user_home_with_0600() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings = claude_dir.join("settings.json");
        let notes = claude_dir.join("notes.txt");
        fs::write(&settings, br#"{"theme":"dark"}"#).unwrap();
        fs::write(&notes, b"plain-notes").unwrap();

        let mut record = create_backup(
            &data_dir,
            AgentKind::Claude,
            "activate:legacy",
            &[settings.clone(), notes.clone()],
            &home,
        )
        .unwrap();
        // Simulate a pre-migration backup row.
        record.restore_base_dir = None;

        fs::write(&settings, br#"{"theme":"light"}"#).unwrap();
        fs::write(&notes, b"changed-notes").unwrap();
        restore_backup(&record, &home).unwrap();
        assert_eq!(fs::read_to_string(&settings).unwrap(), r#"{"theme":"dark"}"#);
        assert_eq!(fs::read_to_string(&notes).unwrap(), "plain-notes");
        #[cfg(unix)]
        {
            assert_eq!(file_mode(&settings), 0o600);
            assert_eq!(file_mode(&notes), 0o600);
        }
    }

    #[test]
    fn sensitive_filename_list_covers_new_names() {
        for name in [
            "settings.json",
            "config.toml",
            "models.json",
            "providers.json",
            "oauth_token.json",
            "kimi-code.json",
            "credentials.json",
            "opencode.json",
            ".credentials.json",
            "auth.json",
        ] {
            assert!(
                is_sensitive_filename(Path::new(name)),
                "{name} must be classified sensitive"
            );
        }
        assert!(!is_sensitive_filename(Path::new("notes.txt")));
    }
}
