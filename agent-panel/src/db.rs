use crate::models::{
    AgentKind, AuthKind, BackupRecord, EnvModelRecord, EnvProviderRecord, ProfileRuntimeSettings,
    ProfileSummary, QuotaSnapshot, RuntimeModelOption, StoredInstanceRecord,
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

/// 阶段 135 S2a（C568）：第三方 API 账号池行（`api_pool` 表）。
/// 只管账号：`encrypted_api_key` 为 AES-256-GCM 密文（`CryptoService::encrypt`），
/// 绝不明文落盘；无 `claude_mapping` / `default_model` 列（模型映射归受管卡）。
#[derive(Debug, Clone, Default)]
pub struct ApiPoolRow {
    pub id: String,
    pub name: String,
    pub vendor_id: String,
    pub endpoint_id: String,
    pub provider: String,
    pub base_url: String,
    pub custom_urls_json: String,
    pub encrypted_api_key: String,
    pub models_json: String,
    pub created_at: String,
    pub updated_at: String,
    pub quota_json: Option<String>,
    pub models_updated_at: Option<String>,
    pub models_stale: bool,
    /// 阶段 137 S1（I-284）：逐模型思考等级明细 JSON
    /// （`[{id, reasoningLevels}]`，与 `models_json` 同序）；老库为 `None` 时
    /// 由读取方按 `models_json` + vendor 兜底表构造。`models_json` 本身
    /// 保持 `Vec<String>` 格式不变，保证旧版仍可读库。
    pub model_details_json: Option<String>,
}

/// 阶段 136 R1 #1：`refresh_api_pool_models_tx` 端点指纹比对结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshPoolModelsOutcome {
    Updated,
    NotFound,
    Conflict,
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
                created_at TEXT NOT NULL,
                launch_model TEXT,
                launch_effort TEXT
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
            );

            -- 阶段 135 S2a（C568）：第三方 API 账号池（只管账号，无模型映射列）。
            CREATE TABLE IF NOT EXISTS api_pool (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                vendor_id TEXT NOT NULL,
                endpoint_id TEXT NOT NULL DEFAULT '',
                provider TEXT NOT NULL,
                base_url TEXT NOT NULL DEFAULT '',
                custom_urls_json TEXT NOT NULL DEFAULT '{}',
                encrypted_api_key TEXT NOT NULL,
                models_json TEXT NOT NULL DEFAULT '[]',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                quota_json TEXT,
                models_updated_at TEXT,
                models_stale INTEGER NOT NULL DEFAULT 0,
                model_details_json TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_api_pool_vendor_created
                ON api_pool(vendor_id, created_at, id);

            -- 阶段 137 S2（T576 / I-288）：API 专用环境挂载记录（每 agent 至多一条，
            -- 仅 claude / codex 使用）。对旧版读库无影响（IF NOT EXISTS 惰性建表）。
            CREATE TABLE IF NOT EXISTS api_environment (
                agent TEXT PRIMARY KEY,
                profile_id TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            -- Stage 166 (D-105 / M3-1): 统一环境模型与供应商注册表（零明文密钥）。
            CREATE TABLE IF NOT EXISTS env_models (
                agent TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                env_dir TEXT NOT NULL,
                configured INTEGER NOT NULL DEFAULT 0,
                source_kind TEXT NOT NULL DEFAULT 'unknown',
                models_json TEXT NOT NULL DEFAULT '[]',
                config_mtime TEXT NOT NULL DEFAULT '',
                scanned_at TEXT NOT NULL,
                PRIMARY KEY (agent, profile_id)
            );

            CREATE TABLE IF NOT EXISTS env_providers (
                agent TEXT NOT NULL,
                profile_id TEXT NOT NULL,
                provider_slot TEXT NOT NULL,
                kind TEXT NOT NULL,
                provider_label TEXT NOT NULL DEFAULT '',
                endpoint_origin TEXT NOT NULL DEFAULT '',
                key_fingerprint TEXT NOT NULL DEFAULT '',
                matched_api_pool_id TEXT,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (agent, profile_id, provider_slot)
            );

            CREATE INDEX IF NOT EXISTS idx_env_providers_pool_id
                ON env_providers(matched_api_pool_id);",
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

        let api_pool_existing_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(api_pool)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            cols
        };
        if !api_pool_existing_cols.iter().any(|c| c == "models_updated_at") {
            conn.execute("ALTER TABLE api_pool ADD COLUMN models_updated_at TEXT", [])
                .context("failed to migrate api_pool.models_updated_at")?;
        }
        if !api_pool_existing_cols.iter().any(|c| c == "models_stale") {
            conn.execute(
                "ALTER TABLE api_pool ADD COLUMN models_stale INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .context("failed to migrate api_pool.models_stale")?;
        }
        if !api_pool_existing_cols.iter().any(|c| c == "model_details_json") {
            conn.execute("ALTER TABLE api_pool ADD COLUMN model_details_json TEXT", [])
                .context("failed to migrate api_pool.model_details_json")?;
        }

        // Stage 139 S1（I-310）：instances 新建时明确选择的临时模型/等级。
        // 幂等补列，老记录为 NULL 行为不变；既有 SELECT 显式列顺序不变，
        // 旧版程序读新库不受影响（新列只在末尾追加、旧 upsert 不触碰）。
        let instance_existing_cols: Vec<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(instances)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            cols
        };
        if !instance_existing_cols.iter().any(|c| c == "launch_model") {
            conn.execute("ALTER TABLE instances ADD COLUMN launch_model TEXT", [])
                .context("failed to migrate instances.launch_model")?;
        }
        if !instance_existing_cols.iter().any(|c| c == "launch_effort") {
            conn.execute("ALTER TABLE instances ADD COLUMN launch_effort TEXT", [])
                .context("failed to migrate instances.launch_effort")?;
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

    /// Stage 138 R1 #1：纯元数据窄更新——仅按请求中实际出现的列
    /// （`name` / `tags_json` / `notes`）执行
    /// `UPDATE profiles SET <出现的列> WHERE id = ?`。
    /// 绝不写 `base_url`、`model`、`credential_hint`、`encrypted_payload`、
    /// `updated_at`、`runtime_settings_json` 等非元数据列（外层 `Option`
    /// 为 `None` 表示该列未提交、不更新；`notes` 的内层 `None` 表示
    /// 提交了清除、写 NULL）。三列均未提交时不执行任何 UPDATE。
    pub fn update_profile_metadata(
        &self,
        id: &str,
        name: Option<&str>,
        tags: Option<&[String]>,
        notes: Option<Option<&str>>,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut assignments: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(name) = name {
            assignments.push(format!("name = ?{}", values.len() + 2));
            values.push(rusqlite::types::Value::Text(name.to_string()));
        }
        if let Some(tags) = tags {
            assignments.push(format!("tags_json = ?{}", values.len() + 2));
            values.push(rusqlite::types::Value::Text(serde_json::to_string(tags)?));
        }
        if let Some(notes_value) = notes {
            assignments.push(format!("notes = ?{}", values.len() + 2));
            values.push(match notes_value {
                Some(text) => rusqlite::types::Value::Text(text.to_string()),
                None => rusqlite::types::Value::Null,
            });
        }
        if assignments.is_empty() {
            return Ok(false);
        }
        let sql = format!(
            "UPDATE profiles SET {} WHERE id = ?1",
            assignments.join(", ")
        );
        let mut params: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(id.to_string())];
        params.extend(values);
        let affected = conn.execute(&sql, rusqlite::params_from_iter(params.iter()))?;
        Ok(affected > 0)
    }

    pub fn delete_profile(&self, id: &str) -> Result<bool> {
        // 阶段 137 S2（C597 #3）：同一事务内清除 `api_environment` 中指向被删
        // 卡的挂载行，覆盖全部删除路径（profiles 删除与挂载清除原子一致）。
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        let affected = tx.execute("DELETE FROM profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM api_environment WHERE profile_id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(affected > 0)
    }

    /// 阶段 137 S2：读取某 agent 当前挂载的 API 卡 id。记录指向的 profile
    /// 已不存在时按未挂载（`None`）处理（C597 #3 兜底，正常路径已由
    /// `delete_profile` 同事务清除）。
    pub fn get_api_environment(&self, agent: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let profile_id: Option<String> = conn
            .query_row(
                "SELECT profile_id FROM api_environment WHERE agent = ?1",
                params![agent],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("failed to query api_environment")?;
        let Some(profile_id) = profile_id else {
            return Ok(None);
        };
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
                params![profile_id],
                |row| row.get::<_, bool>(0),
            )
            .context("failed to check api_environment profile existence")?;
        Ok(if exists { Some(profile_id) } else { None })
    }

    /// 阶段 137 S2：写入/覆盖某 agent 的 API 挂载记录（只写本表，不触碰
    /// `is_active_default` 或任何 CLI 目录）。
    pub fn set_api_environment(&self, agent: &str, profile_id: &str, updated_at: &str) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "INSERT INTO api_environment (agent, profile_id, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(agent) DO UPDATE SET profile_id = excluded.profile_id, updated_at = excluded.updated_at",
            params![agent, profile_id, updated_at],
        )
        .context("failed to set api_environment")?;
        Ok(())
    }

    /// 阶段 137 S2：清除某 agent 的 API 挂载记录；返回是否确有行被删除。
    #[allow(dead_code)]
    pub fn clear_api_environment(&self, agent: &str) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "DELETE FROM api_environment WHERE agent = ?1",
            params![agent],
        )?;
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

    /// C654 #3：将 `upsert_instance` 与写 `launch_model`/`launch_effort` 合并进同一个数据库事务，
    /// 任一步失败时自动回滚，确保旧记录完整不变。
    pub fn upsert_instance_with_launch_override(
        &self,
        record: &StoredInstanceRecord,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let extra_args_json = serde_json::to_string(&record.extra_args)?;
        let tx = conn.unchecked_transaction()?;
        tx.execute(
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
        tx.execute(
            "UPDATE instances SET launch_model = ?2, launch_effort = ?3 WHERE name = ?1",
            params![record.name, model, effort],
        )?;
        tx.commit()?;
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

    /// Stage 139 S1（I-310）：读取实例新建时明确指定的临时模型/等级
    /// （`launch_model` / `launch_effort` 两列）。实例不存在返回 `None`；
    /// 老记录两列为 NULL 时返回 `Some((None, None))`，表示未明确指定、
    /// 重启照旧使用卡片最新设置。
    pub fn get_instance_launch_override(
        &self,
        name: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT launch_model, launch_effort FROM instances WHERE name = ?1",
        )?;
        let row = stmt
            .query_row(params![name], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            })
            .optional()
            .context("failed to query instance launch override")?;
        Ok(row)
    }

    /// Stage 139 S1（I-310）：只写 `launch_model` / `launch_effort` 两列
    /// （`upsert_instance` 的冲突更新绝不触碰这两列，故重启写回记录后
    /// 由调用方显式调用本方法保留或清空）。返回是否命中实例行。
    pub fn set_instance_launch_override(
        &self,
        name: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE instances SET launch_model = ?2, launch_effort = ?3 WHERE name = ?1",
            params![name, model, effort],
        )?;
        Ok(affected > 0)
    }

    /// Stage 139 S1（I-309）：检查状态回填凭据提示的窄更新——仅写
    /// `credential_hint` 与 `updated_at` 两列，绝不整行重写
    /// （`name` / `tags_json` / `notes` / `base_url` / `model` /
    /// `encrypted_payload` 任一列零触碰，与交错改名不互相覆盖）。
    pub fn update_profile_credential_hint(
        &self,
        id: &str,
        hint: Option<&str>,
        updated_at: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE profiles SET credential_hint = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, hint, updated_at],
        )?;
        Ok(affected > 0)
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

    /// C651 #1c：删除同名但 `herdr_address` 与当前终端编号不同的旧实例记录
    /// （供无 `profileId` 同名宿主恢复清理上一个同名会话遗留的旧卡绑定与临时模型列）。
    pub fn delete_stale_instance_by_name(
        &self,
        name: &str,
        keep_address: &str,
    ) -> Result<usize> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "DELETE FROM instances WHERE name = ?1 AND (herdr_address IS NULL OR herdr_address != ?2)",
            params![name, keep_address],
        )?;
        Ok(affected)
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

    // ---- 阶段 135 S2a（C568）：api_pool 账号池 CRUD + import 事务 ----

    pub fn insert_api_pool_entry(&self, row: &ApiPoolRow) -> Result<()> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "INSERT INTO api_pool (
                id, name, vendor_id, endpoint_id, provider, base_url,
                custom_urls_json, encrypted_api_key, models_json,
                created_at, updated_at, quota_json, models_updated_at, models_stale,
                model_details_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                row.id,
                row.name,
                row.vendor_id,
                row.endpoint_id,
                row.provider,
                row.base_url,
                row.custom_urls_json,
                row.encrypted_api_key,
                row.models_json,
                row.created_at,
                row.updated_at,
                row.quota_json,
                row.models_updated_at,
                if row.models_stale { 1 } else { 0 },
                row.model_details_json,
            ],
        )
        .context("failed to insert api_pool entry")?;
        Ok(())
    }

    /// 按 `vendor_id ASC, created_at ASC, id ASC` 排序（同一供应商先生成的在上）。
    pub fn list_api_pool_entries(&self) -> Result<Vec<ApiPoolRow>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, name, vendor_id, endpoint_id, provider, base_url,
                    custom_urls_json, encrypted_api_key, models_json,
                    created_at, updated_at, quota_json, models_updated_at, models_stale,
                    model_details_json
             FROM api_pool
             ORDER BY vendor_id ASC, created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], map_api_pool_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_api_pool_entry(&self, id: &str) -> Result<Option<ApiPoolRow>> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, name, vendor_id, endpoint_id, provider, base_url,
                    custom_urls_json, encrypted_api_key, models_json,
                    created_at, updated_at, quota_json, models_updated_at, models_stale,
                    model_details_json
             FROM api_pool WHERE id = ?1",
        )?;
        stmt.query_row(params![id], map_api_pool_row)
            .optional()
            .context("failed to query api_pool entry")
    }

    /// 全字段更新（不触碰 `created_at`）。`quota_json` 随行一并写入，调用方
    /// 需传入当前值（查额落盘走 [`Db::set_api_pool_quota_json`]）。
    pub fn update_api_pool_entry(&self, row: &ApiPoolRow) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE api_pool SET
                name = ?2,
                vendor_id = ?3,
                endpoint_id = ?4,
                provider = ?5,
                base_url = ?6,
                custom_urls_json = ?7,
                encrypted_api_key = ?8,
                models_json = ?9,
                updated_at = ?10,
                quota_json = ?11,
                models_updated_at = ?12,
                models_stale = ?13,
                model_details_json = ?14
             WHERE id = ?1",
            params![
                row.id,
                row.name,
                row.vendor_id,
                row.endpoint_id,
                row.provider,
                row.base_url,
                row.custom_urls_json,
                row.encrypted_api_key,
                row.models_json,
                row.updated_at,
                row.quota_json,
                row.models_updated_at,
                if row.models_stale { 1 } else { 0 },
                row.model_details_json,
            ],
        )?;
        Ok(affected > 0)
    }

    pub fn delete_api_pool_entry(&self, id: &str) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute("DELETE FROM api_pool WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }

    /// 只写查额快照列（`quota_json`），其余列零触碰。
    pub fn set_api_pool_quota_json(&self, id: &str, quota_json: Option<&str>) -> Result<bool> {
        let conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let affected = conn.execute(
            "UPDATE api_pool SET quota_json = ?2 WHERE id = ?1",
            params![id, quota_json],
        )?;
        Ok(affected > 0)
    }

    /// `import-existing` 单事务落盘：批量插入新池条目，并给原卡批量回写
    /// `notes`（追加 `managed-by: api-pool:<pool_id>` 标记，连同 `updated_at`）。
    /// 任一步失败（含 `fail_after_insert` 测试注入钩子：插入第 N 条后模拟
    /// 失败，N 为 0 基序号）整笔回滚，池表与原卡均恢复原状、无半成品。
    /// 返回实际插入的池条目数。
    pub fn import_api_pool_entries_tx(
        &self,
        entries: &[ApiPoolRow],
        profile_note_updates: &[(String, String, String)],
        fail_after_insert: Option<usize>,
    ) -> Result<usize> {
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        for (index, row) in entries.iter().enumerate() {
            tx.execute(
                "INSERT INTO api_pool (
                    id, name, vendor_id, endpoint_id, provider, base_url,
                    custom_urls_json, encrypted_api_key, models_json,
                    created_at, updated_at, quota_json, models_updated_at, models_stale,
                    model_details_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    row.id,
                    row.name,
                    row.vendor_id,
                    row.endpoint_id,
                    row.provider,
                    row.base_url,
                    row.custom_urls_json,
                    row.encrypted_api_key,
                    row.models_json,
                    row.created_at,
                    row.updated_at,
                    row.quota_json,
                    row.models_updated_at,
                    if row.models_stale { 1 } else { 0 },
                    row.model_details_json,
                ],
            )
            .context("failed to insert api_pool entry in import transaction")?;
            if fail_after_insert == Some(index) {
                anyhow::bail!(
                    "api-pool import injected failure after inserting entry {index}"
                );
            }
        }
        for (profile_id, notes, updated_at) in profile_note_updates {
            tx.execute(
                "UPDATE profiles SET notes = ?2, updated_at = ?3 WHERE id = ?1",
                params![profile_id, notes, updated_at],
            )
            .context("failed to tag imported profile in import transaction")?;
        }
        tx.commit()?;
        Ok(entries.len())
    }

    /// C582 #1（R1）：通过 SQLite `VACUUM INTO` 生成包含全部 WAL 已提交事务的一致单文件备份，
    /// 并以 0600 权限落盘，避免仅按字节拷贝主 `.db` 文件时漏掉 `-wal` 中的最新已提交数据。
    pub fn backup_sqlite_consistent(&self, dst: &Path) -> Result<()> {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create backup parent {}", parent.display()))?;
        }
        if dst.exists() {
            let _ = std::fs::remove_file(dst);
        }
        let dst_str = dst
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("backup destination path is not valid UTF-8"))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute("VACUUM INTO ?1", params![dst_str])
            .with_context(|| format!("SQLite VACUUM INTO failed for {}", dst.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// C632 #1：一次提交多条的真单事务——在同一个 SQLite 事务内写入全部
    /// `api_pool` 条目及各自全部受管卡的 `profiles` 行与 `cached_models_json`，
    /// 任一条目/任一受管卡写入失败整体回滚（绝不逐条提交后补偿回写）。
    /// 执行顺序：事务内写库（全部条目 + 全部受管卡）→ `before_commit` 回调
    /// （调用方在此写供应商 TOML 等事务外文件）→ `tx.commit()`。
    /// `before_commit` 失败直接返回错误，事务随句柄丢弃自动回滚、DB 零变化；
    /// `tx.commit()` 失败同样返回错误（调用方须据此还原已写文件到写前字节）。
    /// 任一池条目不存在时返回 `Ok(false)` 且自动回滚、回调不执行。
    pub fn update_api_pools_and_managed_profiles_tx<F>(
        &self,
        updates: &[(ApiPoolRow, Vec<(ProfileRow, Option<Vec<RuntimeModelOption>>)> )],
        before_commit: F,
    ) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
    {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        for (row, managed_updates) in updates {
            let affected = tx
                .execute(
                    "UPDATE api_pool SET
                        name = ?2, vendor_id = ?3, endpoint_id = ?4, provider = ?5,
                        base_url = ?6, custom_urls_json = ?7, encrypted_api_key = ?8,
                        models_json = ?9, updated_at = ?10, quota_json = ?11,
                        models_updated_at = ?12, models_stale = ?13,
                        model_details_json = ?14
                     WHERE id = ?1",
                    params![
                        row.id,
                        row.name,
                        row.vendor_id,
                        row.endpoint_id,
                        row.provider,
                        row.base_url,
                        row.custom_urls_json,
                        row.encrypted_api_key,
                        row.models_json,
                        row.updated_at,
                        row.quota_json,
                        row.models_updated_at,
                        if row.models_stale { 1 } else { 0 },
                        row.model_details_json,
                    ],
                )
                .context("failed to update api_pool entry in transaction")?;
            if affected == 0 {
                return Ok(false);
            }
            for (profile_row, cached_models) in managed_updates {
                let s = &profile_row.summary;
                let tags_json = serde_json::to_string(&s.tags)?;
                let cached_json = match cached_models {
                    Some(list) => Some(serde_json::to_string(list)?),
                    None => None,
                };
                tx.execute(
                    "UPDATE profiles SET
                        name = ?2, auth_kind = ?3, base_url = ?4, model = ?5,
                        credential_hint = ?6, tags_json = ?7, notes = ?8,
                        encrypted_payload = ?9, updated_at = ?10, cached_models_json = ?11
                     WHERE id = ?1",
                    params![
                        s.id,
                        s.name,
                        s.auth_kind.as_str(),
                        s.base_url,
                        s.model,
                        s.credential_hint,
                        tags_json,
                        s.notes,
                        profile_row.encrypted_payload,
                        s.updated_at,
                        cached_json,
                    ],
                )
                .with_context(|| {
                    format!("failed to sync managed profile {} in transaction", s.id)
                })?;
            }
        }
        before_commit().context("before_commit callback failed in api_pool transaction")?;
        tx.commit()?;
        Ok(true)
    }

    /// C582 #3（R1）：在单个 SQLite 事务内原子更新 `api_pool` 条目及全部受管卡的
    /// `profiles` 行与 `cached_models_json`；任一受管卡写入失败整体回滚。
    /// C632 #1：改为委托多条目真单事务函数（单条 + 空回调）。
    pub fn update_api_pool_and_managed_profiles_tx(
        &self,
        row: &ApiPoolRow,
        managed_updates: &[(ProfileRow, Option<Vec<RuntimeModelOption>>)],
    ) -> Result<bool> {
        self.update_api_pools_and_managed_profiles_tx(
            &[(row.clone(), managed_updates.to_vec())],
            || Ok(()),
        )
    }

    /// 兼容旧签名：刷新模型列表但保留既有 `model_details_json` 不变。
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_api_pool_models_tx(
        &self,
        pool_id: &str,
        expected_vendor_id: &str,
        expected_endpoint_id: &str,
        expected_custom_urls_json: &str,
        expected_updated_at: &str,
        models_json: &str,
        models_updated_at: &str,
        updated_at: &str,
        managed_cached_updates: &[(String, Option<String>)],
    ) -> Result<RefreshPoolModelsOutcome> {
        self.refresh_api_pool_models_inner(
            pool_id,
            expected_vendor_id,
            expected_endpoint_id,
            expected_custom_urls_json,
            expected_updated_at,
            models_json,
            None,
            models_updated_at,
            updated_at,
            managed_cached_updates,
            false,
        )
    }

    /// 阶段 137 S1（I-284）：同 [`Db::refresh_api_pool_models_tx`]，并在同一
    /// 单事务内一并落盘逐模型思考等级明细 `model_details_json`
    /// （`None` 清列）、端点指纹 409 校验与受管卡缓存同步语义完全一致。
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_api_pool_models_with_details_tx(
        &self,
        pool_id: &str,
        expected_vendor_id: &str,
        expected_endpoint_id: &str,
        expected_custom_urls_json: &str,
        expected_updated_at: &str,
        models_json: &str,
        model_details_json: Option<&str>,
        models_updated_at: &str,
        updated_at: &str,
        managed_cached_updates: &[(String, Option<String>)],
    ) -> Result<RefreshPoolModelsOutcome> {
        self.refresh_api_pool_models_inner(
            pool_id,
            expected_vendor_id,
            expected_endpoint_id,
            expected_custom_urls_json,
            expected_updated_at,
            models_json,
            model_details_json,
            models_updated_at,
            updated_at,
            managed_cached_updates,
            true,
        )
    }

    /// 阶段 136 S1a / R1 #1（T571 + C587 #3 + C592 #1）：刷新池条目模型列表的单事务落盘。
    /// 在单个 SQLite 事务内先核对端点指纹（`vendor_id` + `endpoint_id` + `custom_urls_json`
    /// + `updated_at`）；若期间条目已被修改或再次刷新，直接放弃写入返回 [`RefreshPoolModelsOutcome::Conflict`]；
    /// 否则更新池行（`models_json` / `models_updated_at` / `models_stale = 0` / `updated_at`），
    /// 并对每个受管卡仅更新 `cached_models_json` 与 `updated_at`——绝不触碰 `encrypted_payload`、
    /// `model`、`runtime_settings_json`、`notes`、`name` 等任何其他列；任一步失败事务整体回滚。
    /// `set_model_details=false` 时保留既有明细列（旧签名兼容路径）。
    #[allow(clippy::too_many_arguments)]
    fn refresh_api_pool_models_inner(
        &self,
        pool_id: &str,
        expected_vendor_id: &str,
        expected_endpoint_id: &str,
        expected_custom_urls_json: &str,
        expected_updated_at: &str,
        models_json: &str,
        model_details_json: Option<&str>,
        models_updated_at: &str,
        updated_at: &str,
        managed_cached_updates: &[(String, Option<String>)],
        set_model_details: bool,
    ) -> Result<RefreshPoolModelsOutcome> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        let current: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT vendor_id, endpoint_id, custom_urls_json, updated_at FROM api_pool WHERE id = ?1",
                params![pool_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .context("failed to read api_pool fingerprint in refresh transaction")?;
        let Some((cur_vendor, cur_endpoint, cur_custom_urls, cur_updated_at)) = current else {
            return Ok(RefreshPoolModelsOutcome::NotFound);
        };
        if cur_vendor != expected_vendor_id
            || cur_endpoint != expected_endpoint_id
            || cur_custom_urls != expected_custom_urls_json
            || cur_updated_at != expected_updated_at
        {
            return Ok(RefreshPoolModelsOutcome::Conflict);
        }
        let affected = if set_model_details {
            tx.execute(
                "UPDATE api_pool SET models_json = ?2, model_details_json = ?5, models_updated_at = ?3, models_stale = 0, updated_at = ?4 WHERE id = ?1",
                params![pool_id, models_json, models_updated_at, updated_at, model_details_json],
            )
            .context("failed to refresh api_pool models in transaction")?
        } else {
            tx.execute(
                "UPDATE api_pool SET models_json = ?2, models_updated_at = ?3, models_stale = 0, updated_at = ?4 WHERE id = ?1",
                params![pool_id, models_json, models_updated_at, updated_at],
            )
            .context("failed to refresh api_pool models in transaction")?
        };
        if affected == 0 {
            return Ok(RefreshPoolModelsOutcome::NotFound);
        }
        for (profile_id, cached_models_json) in managed_cached_updates {
            tx.execute(
                "UPDATE profiles SET cached_models_json = ?2, updated_at = ?3 WHERE id = ?1",
                params![profile_id, cached_models_json, updated_at],
            )
            .with_context(|| {
                format!("failed to refresh cached models for managed profile {profile_id} in transaction")
            })?;
        }
        tx.commit()?;
        Ok(RefreshPoolModelsOutcome::Updated)
    }

    /// 阶段 137 S1（T575）：API 池一次性整理（reconcile）的单 SQLite 事务落盘。
    /// 在单个事务内依次执行：受管卡 `notes` 回写（剥离不支持 agent 的
    /// `managed-by` 标记 / 把引用 loser 的标记改指 winner——只更新
    /// `profiles.notes` 与 `updated_at` 两列，绝不触碰 `encrypted_payload`、
    /// `runtime_settings_json`、`model` 或 `cached_models_json`，从而
    /// `providerOptions` 逐字节不变）、winner 池行全字段更新（含合并后的
    /// 模型/明细/额度与改名）、删除 loser 池行。任一步失败（含
    /// `fail_after` 测试注入：完成第 N 条语句后模拟失败，N 为 0 基序号）
    /// 整体回滚，调用方须在调用前已用 [`Db::backup_sqlite_consistent`] 备份。
    pub fn reconcile_api_pool_tx(
        &self,
        profile_note_updates: &[(String, Option<String>, String)],
        winner_updates: &[ApiPoolRow],
        loser_ids: &[String],
        fail_after: Option<usize>,
    ) -> Result<()> {
        let mut conn = self.conn.lock().map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        let mut op_index: usize = 0;
        for (profile_id, notes, updated_at) in profile_note_updates {
            tx.execute(
                "UPDATE profiles SET notes = ?2, updated_at = ?3 WHERE id = ?1",
                params![profile_id, notes, updated_at],
            )
            .with_context(|| format!("failed to reconcile profile notes for {profile_id}"))?;
            if fail_after == Some(op_index) {
                anyhow::bail!("api-pool reconcile injected failure after operation {op_index}");
            }
            op_index += 1;
        }
        for row in winner_updates {
            tx.execute(
                "UPDATE api_pool SET
                    name = ?2, vendor_id = ?3, endpoint_id = ?4, provider = ?5,
                    base_url = ?6, custom_urls_json = ?7, encrypted_api_key = ?8,
                    models_json = ?9, updated_at = ?10, quota_json = ?11,
                    models_updated_at = ?12, models_stale = ?13,
                    model_details_json = ?14
                 WHERE id = ?1",
                params![
                    row.id,
                    row.name,
                    row.vendor_id,
                    row.endpoint_id,
                    row.provider,
                    row.base_url,
                    row.custom_urls_json,
                    row.encrypted_api_key,
                    row.models_json,
                    row.updated_at,
                    row.quota_json,
                    row.models_updated_at,
                    if row.models_stale { 1 } else { 0 },
                    row.model_details_json,
                ],
            )
            .with_context(|| format!("failed to reconcile api_pool winner {}", row.id))?;
            if fail_after == Some(op_index) {
                anyhow::bail!("api-pool reconcile injected failure after operation {op_index}");
            }
            op_index += 1;
        }
        for loser_id in loser_ids {
            tx.execute("DELETE FROM api_pool WHERE id = ?1", params![loser_id])
                .with_context(|| format!("failed to delete api_pool loser {loser_id}"))?;
            if fail_after == Some(op_index) {
                anyhow::bail!("api-pool reconcile injected failure after operation {op_index}");
            }
            op_index += 1;
        }
        tx.commit()?;
        Ok(())
    }

    // ==================== Stage 166 (M3-1): env_models & env_providers ====================

    pub fn upsert_env_model(&self, record: &EnvModelRecord) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let models_json = serde_json::to_string(&record.models)
            .context("failed to serialize env_models.models_json")?;
        conn.execute(
            "INSERT INTO env_models (
                agent, profile_id, env_dir, configured, source_kind,
                models_json, config_mtime, scanned_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(agent, profile_id) DO UPDATE SET
                env_dir = excluded.env_dir,
                configured = excluded.configured,
                source_kind = excluded.source_kind,
                models_json = excluded.models_json,
                config_mtime = excluded.config_mtime,
                scanned_at = excluded.scanned_at",
            params![
                record.agent,
                record.profile_id,
                record.env_dir,
                if record.configured { 1 } else { 0 },
                record.source_kind,
                models_json,
                record.config_mtime,
                record.scanned_at,
            ],
        )
        .context("failed to upsert env_models row")?;
        Ok(())
    }

    pub fn get_env_model(&self, agent: &str, profile_id: &str) -> Result<Option<EnvModelRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT agent, profile_id, env_dir, configured, source_kind,
                    models_json, config_mtime, scanned_at
             FROM env_models
             WHERE agent = ?1 AND profile_id = ?2",
        )?;
        stmt.query_row(params![agent, profile_id], map_env_model_row)
            .optional()
            .context("failed to query env_models row")
    }

    pub fn list_env_models_for_agent(&self, agent: &str) -> Result<Vec<EnvModelRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT agent, profile_id, env_dir, configured, source_kind,
                    models_json, config_mtime, scanned_at
             FROM env_models
             WHERE agent = ?1
             ORDER BY profile_id ASC",
        )?;
        let rows = stmt.query_map(params![agent], map_env_model_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn list_all_env_models(&self) -> Result<Vec<EnvModelRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT agent, profile_id, env_dir, configured, source_kind,
                    models_json, config_mtime, scanned_at
             FROM env_models
             ORDER BY agent ASC, profile_id ASC",
        )?;
        let rows = stmt.query_map([], map_env_model_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn delete_env_model(&self, agent: &str, profile_id: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "DELETE FROM env_models WHERE agent = ?1 AND profile_id = ?2",
            params![agent, profile_id],
        )
        .context("failed to delete env_models row")?;
        Ok(())
    }

    pub fn replace_env_providers(
        &self,
        agent: &str,
        profile_id: &str,
        providers: &[EnvProviderRecord],
    ) -> Result<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM env_providers WHERE agent = ?1 AND profile_id = ?2",
            params![agent, profile_id],
        )
        .context("failed to clear env_providers rows for profile")?;
        for item in providers {
            tx.execute(
                "INSERT INTO env_providers (
                    agent, profile_id, provider_slot, kind, provider_label,
                    endpoint_origin, key_fingerprint, matched_api_pool_id, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(agent, profile_id, provider_slot) DO UPDATE SET
                    kind = excluded.kind,
                    provider_label = excluded.provider_label,
                    endpoint_origin = excluded.endpoint_origin,
                    key_fingerprint = excluded.key_fingerprint,
                    matched_api_pool_id = excluded.matched_api_pool_id,
                    updated_at = excluded.updated_at",
                params![
                    agent,
                    profile_id,
                    item.provider_slot,
                    item.kind,
                    item.provider_label,
                    item.endpoint_origin,
                    item.key_fingerprint,
                    item.matched_api_pool_id,
                    item.updated_at,
                ],
            )
            .context("failed to insert env_providers row")?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_env_providers_for_profile(
        &self,
        agent: &str,
        profile_id: &str,
    ) -> Result<Vec<EnvProviderRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT agent, profile_id, provider_slot, kind, provider_label,
                    endpoint_origin, key_fingerprint, matched_api_pool_id, updated_at
             FROM env_providers
             WHERE agent = ?1 AND profile_id = ?2
             ORDER BY provider_slot ASC",
        )?;
        let rows = stmt.query_map(params![agent, profile_id], map_env_provider_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn list_env_providers_for_agent(&self, agent: &str) -> Result<Vec<EnvProviderRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT agent, profile_id, provider_slot, kind, provider_label,
                    endpoint_origin, key_fingerprint, matched_api_pool_id, updated_at
             FROM env_providers
             WHERE agent = ?1
             ORDER BY profile_id ASC, provider_slot ASC",
        )?;
        let rows = stmt.query_map(params![agent], map_env_provider_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_env_profiles_by_matched_pool_id(&self, pool_id: &str) -> Result<Vec<(String, String)>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT agent, profile_id
             FROM env_providers
             WHERE matched_api_pool_id = ?1
             ORDER BY agent ASC, profile_id ASC",
        )?;
        let rows = stmt.query_map(params![pool_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    #[allow(dead_code)]
    pub fn delete_env_providers_for_profile(&self, agent: &str, profile_id: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("db mutex poisoned"))?;
        conn.execute(
            "DELETE FROM env_providers WHERE agent = ?1 AND profile_id = ?2",
            params![agent, profile_id],
        )
        .context("failed to delete env_providers rows for profile")?;
        Ok(())
    }
}

