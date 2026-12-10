use crate::models::{
    AgentKind, AuthKind, BackupRecord, ProfileRuntimeSettings, ProfileSummary, QuotaSnapshot,
    RuntimeModelOption, StoredInstanceRecord,
};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone)]
pub struct ProfileRow {
    pub summary: ProfileSummary,
    pub encrypted_payload: Vec<u8>,
}

/// I-048：独立非 Agent「GitHub 登录鉴权」账号行（`github_accounts` 表）。
/// 物理隔离红线：GitHub 账号绝不入 `profiles`、绝不进 `AgentKind`；
/// 明文 token 只存 `encrypted_token`（AES-256-GCM），`token_hint` 为脱敏摘要。
#[derive(Debug, Clone)]
pub struct GitHubAccountRow {
    pub id: String,
    pub label: String,
    pub login: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub auth_kind: String,
    pub scopes: String,
    pub token_hint: String,
    pub encrypted_token: String,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_verified_at: Option<String>,
    pub last_error: Option<String>,
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db parent dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;",
        )
        .context("failed to configure SQLite pragmas")?;

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS profiles (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                name TEXT NOT NULL,
                auth_kind TEXT NOT NULL,
                base_url TEXT,
                model TEXT,
                credential_hint TEXT,
                tags_json TEXT NOT NULL,
                notes TEXT,
                encrypted_payload BLOB NOT NULL,
                is_active_default INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_checked_at TEXT,
                last_check_status TEXT,
                last_check_message TEXT,
                quota_json TEXT,
                quota_updated_at TEXT,
                runtime_settings_json TEXT,
                cached_models_json TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_profiles_agent ON profiles(agent);

            CREATE TABLE IF NOT EXISTS backups (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                reason TEXT NOT NULL,
                backup_dir TEXT NOT NULL,
                files_json TEXT NOT NULL,
                created_at TEXT NOT NULL,
                restore_base_dir TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_backups_agent_created ON backups(agent, created_at DESC);

            CREATE TABLE IF NOT EXISTS instances (
                name TEXT PRIMARY KEY,
                herdr_address TEXT,
                agent TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                profile_name TEXT NOT NULL,
                cwd TEXT NOT NULL,
                profile_dir TEXT NOT NULL,
                extra_args_json TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            -- I-048：独立非 Agent「GitHub 登录鉴权」账号表。GitHub 账号绝不属于
            -- AI Agent：不入 profiles、不进 AgentKind，与 Copilot OAuth 物理隔离；
            -- 明文 token 只存 encrypted_token（AES-256-GCM），任何 API 响应绝不回显。
            CREATE TABLE IF NOT EXISTS github_accounts (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                login TEXT NOT NULL,
                display_name TEXT,
                email TEXT,
                auth_kind TEXT NOT NULL,
                scopes TEXT NOT NULL DEFAULT '',
                token_hint TEXT NOT NULL DEFAULT '',
                encrypted_token TEXT NOT NULL,
                git_user_name TEXT,
                git_user_email TEXT,
                is_active INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_verified_at TEXT,
                last_error TEXT
            );",
        )
        .context("failed to initialize database schema")?;

        let existing_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(profiles)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            cols
        };
        if !existing_cols.iter().any(|c| c == "quota_json") {
            conn.execute("ALTER TABLE profiles ADD COLUMN quota_json TEXT", [])
                .context("failed to migrate profiles.quota_json")?;
        }
        if !existing_cols.iter().any(|c| c == "quota_updated_at") {
            conn.execute("ALTER TABLE profiles ADD COLUMN quota_updated_at TEXT", [])
                .context("failed to migrate profiles.quota_updated_at")?;
        }
        if !existing_cols.iter().any(|c| c == "runtime_settings_json") {
            conn.execute("ALTER TABLE profiles ADD COLUMN runtime_settings_json TEXT", [])
                .context("failed to migrate profiles.runtime_settings_json")?;
        }
        if !existing_cols.iter().any(|c| c == "cached_models_json") {
            conn.execute("ALTER TABLE profiles ADD COLUMN cached_models_json TEXT", [])
                .context("failed to migrate profiles.cached_models_json")?;
        }

        let backup_existing_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(backups)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            cols
        };
        if !backup_existing_cols.iter().any(|c| c == "restore_base_dir") {
            conn.execute("ALTER TABLE backups ADD COLUMN restore_base_dir TEXT", [])
                .context("failed to migrate backups.restore_base_dir")?;
        }

        Ok(())
    }

    pub fn insert_profile(&self, row: &ProfileRow) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tags_json = serde_json::to_string(&row.summary.tags)?;
        conn.execute(
            "INSERT INTO profiles (
                id, agent, name, auth_kind, base_url, model, credential_hint,
                tags_json, notes, encrypted_payload, is_active_default,
                created_at, updated_at, last_checked_at, last_check_status, last_check_message
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                row.summary.id,
                row.summary.agent.as_str(),
                row.summary.name,
                row.summary.auth_kind.as_str(),
                row.summary.base_url,
                row.summary.model,
                row.summary.credential_hint,
                tags_json,
                row.summary.notes,
                row.encrypted_payload,
                if row.summary.is_active_default { 1 } else { 0 },
                row.summary.created_at,
                row.summary.updated_at,
                row.summary.last_checked_at,
                row.summary.last_check_status,
                row.summary.last_check_message,
            ],
        )
        .context("failed to insert profile")?;
        Ok(())
    }

    pub fn list_profiles(&self, agent: Option<AgentKind>) -> Result<Vec<ProfileSummary>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut results = Vec::new();
        if let Some(agent) = agent {
            let mut stmt = conn.prepare(
                "SELECT id, agent, name, auth_kind, base_url, model, credential_hint,
                        tags_json, notes, encrypted_payload, is_active_default,
                        created_at, updated_at, last_checked_at, last_check_status, last_check_message, quota_json, runtime_settings_json, cached_models_json
                 FROM profiles WHERE agent = ?1
                 ORDER BY is_active_default DESC, updated_at DESC",
            )?;
            let rows = stmt.query_map(params![agent.as_str()], map_profile_row)?;
            for row in rows {
                results.push(row?.summary);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT id, agent, name, auth_kind, base_url, model, credential_hint,
                        tags_json, notes, encrypted_payload, is_active_default,
                        created_at, updated_at, last_checked_at, last_check_status, last_check_message, quota_json, runtime_settings_json, cached_models_json
                 FROM profiles
                 ORDER BY is_active_default DESC, updated_at DESC",
            )?;
            let rows = stmt.query_map([], map_profile_row)?;
            for row in rows {
                results.push(row?.summary);
            }
        }
        Ok(results)
    }

    pub fn get_profile(&self, id: &str) -> Result<Option<ProfileRow>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, agent, name, auth_kind, base_url, model, credential_hint,
                    tags_json, notes, encrypted_payload, is_active_default,
                    created_at, updated_at, last_checked_at, last_check_status, last_check_message, quota_json, runtime_settings_json, cached_models_json
             FROM profiles WHERE id = ?1",
        )?;
        stmt.query_row(params![id], map_profile_row)
            .optional()
            .context("failed to query profile")
    }

    pub fn update_profile(&self, row: &ProfileRow) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tags_json = serde_json::to_string(&row.summary.tags)?;
        let affected = conn.execute(
            "UPDATE profiles SET
                name = ?2,
                base_url = ?3,
                model = ?4,
                credential_hint = ?5,
                tags_json = ?6,
                notes = ?7,
                encrypted_payload = ?8,
                updated_at = ?9
             WHERE id = ?1",
            params![
                row.summary.id,
                row.summary.name,
                row.summary.base_url,
                row.summary.model,
                row.summary.credential_hint,
                tags_json,
                row.summary.notes,
                row.encrypted_payload,
                row.summary.updated_at,
            ],
        )?;
        Ok(affected > 0)
    }

    pub fn delete_profile(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute("DELETE FROM profiles WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    pub fn set_active_default(&self, agent: AgentKind, profile_id: &str, now: &str) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET is_active_default = 0 WHERE agent = ?1",
            params![agent.as_str()],
        )?;
        let updated = tx.execute(
            "UPDATE profiles SET is_active_default = 1, updated_at = ?2 WHERE id = ?1 AND agent = ?3",
            params![profile_id, now, agent.as_str()],
        )?;
        if updated == 0 {
            anyhow::bail!("profile {profile_id} not found for agent {agent}");
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_active_default(&self, agent: AgentKind) -> Result<Option<ProfileSummary>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, agent, name, auth_kind, base_url, model, credential_hint,
                    tags_json, notes, encrypted_payload, is_active_default,
                    created_at, updated_at, last_checked_at, last_check_status, last_check_message, quota_json, runtime_settings_json, cached_models_json
             FROM profiles WHERE agent = ?1 AND is_active_default = 1
             LIMIT 1",
        )?;
        let row = stmt.query_row(params![agent.as_str()], map_profile_row).optional()?;
        Ok(row.map(|r| r.summary))
    }

    /// I-043: retire the `is_active_default` flag of every profile row for
    /// `agent` whose CLI binary is no longer installed on this host.
    /// Flag-only: rows are never deleted and no host filesystem path is
    /// touched. Returns the number of rows whose flag flipped 1 -> 0.
    pub fn clear_active_default_for_agent(&self, agent: AgentKind) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE profiles SET is_active_default = 0 WHERE agent = ?1 AND is_active_default = 1",
            params![agent.as_str()],
        )?;
        Ok(affected)
    }

    pub fn update_check_result(
        &self,
        id: &str,
        checked_at: &str,
        status: &str,
        message: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "UPDATE profiles
             SET last_checked_at = ?2, last_check_status = ?3, last_check_message = ?4
             WHERE id = ?1",
            params![id, checked_at, status, message],
        )?;
        Ok(())
    }

    pub fn update_quota(&self, id: &str, quota: &QuotaSnapshot) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let quota_json = serde_json::to_string(quota)?;
        conn.execute(
            "UPDATE profiles SET quota_json = ?2, quota_updated_at = ?3 WHERE id = ?1",
            params![id, quota_json, quota.updated_at],
        )?;
        Ok(())
    }

    /// 076 S1 (T262/T263/I-107)：清空指定卡片的额度缓存列
    /// （`quota_json` / `quota_updated_at` 置 NULL）。只触碰这两列，
    /// `encrypted_payload` 与其余字段绝不变更 —— 检测到原版 CLI 已登出或
    /// 同目录换登另一账号时，彻底抹掉旧邮箱、旧套餐名与旧额度条，
    /// 绝不残留登出前的旧额度缓存。
    pub fn clear_quota(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "UPDATE profiles SET quota_json = NULL, quota_updated_at = NULL WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Persist only the non-secret runtime settings column; `encrypted_payload`
    /// is never read or written here.
    pub fn update_runtime_settings(
        &self,
        id: &str,
        settings: Option<&ProfileRuntimeSettings>,
        updated_at: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let settings_json = match settings {
            Some(s) => Some(serde_json::to_string(s)?),
            None => None,
        };
        let affected = conn.execute(
            "UPDATE profiles SET runtime_settings_json = ?1, updated_at = ?2 WHERE id = ?3",
            params![settings_json, updated_at, id],
        )?;
        Ok(affected > 0)
    }

    /// Variant of [`Db::update_runtime_settings`] that also syncs the plain
    /// `model` column when `sync_model` is `Some` (`None` inside the option
    /// clears the column). The `encrypted_payload` column is never read or
    /// written here.
    pub fn update_runtime_settings_and_model(
        &self,
        id: &str,
        settings: Option<&ProfileRuntimeSettings>,
        sync_model: Option<Option<&str>>,
        updated_at: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let settings_json = match settings {
            Some(s) => Some(serde_json::to_string(s)?),
            None => None,
        };
        let affected = match sync_model {
            None => conn.execute(
                "UPDATE profiles SET runtime_settings_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![settings_json, updated_at, id],
            )?,
            Some(model) => conn.execute(
                "UPDATE profiles SET runtime_settings_json = ?1, model = ?2, updated_at = ?3 WHERE id = ?4",
                params![settings_json, model, updated_at, id],
            )?,
        };
        Ok(affected > 0)
    }

    pub fn update_payload(
        &self,
        id: &str,
        encrypted_payload: &[u8],
        credential_hint: Option<&str>,
        updated_at: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "UPDATE profiles
             SET encrypted_payload = ?2,
                 credential_hint = COALESCE(?3, credential_hint),
                 updated_at = ?4
             WHERE id = ?1",
            params![id, encrypted_payload, credential_hint, updated_at],
        )?;
        Ok(())
    }

    /// Persist (or clear, with `None`) the profile's cached runtime model
    /// list (`cached_models_json`). The column is never touched by payload,
    /// quota, or runtime-settings updates; content is non-secret model
    /// metadata only (ids/names/windows/effort levels).
    pub fn set_profile_cached_models(
        &self,
        id: &str,
        models: Option<&[RuntimeModelOption]>,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let models_json = match models {
            Some(models) => Some(serde_json::to_string(models)?),
            None => None,
        };
        conn.execute(
            "UPDATE profiles SET cached_models_json = ?2 WHERE id = ?1",
            params![id, models_json],
        )?;
        Ok(())
    }

    /// Read the cached runtime model list back (cross-restart model cache).
    /// Corrupt JSON degrades to `None` instead of erroring.
    pub fn get_profile_cached_models(&self, id: &str) -> Result<Option<Vec<RuntimeModelOption>>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT cached_models_json FROM profiles WHERE id = ?1",
        )?;
        let cached_json: Option<String> = stmt
            .query_row(params![id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        Ok(cached_json.and_then(|s| serde_json::from_str(&s).ok()))
    }

    pub fn count_profiles_by_agent(&self) -> Result<(usize, HashMap<AgentKind, usize>)> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut counts = HashMap::new();
        for a in AgentKind::ALL {
            counts.insert(a, 0usize);
        }
        let mut total = 0usize;
        let mut stmt = conn.prepare("SELECT agent, COUNT(*) FROM profiles GROUP BY agent")?;
        let rows = stmt.query_map([], |r| {
            let agent_str: String = r.get(0)?;
            let count: i64 = r.get(1)?;
            Ok((agent_str, count as usize))
        })?;
        for row in rows {
            let (agent_str, cnt) = row?;
            if let Ok(agent) = AgentKind::from_str(&agent_str) {
                counts.insert(agent, cnt);
            }
            total += cnt;
        }
        Ok((total, counts))
    }

    pub fn insert_backup(&self, backup: &BackupRecord) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let files_json = serde_json::to_string(&backup.files)?;
        conn.execute(
            "INSERT INTO backups (id, agent, reason, backup_dir, files_json, created_at, restore_base_dir)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                backup.id,
                backup.agent.as_str(),
                backup.reason,
                backup.backup_dir,
                files_json,
                backup.created_at,
                backup.restore_base_dir,
            ],
        )?;
        Ok(())
    }

    pub fn list_backups(&self) -> Result<Vec<BackupRecord>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, agent, reason, backup_dir, files_json, created_at, restore_base_dir
             FROM backups ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_backup_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_backup(&self, id: &str) -> Result<Option<BackupRecord>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, agent, reason, backup_dir, files_json, created_at, restore_base_dir
             FROM backups WHERE id = ?1",
        )?;
        stmt.query_row(params![id], map_backup_row)
            .optional()
            .context("failed to query backup")
    }

    pub fn count_backups(&self) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM backups", [], |r| r.get(0))?;
        Ok(count as usize)
    }

    pub fn upsert_instance(&self, record: &StoredInstanceRecord) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let extra_args_json = serde_json::to_string(&record.extra_args)?;
        conn.execute(
            "INSERT INTO instances (
                name, herdr_address, agent, profile_id, profile_name, cwd, profile_dir, extra_args_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(name) DO UPDATE SET
                herdr_address = excluded.herdr_address,
                agent = excluded.agent,
                profile_id = excluded.profile_id,
                profile_name = excluded.profile_name,
                cwd = excluded.cwd,
                profile_dir = excluded.profile_dir,
                extra_args_json = excluded.extra_args_json,
                created_at = excluded.created_at",
            params![
                record.name,
                record.herdr_address,
                record.agent.as_str(),
                record.profile_id,
                record.profile_name,
                record.cwd,
                record.profile_dir,
                extra_args_json,
                record.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_instances(&self) -> Result<Vec<StoredInstanceRecord>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT name, herdr_address, agent, profile_id, profile_name, cwd, profile_dir, extra_args_json, created_at
             FROM instances ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], map_instance_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_instance(&self, target: &str) -> Result<Option<StoredInstanceRecord>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT name, herdr_address, agent, profile_id, profile_name, cwd, profile_dir, extra_args_json, created_at
             FROM instances WHERE name = ?1 OR herdr_address = ?1 LIMIT 1",
        )?;
        stmt.query_row(params![target], map_instance_row)
            .optional()
            .context("failed to query instance")
    }

    pub fn delete_instance(&self, target: &str) -> Result<Option<StoredInstanceRecord>> {
        let existing = self.get_instance(target)?;
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "DELETE FROM instances WHERE name = ?1 OR herdr_address = ?1",
            params![target],
        )?;
        Ok(existing)
    }

    // ---- I-048：独立非 Agent GitHub 鉴权账号（github_accounts 表）完整 CRUD ----

    pub fn insert_github_account(&self, row: &GitHubAccountRow) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "INSERT INTO github_accounts (
                id, label, login, display_name, email, auth_kind, scopes, token_hint,
                encrypted_token, git_user_name, git_user_email, is_active,
                created_at, updated_at, last_verified_at, last_error
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                row.id,
                row.label,
                row.login,
                row.display_name,
                row.email,
                row.auth_kind,
                row.scopes,
                row.token_hint,
                row.encrypted_token,
                row.git_user_name,
                row.git_user_email,
                if row.is_active { 1 } else { 0 },
                row.created_at,
                row.updated_at,
                row.last_verified_at,
                row.last_error,
            ],
        )
        .context("failed to insert github account")?;
        Ok(())
    }

    pub fn list_github_accounts(&self) -> Result<Vec<GitHubAccountRow>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, label, login, display_name, email, auth_kind, scopes, token_hint,
                    encrypted_token, git_user_name, git_user_email, is_active,
                    created_at, updated_at, last_verified_at, last_error
             FROM github_accounts
             ORDER BY is_active DESC, updated_at DESC, created_at DESC",
        )?;
        let rows = stmt.query_map([], map_github_account_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_github_account(&self, id: &str) -> Result<Option<GitHubAccountRow>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, label, login, display_name, email, auth_kind, scopes, token_hint,
                    encrypted_token, git_user_name, git_user_email, is_active,
                    created_at, updated_at, last_verified_at, last_error
             FROM github_accounts WHERE id = ?1",
        )?;
        stmt.query_row(params![id], map_github_account_row)
            .optional()
            .context("failed to query github account")
    }

    /// 全字段更新（label / login / display_name / email / auth_kind / scopes /
    /// token_hint / encrypted_token / git_user_name / git_user_email）。
    /// 绝不触碰 `is_active`（激活切换只走 [`Db::set_active_github_account`]）。
    pub fn update_github_account(&self, row: &GitHubAccountRow) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE github_accounts SET
                label = ?2,
                login = ?3,
                display_name = ?4,
                email = ?5,
                auth_kind = ?6,
                scopes = ?7,
                token_hint = ?8,
                encrypted_token = ?9,
                git_user_name = ?10,
                git_user_email = ?11,
                updated_at = ?12
             WHERE id = ?1",
            params![
                row.id,
                row.label,
                row.login,
                row.display_name,
                row.email,
                row.auth_kind,
                row.scopes,
                row.token_hint,
                row.encrypted_token,
                row.git_user_name,
                row.git_user_email,
                row.updated_at,
            ],
        )?;
        Ok(affected > 0)
    }

    pub fn delete_github_account(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute("DELETE FROM github_accounts WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    /// 一键激活切换：事务内先全清 `is_active=0` 再置目标 `is_active=1`。
    pub fn set_active_github_account(&self, id: &str, now: &str) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        tx.execute("UPDATE github_accounts SET is_active = 0 WHERE is_active = 1", [])?;
        let updated = tx.execute(
            "UPDATE github_accounts SET is_active = 1, updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        if updated == 0 {
            anyhow::bail!("github account {id} not found");
        }
        tx.commit()?;
        Ok(())
    }

    /// 刷新验活结果。成功路径：传身份/scopes/验活时间（`last_error=None` 清空错误）；
    /// 失败路径：全部传 `None` + `last_error=Some(msg)`，身份与验活时间原样保留。
    #[allow(clippy::too_many_arguments)]
    pub fn update_github_account_verification(
        &self,
        id: &str,
        verified_at: Option<&str>,
        login: Option<&str>,
        display_name: Option<&str>,
        email: Option<&str>,
        scopes: Option<&str>,
        token_hint: Option<&str>,
        last_error: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let now = chrono::Utc::now().to_rfc3339();
        let affected = conn.execute(
            "UPDATE github_accounts SET
                login = COALESCE(?2, login),
                display_name = COALESCE(?3, display_name),
                email = COALESCE(?4, email),
                scopes = COALESCE(?5, scopes),
                token_hint = COALESCE(?6, token_hint),
                updated_at = ?7,
                last_verified_at = COALESCE(?8, last_verified_at),
                last_error = ?9
             WHERE id = ?1",
            params![
                id,
                login,
                display_name,
                email,
                scopes,
                token_hint,
                now,
                verified_at,
                last_error,
            ],
        )?;
        Ok(affected > 0)
    }
}