fn map_env_model_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EnvModelRecord> {
    let configured_int: i64 = row.get(3)?;
    let models_json: String = row.get(5)?;
    let models: Vec<RuntimeModelOption> = serde_json::from_str(&models_json).unwrap_or_default();
    Ok(EnvModelRecord {
        agent: row.get(0)?,
        profile_id: row.get(1)?,
        env_dir: row.get(2)?,
        configured: configured_int != 0,
        source_kind: row.get(4)?,
        models,
        config_mtime: row.get(6)?,
        scanned_at: row.get(7)?,
    })
}

fn map_env_provider_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EnvProviderRecord> {
    Ok(EnvProviderRecord {
        agent: row.get(0)?,
        profile_id: row.get(1)?,
        provider_slot: row.get(2)?,
        kind: row.get(3)?,
        provider_label: row.get(4)?,
        endpoint_origin: row.get(5)?,
        key_fingerprint: row.get(6)?,
        matched_api_pool_id: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn map_api_pool_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApiPoolRow> {
    let models_stale: i64 = row.get(13)?;
    Ok(ApiPoolRow {
        id: row.get(0)?,
        name: row.get(1)?,
        vendor_id: row.get(2)?,
        endpoint_id: row.get(3)?,
        provider: row.get(4)?,
        base_url: row.get(5)?,
        custom_urls_json: row.get(6)?,
        encrypted_api_key: row.get(7)?,
        models_json: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        quota_json: row.get(11)?,
        models_updated_at: row.get(12)?,
        models_stale: models_stale != 0,
        model_details_json: row.get(14)?,
    })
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
mod tests;