fn map_github_account_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GitHubAccountRow> {
    let is_active: i64 = row.get(11)?;
    Ok(GitHubAccountRow {
        id: row.get(0)?,
        label: row.get(1)?,
        login: row.get(2)?,
        display_name: row.get(3)?,
        email: row.get(4)?,
        auth_kind: row.get(5)?,
        scopes: row.get(6)?,
        token_hint: row.get(7)?,
        encrypted_token: row.get(8)?,
        git_user_name: row.get(9)?,
        git_user_email: row.get(10)?,
        is_active: is_active != 0,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        last_verified_at: row.get(14)?,
        last_error: row.get(15)?,
    })
}

fn map_profile_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProfileRow> {
    let agent_str: String = row.get(1)?;
    let auth_kind_str: String = row.get(3)?;
    let tags_json: String = row.get(7)?;
    let encrypted_payload: Vec<u8> = row.get(9)?;
    let is_active: i64 = row.get(10)?;

    let agent = AgentKind::from_str(&agent_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, e.into())
    })?;
    let auth_kind = AuthKind::from_str(&auth_kind_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, e.into())
    })?;
    let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
    let quota_json: Option<String> = row.get(16)?;
    let quota: Option<QuotaSnapshot> = quota_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let runtime_settings_json: Option<String> = row.get(17)?;
    let runtime_settings: Option<ProfileRuntimeSettings> = runtime_settings_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let cached_models_json: Option<String> = row.get(18)?;
    let cached_models: Option<Vec<RuntimeModelOption>> = cached_models_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());

    Ok(ProfileRow {
        summary: ProfileSummary {
            id: row.get(0)?,
            agent,
            name: row.get(2)?,
            auth_kind,
            base_url: row.get(4)?,
            model: row.get(5)?,
            credential_hint: row.get(6)?,
            tags,
            notes: row.get(8)?,
            is_active_default: is_active != 0,
            created_at: row.get(11)?,
            updated_at: row.get(12)?,
            last_checked_at: row.get(13)?,
            last_check_status: row.get(14)?,
            last_check_message: row.get(15)?,
            quota,
            runtime_settings,
            cached_models,
            pi_provider_id: None,
            pi_live_enabled: None,
            // 074 S1：运行态派生字段非 DB 列，映射层恒默认 `None`，读路径
            // 统一由 annotate_host_default_metadata_one 实时标注。
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload,
    })
}

fn map_backup_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackupRecord> {
    let agent_str: String = row.get(1)?;
    let files_json: String = row.get(4)?;
    let agent = AgentKind::from_str(&agent_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, e.into())
    })?;
    let files: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();

    Ok(BackupRecord {
        id: row.get(0)?,
        agent,
        reason: row.get(2)?,
        backup_dir: row.get(3)?,
        files,
        created_at: row.get(5)?,
        restore_base_dir: row.get(6)?,
    })
}

fn map_instance_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredInstanceRecord> {
    let agent_str: String = row.get(2)?;
    let extra_args_json: String = row.get(7)?;
    let agent = AgentKind::from_str(&agent_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, e.into())
    })?;
    let extra_args: Vec<String> = serde_json::from_str(&extra_args_json).unwrap_or_default();

    Ok(StoredInstanceRecord {
        name: row.get(0)?,
        herdr_address: row.get(1)?,
        agent,
        profile_id: row.get(3)?,
        profile_name: row.get(4)?,
        cwd: row.get(5)?,
        profile_dir: row.get(6)?,
        extra_args,
        created_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tempfile::tempdir;

    #[test]
    fn crud_profiles_backups_instances_works() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "p1".into(),
                agent: AgentKind::Claude,
                name: "Work".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: Some("https://api.anthropic.com".into()),
                model: Some("claude-sonnet-4".into()),
                credential_hint: Some("sk-ant...1234".into()),
                tags: vec!["work".into()],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: b"encrypted".to_vec(),
        };
        db.insert_profile(&p1).unwrap();
        db.set_active_default(AgentKind::Claude, "p1", &now).unwrap();

        let active = db.get_active_default(AgentKind::Claude).unwrap().unwrap();
        assert_eq!(active.id, "p1");
        assert!(active.is_active_default);

        let (total, by_agent) = db.count_profiles_by_agent().unwrap();
        assert_eq!(total, 1);
        assert_eq!(by_agent.get(&AgentKind::Claude).copied(), Some(1));
    }

    // I-043：`clear_active_default_for_agent` 只翻标志位——返回受影响行数、
    // 幂等（第二次调用 0 行）、其他 agent 不受影响、profile 行永不删除。
    #[test]
    fn clear_active_default_for_agent_flips_flag_only_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let row = ProfileRow {
            summary: ProfileSummary {
                id: "flag-1".into(),
                agent: AgentKind::Omp,
                name: "Omp Flag".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: Some("om...p".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: b"encrypted".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        db.set_active_default(AgentKind::Omp, "flag-1", &now).unwrap();

        assert_eq!(db.clear_active_default_for_agent(AgentKind::Omp).unwrap(), 1);
        // 幂等：标志已为 0，第二次调用 0 行。
        assert_eq!(db.clear_active_default_for_agent(AgentKind::Omp).unwrap(), 0);
        // 其他 agent：0 行。
        assert_eq!(db.clear_active_default_for_agent(AgentKind::Claude).unwrap(), 0);
        // 行仍在（只翻标志，不删行）。
        let kept = db.get_profile("flag-1").unwrap().expect("row must survive");
        assert!(!kept.summary.is_active_default);
    }

    #[test]
    fn legacy_profiles_table_migrates_without_losing_rows() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy.db");
        let now = Utc::now().to_rfc3339();

        // Create legacy schema WITHOUT quota_json / quota_updated_at
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-1", "claude", "Legacy Claude", "oauth", "[]", b"old-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db.get_profile("legacy-1").unwrap().expect("legacy row preserved");
        assert_eq!(row.summary.name, "Legacy Claude");
        assert!(row.summary.quota.is_none());

        let snap = QuotaSnapshot {
            supported: true,
            plan_tier: Some("Pro".into()),
            account_email: Some("dev@example.com".into()),
            windows: vec![crate::models::QuotaWindow {
                id: "five_hour".into(),
                label: "5 小时会话".into(),
                group: None,
                remaining_percent: 80,
                reset_at: Some(now.clone()),
                detail: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: now.clone(),
        };
        db.update_quota("legacy-1", &snap).unwrap();
        db.update_payload("legacy-1", b"new-blob", Some("dev@example.com"), &now)
            .unwrap();

        let updated = db.get_profile("legacy-1").unwrap().unwrap();
        assert_eq!(updated.encrypted_payload, b"new-blob");
        assert_eq!(updated.summary.credential_hint.as_deref(), Some("dev@example.com"));
        let q = updated.summary.quota.expect("quota persisted");
        assert_eq!(q.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(q.windows[0].remaining_percent, 80);
    }

    // 076 S1 (I-107)：`clear_quota` 只清 `quota_json`/`quota_updated_at` 两列，
    // `credential_hint` / `name` / `encrypted_payload` 及其他字段零触碰；幂等。
    #[test]
    fn clear_quota_nulls_quota_columns_only_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let row = ProfileRow {
            summary: ProfileSummary {
                id: "stale-1".into(),
                agent: AgentKind::Claude,
                name: "Stale Quota".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: Some("old@example.com".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: b"encrypted-stale-blob".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        let snap = QuotaSnapshot {
            supported: true,
            plan_tier: Some("Starter Quota".into()),
            account_email: Some("old@example.com".into()),
            windows: vec![crate::models::QuotaWindow {
                id: "five_hour".into(),
                label: "5 小时会话".into(),
                group: None,
                remaining_percent: 100,
                reset_at: Some(now.clone()),
                detail: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: now.clone(),
        };
        db.update_quota("stale-1", &snap).unwrap();
        assert!(db.get_profile("stale-1").unwrap().unwrap().summary.quota.is_some());

        db.clear_quota("stale-1").unwrap();
        let cleared = db.get_profile("stale-1").unwrap().unwrap();
        assert!(cleared.summary.quota.is_none(), "quota_json 必须清为 NULL");
        assert_eq!(
            cleared.summary.last_checked_at, None,
            "检测列不得被触碰"
        );
        assert_eq!(
            cleared.summary.credential_hint.as_deref(),
            Some("old@example.com"),
            "credential_hint 不得被触碰"
        );
        assert_eq!(cleared.summary.name, "Stale Quota", "name 不得被触碰");
        assert_eq!(
            cleared.encrypted_payload,
            b"encrypted-stale-blob",
            "encrypted_payload 绝不可改"
        );

        // 幂等：二次清零仍成功。
        db.clear_quota("stale-1").unwrap();
        assert!(db.get_profile("stale-1").unwrap().unwrap().summary.quota.is_none());
    }

    #[test]
    fn update_runtime_settings_preserves_payload_and_roundtrips() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let payload_bytes = b"encrypted-secret-blob-0123456789".to_vec();
        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "rt-1".into(),
                agent: AgentKind::Claude,
                name: "Runtime".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: Some("ab...cd".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: payload_bytes.clone(),
        };
        db.insert_profile(&p1).unwrap();

        let settings = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([("gpt-5".to_string(), "medium".to_string())]),
            subagent_model: Some("explore".into()),
            subagent_thinking_level: None,
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_keep_recent_tokens: Some(20_000),
            model_compact_overrides: HashMap::from([("gpt-5".to_string(), 120_000)]),
            ..Default::default()
        };
        assert!(!settings.is_empty());
        let updated_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings("rt-1", Some(&settings), &updated_at)
            .unwrap());

        let row = db.get_profile("rt-1").unwrap().expect("row exists");
        // encrypted_payload must stay byte-for-byte identical.
        assert_eq!(row.encrypted_payload, payload_bytes);
        assert_eq!(row.summary.updated_at, updated_at);
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));

        // Clearing settings also must not touch the encrypted payload.
        let cleared_at = Utc::now().to_rfc3339();
        assert!(db.update_runtime_settings("rt-1", None, &cleared_at).unwrap());
        let cleared = db.get_profile("rt-1").unwrap().unwrap();
        assert!(cleared.summary.runtime_settings.is_none());
        assert_eq!(cleared.encrypted_payload, payload_bytes);
        assert_eq!(cleared.summary.updated_at, cleared_at);
        assert!(!db
            .update_runtime_settings("missing-id", None, &cleared_at)
            .unwrap());
    }

    #[test]
    fn update_runtime_settings_and_model_syncs_model_column_and_preserves_payload() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let payload_bytes = b"encrypted-secret-blob-model-sync-0123456789".to_vec();
        let p1 = ProfileRow {
            summary: ProfileSummary {
                id: "rt-model-1".into(),
                agent: AgentKind::Codex,
                name: "Runtime Model".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: Some("old-plain-model".into()),
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: payload_bytes.clone(),
        };
        db.insert_profile(&p1).unwrap();

        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1-codex".into()),
            ..Default::default()
        };
        assert!(!settings.is_empty());

        // Syncing a model writes both the plain `model` column and the
        // runtime settings JSON; the encrypted payload stays byte-identical.
        let synced_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model(
                "rt-model-1",
                Some(&settings),
                Some(Some("gpt-5.1-codex")),
                &synced_at
            )
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().expect("row exists");
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(row.summary.updated_at, synced_at);
        assert_eq!(row.encrypted_payload, payload_bytes);

        // `Some(None)` clears the plain `model` column, still without
        // touching the encrypted payload.
        let cleared_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model("rt-model-1", None, Some(None), &cleared_at)
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().unwrap();
        assert_eq!(row.summary.model, None);
        assert!(row.summary.runtime_settings.is_none());
        assert_eq!(row.encrypted_payload, payload_bytes);

        // `sync_model = None` must behave exactly like
        // `update_runtime_settings`: the plain `model` column is untouched.
        let keep_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings_and_model(
                "rt-model-1",
                Some(&settings),
                None,
                &keep_at
            )
            .unwrap());
        let row = db.get_profile("rt-model-1").unwrap().unwrap();
        assert_eq!(row.summary.model, None);
        assert_eq!(row.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(row.summary.updated_at, keep_at);
        assert_eq!(row.encrypted_payload, payload_bytes);

        assert!(!db
            .update_runtime_settings_and_model(
                "missing-id",
                Some(&settings),
                Some(Some("x")),
                &keep_at
            )
            .unwrap());
    }

    #[test]
    fn legacy_table_migrates_runtime_settings_json_column() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-rt.db");
        let now = Utc::now().to_rfc3339();

        // Legacy schema predating the quota and runtime-settings columns.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-rt", "claude", "Legacy RT", "oauth", "[]", b"legacy-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db
            .get_profile("legacy-rt")
            .unwrap()
            .expect("legacy row preserved");
        assert_eq!(row.encrypted_payload, b"legacy-blob");
        assert!(row.summary.runtime_settings.is_none());

        let settings = ProfileRuntimeSettings {
            default_model: Some("sonnet".into()),
            ..Default::default()
        };
        let updated_at = Utc::now().to_rfc3339();
        assert!(db
            .update_runtime_settings("legacy-rt", Some(&settings), &updated_at)
            .unwrap());
        let updated = db.get_profile("legacy-rt").unwrap().unwrap();
        assert_eq!(updated.encrypted_payload, b"legacy-blob");
        assert_eq!(updated.summary.runtime_settings.as_ref(), Some(&settings));
        assert_eq!(updated.summary.updated_at, updated_at);
    }

    // I-029：cached_models_json 持久化模型缓存 set/get 往返（含显式空列表
    // 与清空），且 payload / runtime-settings 更新绝不冲掉该列。
    #[test]
    fn cached_models_json_roundtrip_and_survives_other_updates() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("cached-models.db")).unwrap();
        let now = Utc::now().to_rfc3339();
        let row = ProfileRow {
            summary: ProfileSummary {
                id: "cache-1".into(),
                agent: AgentKind::Claude,
                name: "Cache".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: b"payload-blob".to_vec(),
        };
        db.insert_profile(&row).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), None);

        let models = vec![RuntimeModelOption {
            id: "claude-fake-9".into(),
            name: Some("Fake 9".into()),
            context_window: Some(200_000),
            reasoning_levels: Some(vec!["low".into(), "high".into()]),
        }];
        db.set_profile_cached_models("cache-1", Some(&models)).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), Some(models.clone()));
        // 行映射同步带出（get_profile 路径）。
        let fetched = db.get_profile("cache-1").unwrap().unwrap();
        assert_eq!(fetched.summary.cached_models.as_deref(), Some(models.as_slice()));

        // payload 回写（update_payload）与 runtime-settings 写入都不冲掉该列。
        db.update_payload("cache-1", b"new-blob", None, &now).unwrap();
        assert_eq!(
            db.get_profile_cached_models("cache-1").unwrap().as_deref(),
            Some(models.as_slice())
        );
        let settings = ProfileRuntimeSettings {
            default_model: Some("sonnet".into()),
            ..Default::default()
        };
        db.update_runtime_settings("cache-1", Some(&settings), &now)
            .unwrap();
        assert_eq!(
            db.get_profile_cached_models("cache-1").unwrap().as_deref(),
            Some(models.as_slice())
        );

        // 显式空列表与清空语义：Some(&[]) 保留为空列表，None 清列为 NULL。
        db.set_profile_cached_models("cache-1", Some(&[])).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), Some(Vec::new()));
        db.set_profile_cached_models("cache-1", None).unwrap();
        assert_eq!(db.get_profile_cached_models("cache-1").unwrap(), None);
    }

    // I-029：老库（无 cached_models_json 列）经幂等 ALTER TABLE 迁移后即可
    // 读写，且既有行零丢失。
    // I-048：独立 github_accounts 表 CRUD / 激活切换（全清再置一）/
    // 验活刷新（成功刷新身份并清错、失败只记 last_error）与删除往返。
    #[test]
    fn github_accounts_crud_and_activation_work() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("github.db")).unwrap();
        let now = Utc::now().to_rfc3339();

        let make_row = |id: &str, label: &str, login: &str| GitHubAccountRow {
            id: id.into(),
            label: label.into(),
            login: login.into(),
            display_name: Some(format!("Mock {login}")),
            email: Some(format!("{login}@example.com")),
            auth_kind: "pat".into(),
            scopes: "repo read:user workflow".into(),
            token_hint: "ghp_...5678".into(),
            encrypted_token: format!("encrypted-{id}"),
            git_user_name: Some("Alice A".into()),
            git_user_email: Some("alice@example.com".into()),
            is_active: false,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_verified_at: Some(now.clone()),
            last_error: None,
        };
        db.insert_github_account(&make_row("gh-1", "work", "octo-a")).unwrap();
        db.insert_github_account(&make_row("gh-2", "home", "octo-b")).unwrap();

        assert_eq!(db.list_github_accounts().unwrap().len(), 2);
        assert!(db.get_github_account("gh-1").unwrap().is_some());
        assert!(db.get_github_account("missing").unwrap().is_none());

        db.set_active_github_account("gh-1", &now).unwrap();
        assert!(db.get_github_account("gh-1").unwrap().unwrap().is_active);
        assert!(!db.get_github_account("gh-2").unwrap().unwrap().is_active);
        // 切号：先全清再置一。
        db.set_active_github_account("gh-2", &now).unwrap();
        assert!(!db.get_github_account("gh-1").unwrap().unwrap().is_active);
        assert!(db.get_github_account("gh-2").unwrap().unwrap().is_active);
        assert!(db.set_active_github_account("missing", &now).is_err());

        let mut renamed = db.get_github_account("gh-1").unwrap().unwrap();
        renamed.label = "renamed".into();
        renamed.git_user_name = None;
        assert!(db.update_github_account(&renamed).unwrap());
        let reread = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(reread.label, "renamed");
        assert_eq!(reread.git_user_name, None);
        assert!(!db.update_github_account(&make_row("missing", "x", "y")).unwrap());

        // 验活刷新：成功路径刷新身份并清空 last_error。
        db.update_github_account_verification(
            "gh-1",
            Some(&now),
            Some("octo-a2"),
            Some("Renamed"),
            Some("octo-a2@example.com"),
            Some("repo"),
            Some("ghp_...aaaa"),
            None,
        )
        .unwrap();
        let verified = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(verified.login, "octo-a2");
        assert_eq!(verified.last_error, None);
        // 失败路径：身份与验活时间原样保留，只记 last_error。
        db.update_github_account_verification(
            "gh-1",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("GitHub token 验活失败（HTTP 401）"),
        )
        .unwrap();
        let failed = db.get_github_account("gh-1").unwrap().unwrap();
        assert_eq!(failed.login, "octo-a2");
        assert_eq!(failed.last_verified_at.as_deref(), Some(now.as_str()));
        assert_eq!(
            failed.last_error.as_deref(),
            Some("GitHub token 验活失败（HTTP 401）")
        );

        assert!(db.delete_github_account("gh-1").unwrap());
        assert!(!db.delete_github_account("gh-1").unwrap());
        assert_eq!(db.list_github_accounts().unwrap().len(), 1);
    }

    #[test]
    fn legacy_table_migrates_cached_models_json_column() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-cached.db");
        let now = Utc::now().to_rfc3339();

        // 老表：有 runtime_settings_json、缺 cached_models_json。
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE profiles (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    name TEXT NOT NULL,
                    auth_kind TEXT NOT NULL,
                    base_url TEXT,
                    model TEXT,
                    credential_hint TEXT,
                    tags_json TEXT NOT NULL,
                    notes TEXT,
                    encrypted_payload BLOB NOT NULL,
                    is_active_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    last_checked_at TEXT,
                    last_check_status TEXT,
                    last_check_message TEXT,
                    quota_json TEXT,
                    quota_updated_at TEXT,
                    runtime_settings_json TEXT
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (
                    id, agent, name, auth_kind, tags_json, encrypted_payload, is_active_default, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?7)",
                params!["legacy-cached", "claude", "Legacy Cached", "oauth", "[]", b"legacy-blob".to_vec(), now],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let row = db
            .get_profile("legacy-cached")
            .unwrap()
            .expect("legacy row preserved");
        assert_eq!(row.encrypted_payload, b"legacy-blob");
        assert!(row.summary.cached_models.is_none());

        let models = vec![RuntimeModelOption {
            id: "legacy-model".into(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        }];
        db.set_profile_cached_models("legacy-cached", Some(&models)).unwrap();
        assert_eq!(
            db.get_profile_cached_models("legacy-cached").unwrap(),
            Some(models)
        );
    }

    #[test]
    fn backup_restore_base_dir_roundtrip_and_legacy_migration() {
        let tmp = tempdir().unwrap();
        let db_path = tmp.path().join("legacy-backups.db");
        let now = Utc::now().to_rfc3339();

        // Legacy backups table without restore_base_dir + one old row.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE backups (
                    id TEXT PRIMARY KEY,
                    agent TEXT NOT NULL,
                    reason TEXT NOT NULL,
                    backup_dir TEXT NOT NULL,
                    files_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO backups (id, agent, reason, backup_dir, files_json, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "legacy-backup",
                    "claude",
                    "activate:old",
                    "/data/backups/claude/old",
                    r#"["settings.json"]"#,
                    now
                ],
            )
            .unwrap();
        }

        let db = Db::open(&db_path).unwrap();
        let legacy = db.get_backup("legacy-backup").unwrap().expect("legacy row");
        assert!(legacy.restore_base_dir.is_none());

        let with_root = BackupRecord {
            id: "new-backup".into(),
            agent: AgentKind::Claude,
            reason: "activate:new".into(),
            backup_dir: "/data/backups/claude/new".into(),
            files: vec!["settings.json".into()],
            created_at: now.clone(),
            restore_base_dir: Some("/data/accounts/claude/account-api".into()),
        };
        db.insert_backup(&with_root).unwrap();
        let fetched = db.get_backup("new-backup").unwrap().expect("new row");
        assert_eq!(
            fetched.restore_base_dir.as_deref(),
            Some("/data/accounts/claude/account-api")
        );
        assert_eq!(fetched.files, vec!["settings.json".to_string()]);

        let listed = db.list_backups().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|b| b.id == "legacy-backup" && b.restore_base_dir.is_none()));
        assert!(listed
            .iter()
            .any(|b| b.id == "new-backup" && b.restore_base_dir.as_deref() == Some("/data/accounts/claude/account-api")));

        // Reopening an already-migrated database stays idempotent.
        let reopened = Db::open(&db_path).unwrap();
        assert_eq!(
            reopened.get_backup("new-backup").unwrap().unwrap().restore_base_dir.as_deref(),
            Some("/data/accounts/claude/account-api")
        );
    }
}
