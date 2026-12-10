use super::{ApiError, AppState};
use crate::account_dirs::{
    build_account_launch_env, build_account_login_command, clean_host_api_remnants_with_backup,
    inspect_host_api_remnants, load_manifest, resolve_account_dir, save_manifest,
    uses_shared_api_replica, AccountManifest, HOST_DEFAULT_DIR_SENTINEL, ZERO_COPY_AGENTS,
};
use crate::backup;
use crate::crypto::CryptoService;
use crate::db::{Db, ProfileRow};
use crate::herdr::{env_to_btree, RunTerminalParams};
use crate::models::{
    AgentKind, AgentRuntimeCapabilities, AuthKind, CreateAntigravityAccountRequest,
    CreateProfileRequest, FetchModelsResponse, FetchedModelDetail, GlobalRuntimeSettingsResponse,
    ImportLiveRequest, ImportOAuthRequest, ProfileCheckResult, ProfileDetail,
    ProfileRuntimeSettings, ProfileRuntimeSettingsResponse, ProfileSummary, QuotaSnapshot,
    RefreshQuotasRequest, RuntimeModelOption, SecretPayload, TestEndpointRequest,
    TestEndpointResponse, UpdateProfileRequest,
};
use crate::oauth;
use crate::providers::antigravity::{
    build_account_env, build_login_command, ensure_account_home_skeleton, inspect_account_home,
    read_runtime_settings_from_account_home, resolve_account_home, AGY_ACCOUNT_HOME_ENV,
    AGY_RUNTIME_THINKING_LEVELS, HOST_DEFAULT_HOME_SENTINEL,
};
use crate::providers::{mask_secret, provider_for, RuntimeApplyContext};
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct ListProfilesQuery {
    pub agent: Option<String>,
}

/// 089 整改：列表卡片 + 该卡实时能力矩阵。能力矩阵不是 DB 字段（零迁移），
/// 由读路径按卡实时探测，前端据此裁剪模型列表里的不支持字段。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileListEntry {
    #[serde(flatten)]
    pub summary: ProfileSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_capabilities: Option<AgentRuntimeCapabilities>,
}

/// 090 S1 (C188)：OMP 已录 API 只读视图。仅暴露 provider id / 展示名 /
/// 鉴权类型与配置关联信息；绝不读取或回传凭据列、密钥字段或宿主绝对路径。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpProviderEntry {
    pub provider_id: String,
    pub display_name: String,
    pub auth_type: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    pub disabled: bool,
    #[serde(default)]
    pub configured_models: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpConfigSummary {
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub model_roles: BTreeMap<String, String>,
    #[serde(default)]
    pub enabled_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OmpProvidersResponse {
    pub providers: Vec<OmpProviderEntry>,
    pub config_summary: OmpConfigSummary,
    #[serde(default)]
    pub warning: Option<String>,
}

#[derive(Debug, Default)]
struct OmpProviderAccum {
    auth_type: Option<String>,
    display_name: Option<String>,
    base_url: Option<String>,
    api: Option<String>,
    disabled: bool,
    sources: Vec<String>,
    configured_models: Vec<String>,
}

#[derive(Debug, Default)]
struct OmpModelsProviderInfo {
    display_name: Option<String>,
    base_url: Option<String>,
    api: Option<String>,
}

#[derive(Debug, Default)]
struct OmpConfigScan {
    default_model: Option<String>,
    default_provider: Option<String>,
    model_roles: BTreeMap<String, String>,
    enabled_models: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OmpConfigSection {
    ModelRoles,
    EnabledModels,
}

/// `GET /api/v1/agents/omp/providers`：只读列出 OMP 宿主目录中已录 provider。
/// 数据源全部只读（agent.db 先复制到面板临时快照目录，再以
/// SQLITE_OPEN_READ_ONLY 打开副本），缺失文件不报错，单个来源失败仅追加非致命
/// warning。快照父目录固定为面板自己的 `data_dir/tmp`，绝不在 omp_dir 写任何文件。
pub async fn list_omp_providers(
    State(state): State<AppState>,
) -> Result<Json<OmpProvidersResponse>, ApiError> {
    let omp_dir = crate::providers::pi::pi_family_dir(&state.config.user_home, AgentKind::Omp);
    let snapshot_parent = state.config.data_dir.join("tmp");
    Ok(Json(collect_omp_providers_with_snapshot_parent(
        &omp_dir,
        &snapshot_parent,
    )))
}

/// 兼容既有调用点的薄包装：单测等无 AppState 场景默认使用系统临时目录下的
/// 面板专属快照父目录；真实 HTTP 路径始终显式传入 `data_dir/tmp`。
#[allow(dead_code)]
fn collect_omp_providers(omp_dir: &FsPath) -> OmpProvidersResponse {
    let snapshot_parent = std::env::temp_dir().join("agent-panel-omp-snapshots");
    collect_omp_providers_with_snapshot_parent(omp_dir, &snapshot_parent)
}

fn collect_omp_providers_with_snapshot_parent(
    omp_dir: &FsPath,
    snapshot_parent: &FsPath,
) -> OmpProvidersResponse {
    let mut warnings: Vec<String> = Vec::new();
    let mut acc: BTreeMap<String, OmpProviderAccum> = BTreeMap::new();

    collect_omp_providers_from_agent_db(omp_dir, snapshot_parent, &mut acc, &mut warnings);

    match read_omp_text_candidate(omp_dir, &["models.yml", "models.yaml"]) {
        Ok(Some(text)) => {
            for (provider_id, info) in scan_omp_models_yaml(&text) {
                let entry = acc.entry(provider_id).or_default();
                add_omp_source(entry, "models_yml");
                if let Some(name) = info.display_name.filter(|s| !s.trim().is_empty()) {
                    // models.yml 的 name 是唯一允许覆盖友好名/ID 的展示名来源。
                    entry.display_name = Some(name);
                }
                if let Some(base_url) = info.base_url.filter(|s| !s.trim().is_empty()) {
                    entry.base_url = Some(base_url);
                }
                if let Some(api) = info.api.filter(|s| !s.trim().is_empty()) {
                    entry.api = Some(api);
                }
            }
        }
        Ok(None) => {}
        Err(()) => push_omp_warning(
            &mut warnings,
            "models.yml 读取失败，已跳过该数据源",
        ),
    }

    // S8a / I-213：`agent.db` 是当前 OMP 的权威 provider 库。只要它存在，
    // 遗留 `auth.json` 就已被完全取代 —— 绝不读取或并入其中残留的旧 provider
    // （如 `kimi-coding` / `zai-coding-cn`）污染面板列表。仅在 `agent.db` 缺失
    // 的旧安装上保留 `auth.json` 回退兼容。以下遗留读取仍只取顶层 provider 键
    // 与 type；key/access/refresh/token 等字段不进入任何结构体，更不会写入
    // 响应或日志。
    let has_agent_db = omp_dir.join("agent.db").is_file();
    if !has_agent_db {
        let auth_path = omp_dir.join("auth.json");
        if auth_path.exists() {
            match std::fs::read_to_string(&auth_path) {
                Ok(text) => {
                    match serde_json::from_str::<BTreeMap<String, OmpLegacyAuthEntry>>(&text) {
                        Ok(entries) => {
                            for (provider_id, entry) in entries {
                                let provider_id = provider_id.trim();
                                if provider_id.is_empty() {
                                    continue;
                                }
                                let provider = acc.entry(provider_id.to_string()).or_default();
                                add_omp_source(provider, "auth_json");
                                if provider.auth_type.is_none() {
                                    provider.auth_type = normalize_omp_auth_type(entry.auth_type);
                                }
                            }
                        }
                        Err(_) => push_omp_warning(
                            &mut warnings,
                            "auth.json 解析失败，已跳过该数据源",
                        ),
                    }
                }
                Err(_) => push_omp_warning(
                    &mut warnings,
                    "auth.json 读取失败，已跳过该数据源",
                ),
            }
        }
    }

    let config_scan = match read_omp_text_candidate(omp_dir, &["config.yml", "config.yaml"]) {
        Ok(Some(text)) => Some(scan_omp_config_yaml(&text)),
        Ok(None) => None,
        Err(()) => {
            push_omp_warning(
                &mut warnings,
                "config.yml 读取失败，已跳过该数据源",
            );
            None
        }
    };

    let (default_model, model_roles, enabled_models) = if let Some(scan) = config_scan {
        // 配置只用于给已发现 provider 补充模型提示，绝不凭空新增“未录 API”。
        for value in scan.model_roles.values() {
            attach_omp_model_ref(&mut acc, value);
        }
        for value in &scan.enabled_models {
            attach_omp_model_ref(&mut acc, value);
        }
        if let (Some(default_provider), Some(default_model)) =
            (scan.default_provider.as_deref(), scan.default_model.as_deref())
        {
            attach_omp_model_for_provider(&mut acc, default_provider, default_model);
        }
        let summary_default = scan
            .default_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                scan.model_roles.get("default").map(|raw| {
                    split_omp_model_ref(raw)
                        .map(|(_, model)| model)
                        .unwrap_or_else(|| strip_omp_thinking_suffix(raw))
                })
            });
        (summary_default, scan.model_roles, scan.enabled_models)
    } else {
        (None, BTreeMap::new(), Vec::new())
    };

    let mut providers: Vec<OmpProviderEntry> = Vec::with_capacity(acc.len());
    for (provider_id, accum) in acc {
        let mut configured_models = accum.configured_models;
        configured_models.sort();
        configured_models.dedup();
        let display_name = accum
            .display_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| friendly_omp_provider_name(&provider_id).map(str::to_string))
            .unwrap_or_else(|| provider_id.clone());
        let auth_type = accum
            .auth_type
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "api_key".to_string());
        providers.push(OmpProviderEntry {
            provider_id,
            display_name,
            auth_type,
            sources: accum.sources,
            base_url: accum.base_url,
            api: accum.api,
            disabled: accum.disabled,
            configured_models,
        });
    }

    OmpProvidersResponse {
        providers,
        config_summary: OmpConfigSummary {
            default_model,
            model_roles,
            enabled_models,
        },
        warning: if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("；"))
        },
    }
}

#[derive(Debug, Default, Deserialize)]
struct OmpLegacyAuthEntry {
    #[serde(rename = "type", default)]
    auth_type: Option<String>,
}

/// 快照临时目录 RAII 守卫：无论成功、失败、提前 return 还是 panic，读完即删。
struct SnapshotDirGuard(PathBuf);

impl Drop for SnapshotDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn create_omp_snapshot_dir(snapshot_parent: &FsPath) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(snapshot_parent)?;
    let snapshot_dir = snapshot_parent.join(format!("omp-db-snapshot-{}", Uuid::new_v4()));
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&snapshot_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // 显式 set_permissions，防止进程 umask 放大临时目录权限。
        std::fs::set_permissions(&snapshot_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(snapshot_dir)
}

fn collect_omp_providers_from_agent_db(
    omp_dir: &FsPath,
    snapshot_parent: &FsPath,
    acc: &mut BTreeMap<String, OmpProviderAccum>,
    warnings: &mut Vec<String>,
) {
    let db_path = omp_dir.join("agent.db");
    if !db_path.exists() {
        return;
    }

    // 真实 omp 的 agent.db 使用 SQLite WAL 模式。若直接在 omp_dir 内以只读方式打开，
    // SQLite 仍会在源目录新建或改写 agent.db-wal / agent.db-shm 伴生文件，违反
    // 「不写任何 omp 文件」的只读合同。因此先把 agent.db（以及可能存在的 -wal）
    // 复制到面板自己的临时快照目录，再在副本上只读查询；-shm 绝不复制，由 SQLite
    // 在快照目录内按 WAL 自行重建。
    let snapshot_dir = match create_omp_snapshot_dir(snapshot_parent) {
        Ok(dir) => dir,
        Err(_) => {
            push_omp_warning(warnings, "agent.db 快照目录创建失败，已跳过该数据源");
            return;
        }
    };
    // 守卫必须声明在 Connection 之前：Drop 顺序保证连接先关闭句柄，守卫后删目录。
    let _snapshot_guard = SnapshotDirGuard(snapshot_dir.clone());

    let snapshot_db = snapshot_dir.join("agent.db");
    if std::fs::copy(&db_path, &snapshot_db).is_err() {
        push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
        return;
    }
    let mut snapshot_files = vec![snapshot_db.clone()];

    // 未 checkpoint 的 WAL 帧里可能有最新行，必须一并复制；没有 -wal（NotFound）
    // 属于正常情况，其余复制错误按该数据源失败处理。
    let wal_src = omp_dir.join("agent.db-wal");
    let snapshot_wal = snapshot_dir.join("agent.db-wal");
    match std::fs::copy(&wal_src, &snapshot_wal) {
        Ok(_) => snapshot_files.push(snapshot_wal),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
            return;
        }
    }

    // 副本仅当前进程可读：既防止敏感内容被其他用户读取，也避免源文件的只读权限
    // 影响 SQLite 在副本目录内按 WAL 重建 -shm。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in &snapshot_files {
            if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).is_err() {
                push_omp_warning(warnings, "agent.db 快照复制失败，已跳过该数据源");
                return;
            }
        }
    }

    // C188：只在快照副本上只读打开，绝不重试写锁、绝不在 omp_dir 创建任何文件。
    let conn = match rusqlite::Connection::open_with_flags(
        &snapshot_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) {
        Ok(conn) => conn,
        Err(_) => {
            push_omp_warning(
                warnings,
                "agent.db 只读打开失败，已跳过该数据源",
            );
            return;
        }
    };

    // 白名单三列：绝不 SELECT data / salt / identity_key。
    let rows: rusqlite::Result<Vec<(Option<String>, Option<String>, Option<String>)>> = (|| {
        let mut stmt = conn.prepare(
            "SELECT provider, credential_type, disabled_cause FROM auth_credentials ORDER BY id ASC",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in mapped {
            out.push(row?);
        }
        Ok(out)
    })();

    match rows {
        Ok(rows) => {
            for (provider, credential_type, disabled_cause) in rows {
                let Some(provider) = provider.as_deref().map(str::trim).filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let entry = acc.entry(provider.to_string()).or_default();
                add_omp_source(entry, "agent_db");
                if entry.auth_type.is_none() {
                    entry.auth_type = normalize_omp_auth_type(credential_type);
                }
                if disabled_cause
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    entry.disabled = true;
                }
            }
        }
        Err(_) => push_omp_warning(
            warnings,
            "agent.db 只读读取失败，已跳过该数据源",
        ),
    }
}

fn normalize_omp_auth_type(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn add_omp_source(entry: &mut OmpProviderAccum, source: &str) {
    if !entry.sources.iter().any(|s| s == source) {
        entry.sources.push(source.to_string());
    }
}

fn push_omp_warning(warnings: &mut Vec<String>, warning: &str) {
    if !warnings.iter().any(|s| s == warning) {
        warnings.push(warning.to_string());
    }
}

fn read_omp_text_candidate(omp_dir: &FsPath, names: &[&str]) -> Result<Option<String>, ()> {
    for name in names {
        let path = omp_dir.join(name);
        if path.exists() {
            return std::fs::read_to_string(path).map(Some).map_err(|_| ());
        }
    }
    Ok(None)
}

fn friendly_omp_provider_name(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "zhipu-coding-plan" => Some("智谱 Coding Plan"),
        "kimi-code" => Some("Kimi Code"),
        "kimi-code-global" => Some("Kimi Code (Global)"),
        "deepseek" => Some("DeepSeek"),
        "opencode-go" => Some("OpenCode Go"),
        "moonshot" => Some("Moonshot"),
        "anthropic" => Some("Anthropic"),
        "openai" => Some("OpenAI"),
        "google" => Some("Google"),
        "zai" => Some("Z.AI"),
        _ => None,
    }
}

fn attach_omp_model_ref(acc: &mut BTreeMap<String, OmpProviderAccum>, raw: &str) {
    let Some((provider_id, model)) = split_omp_model_ref(raw) else {
        return;
    };
    attach_omp_model_for_provider(acc, &provider_id, &model);
}

fn attach_omp_model_for_provider(
    acc: &mut BTreeMap<String, OmpProviderAccum>,
    provider_id: &str,
    model: &str,
) {
    let Some(entry) = acc.get_mut(provider_id.trim()) else {
        return;
    };
    let model = strip_omp_thinking_suffix(model.trim());
    if !model.is_empty() && !entry.configured_models.iter().any(|m| m == &model) {
        entry.configured_models.push(model);
    }
}

fn split_omp_model_ref(raw: &str) -> Option<(String, String)> {
    let raw = raw.trim();
    let (provider_id, model) = raw.split_once('/')?;
    let provider_id = provider_id.trim();
    let model = strip_omp_thinking_suffix(model.trim());
    if provider_id.is_empty() || model.is_empty() {
        return None;
    }
    Some((provider_id.to_string(), model))
}

fn strip_omp_thinking_suffix(model: &str) -> String {
    const THINKING_LEVELS: &[&str] = &[
        "off", "none", "minimal", "low", "medium", "high", "xhigh", "max",
    ];
    if let Some((base, level)) = model.rsplit_once(':') {
        let level = level.trim().to_ascii_lowercase();
        if !base.trim().is_empty() && THINKING_LEVELS.contains(&level.as_str()) {
            return base.trim().to_string();
        }
    }
    model.trim().to_string()
}

/// 轻量行级 YAML 扫描：只提取 `providers.<id>` 的直接非密标量属性。
/// 任何 apiKey / key / token / secret 行直接丢弃，既不进入结构体也不写日志。
fn scan_omp_models_yaml(text: &str) -> BTreeMap<String, OmpModelsProviderInfo> {
    let mut providers: BTreeMap<String, OmpModelsProviderInfo> = BTreeMap::new();
    let mut in_providers = false;
    let mut providers_indent = 0usize;
    let mut provider_indent: Option<usize> = None;
    let mut current_provider: Option<String> = None;

    for raw_line in text.lines() {
        let line = omp_yaml_strip_comment(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let indent = omp_yaml_indent(line);
        let trimmed = line.trim_start();

        if !in_providers {
            if let Some((key, _)) = omp_yaml_split_key_value(trimmed) {
                if omp_yaml_unquote(&key) == "providers" {
                    in_providers = true;
                    providers_indent = indent;
                    provider_indent = None;
                    current_provider = None;
                }
            }
            continue;
        }

        if indent <= providers_indent {
            in_providers = false;
            provider_indent = None;
            current_provider = None;
            continue;
        }

        if provider_indent.is_none() {
            provider_indent = Some(indent);
        }
        let p_indent = provider_indent.unwrap_or(indent);
        if indent < p_indent {
            in_providers = false;
            provider_indent = None;
            current_provider = None;
            continue;
        }

        if indent == p_indent {
            current_provider = None;
            if trimmed.starts_with("- ") {
                continue;
            }
            let Some((key, value)) = omp_yaml_split_key_value(trimmed) else {
                continue;
            };
            let provider_id = omp_yaml_unquote(&key);
            if provider_id.is_empty() {
                continue;
            }
            let value = value.trim();
            if value.is_empty() || value == "{}" {
                providers.entry(provider_id.clone()).or_default();
                current_provider = Some(provider_id);
            }
            continue;
        }

        // 只接受 provider 的直接子标量；更深层的 models[] 属性一律忽略。
        if indent != p_indent + 2 {
            continue;
        }
        let Some(provider_id) = current_provider.as_deref() else {
            continue;
        };
        let Some((key, value)) = omp_yaml_split_key_value(trimmed) else {
            continue;
        };
        let key = omp_yaml_unquote(&key);
        if is_omp_secret_yaml_key(&key) {
            continue;
        }
        let value = omp_yaml_unquote(&value);
        if value.trim().is_empty() {
            continue;
        }
        let Some(info) = providers.get_mut(provider_id) else {
            continue;
        };
        match key.as_str() {
            "name" => info.display_name = Some(value),
            "baseUrl" => info.base_url = Some(value),
            "api" => info.api = Some(value),
            _ => {}
        }
    }

    providers
}

fn is_omp_secret_yaml_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
        || lower == "key"
        || lower.ends_with("key")
}

/// `config.yml` 只取展示信息：defaultModel / modelRoles / enabledModels。
fn scan_omp_config_yaml(text: &str) -> OmpConfigScan {
    let mut scan = OmpConfigScan::default();
    let mut section: Option<OmpConfigSection> = None;
    let mut section_child_indent: Option<usize> = None;

    for raw_line in text.lines() {
        let line = omp_yaml_strip_comment(raw_line);
        if line.trim().is_empty() {
            continue;
        }
        let indent = omp_yaml_indent(line);
        let trimmed = line.trim_start();

        if indent == 0 {
            section = None;
            section_child_indent = None;
            let Some((raw_key, raw_value)) = omp_yaml_split_key_value(trimmed) else {
                continue;
            };
            let key = omp_yaml_unquote(&raw_key);
            let value = raw_value.trim();
            match key.as_str() {
                "defaultModel" => {
                    let value = omp_yaml_unquote(value);
                    if !value.trim().is_empty() {
                        scan.default_model = Some(value);
                    }
                }
                "defaultProvider" => {
                    let value = omp_yaml_unquote(value);
                    if !value.trim().is_empty() {
                        scan.default_provider = Some(value);
                    }
                }
                "modelRoles" => {
                    if value.starts_with('{') {
                        for (role, model) in parse_omp_inline_map(value) {
                            if !role.trim().is_empty() {
                                scan.model_roles.insert(role, model);
                            }
                        }
                    } else {
                        section = Some(OmpConfigSection::ModelRoles);
                    }
                }
                "enabledModels" => {
                    if value.starts_with('[') {
                        for model in parse_omp_inline_list(value) {
                            push_omp_unique(&mut scan.enabled_models, model);
                        }
                    } else {
                        section = Some(OmpConfigSection::EnabledModels);
                    }
                }
                _ => {}
            }
            continue;
        }

        let Some(current_section) = section else {
            continue;
        };
        if section_child_indent.is_none() {
            section_child_indent = Some(indent);
        }
        if indent != section_child_indent.unwrap_or(indent) {
            continue;
        }
        match current_section {
            OmpConfigSection::ModelRoles => {
                let Some((role, model)) = omp_yaml_split_key_value(trimmed) else {
                    continue;
                };
                let role = omp_yaml_unquote(&role);
                if role.trim().is_empty() {
                    continue;
                }
                scan.model_roles.insert(role, omp_yaml_unquote(&model));
            }
            OmpConfigSection::EnabledModels => {
                let Some(model) = trimmed.strip_prefix("- ") else {
                    continue;
                };
                let model = omp_yaml_unquote(model);
                if !model.trim().is_empty() {
                    push_omp_unique(&mut scan.enabled_models, model);
                }
            }
        }
    }

    scan
}

fn push_omp_unique(values: &mut Vec<String>, value: String) {
    if !value.trim().is_empty() && !values.iter().any(|v| v == &value) {
        values.push(value);
    }
}

fn parse_omp_inline_list(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    omp_split_top_level(inner, ',')
        .into_iter()
        .map(omp_yaml_unquote)
        .filter(|s| !s.trim().is_empty())
        .collect()
}

fn parse_omp_inline_map(raw: &str) -> Vec<(String, String)> {
    let inner = raw
        .trim()
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(raw);
    omp_split_top_level(inner, ',')
        .into_iter()
        .filter_map(|part| {
            let (key, value) = omp_yaml_split_key_value(part)?;
            let key = omp_yaml_unquote(&key);
            if key.trim().is_empty() {
                return None;
            }
            Some((key, omp_yaml_unquote(&value)))
        })
        .collect()
}

fn omp_yaml_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn omp_yaml_strip_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_double {
            match ch {
                '\\' => {
                    chars.next();
                }
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if matches!(chars.peek(), Some((_, '\''))) {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '#' if idx == 0
                || raw[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace) =>
            {
                return raw[..idx].trim_end();
            }
            _ => {}
        }
    }
    raw.trim_end()
}

fn omp_yaml_split_key_value(raw: &str) -> Option<(String, String)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_double {
            match ch {
                '\\' => {
                    chars.next();
                }
                '"' => in_double = false,
                _ => {}
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if matches!(chars.peek(), Some((_, '\''))) {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            ':' => {
                let key = raw[..idx].trim();
                if key.is_empty() {
                    return None;
                }
                return Some((key.to_string(), raw[idx + 1..].trim().to_string()));
            }
            _ => {}
        }
    }
    None
}

fn omp_yaml_unquote(raw: &str) -> String {
    let value = raw.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch != '\\' {
                out.push(ch);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        }
        return out;
    }
    if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
        return value[1..value.len() - 1].replace("''", "'");
    }
    value.to_string()
}

fn omp_split_top_level(raw: &str, delimiter: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in raw.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            _ if ch == delimiter => {
                parts.push(raw[start..idx].trim());
                start = idx + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(raw[start..].trim());
    parts.into_iter().filter(|s| !s.is_empty()).collect()
}

pub async fn list_profiles(
    State(state): State<AppState>,
    Query(query): Query<ListProfilesQuery>,
) -> Result<Json<Vec<ProfileListEntry>>, ApiError> {
    let agent = match query.agent.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw) => {
            Some(AgentKind::from_str(raw).map_err(|e| ApiError::bad_request(e.to_string()))?)
        }
        None => None,
    };

    let mut profiles = state.db.list_profiles(agent)?;
    // 老 API 卡惰性迁移：仅对缺 runtime_settings 的 ApiKey 卡逐个回填
    // （解密 + 落盘一次），后续列表查询零解密。单卡失败不阻塞整张列表。
    for p in profiles.iter_mut() {
        if p.runtime_settings.is_none()
            && p.auth_kind == AuthKind::ApiKey
            && supports_runtime_settings_agent(p.agent)
        {
            if let Some(row) = state.db.get_profile(&p.id)? {
                match ensure_api_runtime_settings_seeded(&state, &row) {
                    Ok(Some(seeded)) => p.runtime_settings = Some(seeded),
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(
                            "lazy runtime-settings seed failed for profile '{}': {}",
                            p.name,
                            err.message
                        );
                    }
                }
            }
        }
    }
    // I-064: Pi 多厂商共存态实时标注（provider_id / 是否当前生效密钥）。
    annotate_pi_live_status(&state, &mut profiles);
    // 074 S1：宿主默认目录元数据运行态标注（isHostDefault / hostApiRemnants）。
    annotate_host_default_metadata(&state, &mut profiles);
    // 089 整改：能力矩阵读时裁剪。Pi 扩展探测整张列表只做一次（仅当存在 Pi
    // 卡时才探测），随后逐卡按自身 agent/authKind 求 caps；过滤只作用于本次
    // 响应副本，绝不回写 DB（历史残留字段在下次保存时由写路径清理）。
    let pi_subagents_installed = profiles
        .iter()
        .any(|p| p.agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
    let mut entries = Vec::with_capacity(profiles.len());
    for mut p in profiles {
        let caps = runtime_capabilities_for_paths(
            p.agent,
            Some(p.auth_kind),
            pi_subagents_installed,
            &state.config.data_dir,
            &state.config.user_home,
        );
        // C182：存储裁剪仅按 TOML 静态 support="no"（pi_subagents_installed = None），
        // 避免运行时环境探测缺失洗掉 partial 能力已存配置；返回 UI 的 caps 仍用实时探测。
        let storage_caps = runtime_capabilities_for_paths(
            p.agent,
            Some(p.auth_kind),
            None,
            &state.config.data_dir,
            &state.config.user_home,
        );
        if let Some(rt) = p.runtime_settings.as_mut() {
            strip_unsupported_runtime_settings(rt, &storage_caps);
        }
        entries.push(ProfileListEntry {
            summary: p,
            runtime_capabilities: Some(caps),
        });
    }
    Ok(Json(entries))
}

pub async fn get_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileDetail>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // 老卡惰性回填后，再对 ApiKey 卡做只读视图投影（不改密文）。
    let mut summary = row.summary.clone();
    summary.runtime_settings = ensure_api_runtime_settings_seeded(&state, &row)?;
    let mut payload = decrypt_row_payload(&state, &row)?;
    if summary.auth_kind == AuthKind::ApiKey {
        if let Some(rt) = summary.runtime_settings.as_ref() {
            if supports_runtime_settings_agent(summary.agent) {
                apply_runtime_settings_overlay_to_api_view(
                    summary.agent,
                    rt,
                    &mut summary.model,
                    &mut payload.provider_options,
                );
            }
        }
    }
    let has_api_key = payload
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let mut extra_env_keys: Vec<String> = payload.extra_env.keys().cloned().collect();
    extra_env_keys.sort();
    let mut snapshot_files: Vec<String> = payload.files.keys().cloned().collect();
    snapshot_files.sort();

    // I-064: Pi 多厂商共存态实时标注（provider_id / 是否当前生效密钥）。
    annotate_pi_live_status_one(&state, &mut summary);
    // 074 S1：宿主默认目录元数据运行态标注（isHostDefault / hostApiRemnants）。
    annotate_host_default_metadata_one(&state, &mut summary);
    // 089 整改：单卡详情读时裁剪不支持字段（仅按 TOML 静态 support="no"，绝不回写 DB）。
    let storage_caps = runtime_capabilities_for_paths(
        summary.agent,
        Some(summary.auth_kind),
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    if let Some(rt) = summary.runtime_settings.as_mut() {
        strip_unsupported_runtime_settings(rt, &storage_caps);
    }

    Ok(Json(ProfileDetail {
        summary,
        has_api_key,
        extra_env_keys,
        snapshot_files,
        provider_options: payload.provider_options,
    }))
}

pub async fn reveal_profile_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let payload = decrypt_row_payload(&state, &row)?;
    let api_key = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(Json(json!({
        "hasApiKey": api_key.is_some(),
        "apiKey": api_key,
    })))
}

fn is_sensitive_option_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("secret")
        || lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("private_key")
        || lower.contains("privatekey")
        || matches!(
            lower.as_str(),
            "token"
                | "auth_token"
                | "authtoken"
                | "access_token"
                | "accesstoken"
                | "refresh_token"
                | "refreshtoken"
        )
}

fn sanitize_provider_options(raw: HashMap<String, String>) -> HashMap<String, String> {
    raw.into_iter()
        .filter_map(|(k, v)| {
            let k_trim = k.trim().to_string();
            let v_trim = v.trim().to_string();
            if k_trim.is_empty() || v_trim.is_empty() || is_sensitive_option_key(&k_trim) {
                None
            } else {
                Some((k_trim, v_trim))
            }
        })
        .collect()
}

/// D4（088 S2）：omp 退出配置体系 —— 所有配置写入口统一以该文案 400 拒绝；
/// 历史档案展示、激活默认标记与已有实例启动保持可用（C158 定稿范围）。
const OMP_CONFIG_RETIRED_MESSAGE: &str = "omp 已退出配置体系，仅保留历史档案展示与已有实例启动";

/// D4 守卫：omp 的档案创建 / 导入 / 更新 / 鉴权 / 运行设置 / 模型与额度刷新
/// 等配置入口一律在触发任何读写之前拒绝。
fn guard_omp_config_entry(agent: AgentKind) -> Result<(), ApiError> {
    if agent == AgentKind::Omp {
        return Err(ApiError::bad_request(OMP_CONFIG_RETIRED_MESSAGE));
    }
    Ok(())
}

/// `zcode` / `devin` / `antigravity` / `gemini` 仅支持官方鉴权（快照登录 / OAuth），拒绝第三方 API 预设注入。
fn validate_auth_kind_for_agent(agent: AgentKind, auth_kind: AuthKind) -> Result<(), ApiError> {
    if auth_kind == AuthKind::ApiKey && !agent.supports_api_preset() {
        return Err(ApiError::bad_request(format!(
            "{agent} 仅支持官方鉴权/快照登录，不支持第三方 API 注入"
        )));
    }
    Ok(())
}

pub async fn create_profile(
    State(state): State<AppState>,
    Json(req): Json<CreateProfileRequest>,
) -> Result<(StatusCode, Json<ProfileSummary>), ApiError> {
    guard_omp_config_entry(req.agent)?;
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("Profile 名称不能为空"));
    }

    let auth_kind = req.auth_kind.unwrap_or(AuthKind::ApiKey);
    validate_auth_kind_for_agent(req.agent, auth_kind)?;
    let api_key = req
        .api_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = req
        .base_url
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = req
        .model
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let files = req.files.unwrap_or_default();

    if auth_kind == AuthKind::ApiKey && api_key.is_none() && files.is_empty() {
        return Err(ApiError::bad_request("API Key 不能为空"));
    }

    let payload = SecretPayload {
        api_key: api_key.clone(),
        base_url: base_url.clone(),
        model: model.clone(),
        extra_env: req.extra_env.unwrap_or_default(),
        files,
        provider_options: sanitize_provider_options(req.provider_options.unwrap_or_default()),
    };

    let credential_hint = api_key.as_deref().map(mask_secret).or_else(|| {
        (!payload.files.is_empty()).then(|| format!("{} 个快照文件", payload.files.len()))
    });

    // S2 单源：新建 API 卡即时从表单字段提取初始运行配置。R1：API 卡永远
    // `Some`——空提取也落 `{}`（而非 NULL），list/get 的
    // `runtime_settings.is_none()` 惰性回填门从此自然短路；官方鉴权卡保持
    // 旧语义（非空才落盘）。
    let runtime_settings_seeded =
        if auth_kind == AuthKind::ApiKey && supports_runtime_settings_agent(req.agent) {
            Some(extract_runtime_settings_from_payload(req.agent, &payload))
        } else {
            None
        };

    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    let summary = ProfileSummary {
        id: Uuid::new_v4().to_string(),
        agent: req.agent,
        name,
        auth_kind,
        base_url,
        model,
        credential_hint,
        tags: req.tags.unwrap_or_default(),
        notes: req
            .notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        is_active_default: false,
        created_at: now.clone(),
        updated_at: now,
        last_checked_at: None,
        last_check_status: None,
        last_check_message: None,
        quota: None,
        runtime_settings: runtime_settings_seeded.clone(),
        cached_models: None,
        pi_provider_id: None,
        pi_live_enabled: None,
        is_host_default: None,
        host_api_remnants: None,
    };

    let row = ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    };
    state.db.insert_profile(&row)?;
    // `insert_profile` 不写 runtime_settings_json 列；非空时补一次纯配置落盘
    // （沿用 created_at，不改变卡片新鲜度）。
    if let Some(settings) = runtime_settings_seeded.as_ref() {
        state
            .db
            .update_runtime_settings(&summary.id, Some(settings), &summary.created_at)?;
    }

    // Stage-049 提交即接入：Pi/OMP ApiKey 卡创建后自动经共存通道写入宿主
    // `<agent_dir>/auth.json`（硬红线：settings.json 绝不创建/修改，既有默认
    // 模型纹丝不动），并清除同 provider_id 旧卡的 is_active_default。I-041
    // 红线：CLI 未安装且非测试构建 → 跳过写盘（仅保存预设）。
    if matches!(req.agent, AgentKind::Pi | AgentKind::Omp)
        && auth_kind == AuthKind::ApiKey
        && api_key.is_some()
        && (cfg!(test) || crate::config::is_agent_cli_installed(req.agent))
    {
        let agent = req.agent;
        let switch_lock = crate::quota::agent_switch_lock(agent);
        let _auto_attach_guard = switch_lock.lock().await;
        let provider_id = crate::providers::pi::resolve_provider_and_api(&payload).0;
        let auto_payload = payload.clone();
        let user_home = state.config.user_home.clone();
        tokio::task::spawn_blocking(move || {
            crate::providers::pi::apply_pi_provider_coexist_in(
                &crate::providers::pi::pi_family_dir(&user_home, agent),
                &auto_payload,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("pi-family auto-attach task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("pi-family auto-attach failed: {e}")))?;
        clear_same_provider_active_default(&state, agent, &provider_id, &summary.id);
        refresh_rotate_snapshot_best_effort(&state);
    }

    // I-064: 新建 Pi 卡也回带实时共存态（049 提交即接入后通常已是
    // piLiveEnabled = true）。
    let mut response_summary = summary;
    annotate_pi_live_status_one(&state, &mut response_summary);
    Ok((StatusCode::CREATED, Json(response_summary)))
}

pub async fn import_live(
    State(state): State<AppState>,
    Json(req): Json<ImportLiveRequest>,
) -> Result<(StatusCode, Json<ProfileSummary>), ApiError> {
    // D4（088 S2）：omp 快照导入拒止（必须在 capture_live 读盘之前）。
    guard_omp_config_entry(req.agent)?;
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("Profile 名称不能为空"));
    }

    // D-017（063 S1）：五家零拷贝平台拒绝本机凭据快照拷贝入库——在触发任何
    // 本机文件读取（capture_live）之前立即拒止并中文引导。
    if ZERO_COPY_AGENTS.contains(&req.agent) {
        return Err(ApiError::bad_request(format!(
            "{agent} 已统一切换为 D-017 零拷贝账号目录方案，不再拷贝本机凭据快照入库；请通过「新建 / 绑定账号」选择「绑定宿主主号」免重登接入",
            agent = req.agent
        )));
    }

    let user_home = state.config.user_home.clone();
    let agent = req.agent;
    let (payload, hint) = tokio::task::spawn_blocking(move || {
        let provider = provider_for(agent);
        provider.capture_live(&user_home)
    })
    .await
    .map_err(|e| ApiError::internal(format!("capture task failed: {e}")))?
    .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();

    let summary = ProfileSummary {
        id: Uuid::new_v4().to_string(),
        agent: req.agent,
        name,
        auth_kind: AuthKind::LiveSnapshot,
        base_url: payload.base_url.clone(),
        model: payload.model.clone(),
        credential_hint: Some(hint),
        tags: req.tags.unwrap_or_default(),
        notes: req
            .notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        is_active_default: false,
        created_at: now.clone(),
        updated_at: now,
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
    };

    let row = ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    };
    state.db.insert_profile(&row)?;

    Ok((StatusCode::CREATED, Json(summary)))
}

pub async fn import_oauth(
    State(state): State<AppState>,
    Json(req): Json<ImportOAuthRequest>,
) -> Result<(StatusCode, Json<ProfileSummary>), ApiError> {
    // D4（088 S2）：omp 鉴权导入拒止（必须先于任何凭据解析/入库）。
    guard_omp_config_entry(req.agent)?;
    let raw_json = req
        .raw_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // D-017（063 S1）：五家零拷贝平台（ZERO_COPY_AGENTS）统一拒止粘贴 OAuth
    // JSON 拷贝入库（Claude 沿用 I-094 精确文案，其余四家与其看齐；rawJson
    // 绝不回显），与 start_session / parse_native_oauth_import 的拒止对齐。
    if ZERO_COPY_AGENTS.contains(&req.agent) {
        if req.agent == AgentKind::Claude {
            return Err(ApiError::bad_request(
                "Claude 官方订阅已切换为 D-017 合规独立账号目录方案（由原版 claude CLI 原生登录与自管续期），面板不再接受 OAuth JSON 粘贴入库；请通过「新建独立账号」流程创建并登录",
            ));
        }
        return Err(ApiError::bad_request(format!(
            "{agent} 官方订阅已统一切换为 D-017 零拷贝独立账号目录方案（由原版 CLI 官方登录与自管续期），面板不再接受 OAuth JSON 粘贴入库；请通过「新建 / 绑定账号」向导选择「绑定宿主主号」或「新建独立副号」",
            agent = req.agent
        )));
    }

    // D-015 方案 A1：Antigravity 的伪造 OAuth / refreshToken 代发链路已整体移除，
    // parse_native_oauth_import 对 Antigravity 统一返回 400 并引导合规建号。
    let (payload, hint) = if let Some(raw) = raw_json {
        oauth::parse_native_oauth_import(req.agent, raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?
    } else {
        return Err(ApiError::bad_request("请粘贴有效的 OAuth JSON 凭据"));
    };

    let summary = oauth::save_oauth_profile(
        &state.db,
        &state.crypto,
        req.agent,
        req.name,
        payload,
        hint,
        req.tags,
        req.notes,
    )?;

    Ok((StatusCode::CREATED, Json(summary)))
}

/// D-015 方案 A1：新建 Antigravity 账号卡（零 token 入库）。主号仅在卡内记录
/// `AGY_ACCOUNT_HOME=__HOST_DEFAULT__` 哨兵；副号在 `antigravity_accounts_dir()`
/// 下创建专属账号目录骨架。凭据永远只存在于账号目录内，由原版 agy 管理。
pub async fn create_antigravity_account(
    State(state): State<AppState>,
    Json(req): Json<CreateAntigravityAccountRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("账号名称不能为空"));
    }
    // 契约主规范是前端 `types/api.ts` 的 "host_default"（下划线）；兼容早期
    // "host-default"（中划线）拼写，isolated 为独立副号。
    let is_host_default = match req.mode.trim() {
        "host_default" | "host-default" => true,
        "isolated" => false,
        other => {
            return Err(ApiError::bad_request(format!(
                "无效的 mode '{other}'：仅支持 host_default（宿主主号）或 isolated（独立副号）"
            )))
        }
    };

    let user_home = state.config.user_home.clone();
    let mut payload = SecretPayload::default();
    let target_home = if is_host_default {
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            HOST_DEFAULT_HOME_SENTINEL.to_string(),
        );
        user_home.clone()
    } else {
        let dir_id = Uuid::new_v4().simple().to_string();
        let account_dir = state
            .config
            .antigravity_accounts_dir()
            .join(format!("account-{}", &dir_id[..8]));
        let task_dir = account_dir.clone();
        tokio::task::spawn_blocking(move || ensure_account_home_skeleton(&task_dir, &user_home))
            .await
            .map_err(|e| ApiError::internal(format!("account skeleton task failed: {e}")))?
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            account_dir.display().to_string(),
        );
        account_dir
    };

    let hint = if is_host_default {
        "宿主主号（零拷贝）".to_string()
    } else {
        "独立账号目录（零拷贝）".to_string()
    };
    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    let summary = ProfileSummary {
        id: Uuid::new_v4().to_string(),
        agent: AgentKind::Antigravity,
        name,
        auth_kind: AuthKind::OAuth,
        base_url: None,
        model: None,
        credential_hint: Some(hint),
        tags: req.tags.unwrap_or_default(),
        notes: req
            .notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        is_active_default: false,
        created_at: now.clone(),
        updated_at: now,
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
    };
    state.db.insert_profile(&ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    })?;
    // 契约 AT2 / 前端 `AntigravityAccountResponse`：除 profile 外还必须回带
    // accountHome / loginCommand / isHostDefault（否则前端一键登录终端失效）。
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "profile": summary,
            "accountHome": target_home.display().to_string(),
            "loginCommand": build_login_command(&target_home, is_host_default),
            "isHostDefault": is_host_default,
        })),
    ))
}

/// D-015 方案 A1：为 Antigravity 账号卡拉起原版 agy 交互登录终端
/// （cwd = user_home，env 绑定该账号目录；零 token 读写）。
pub async fn antigravity_login_terminal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    if row.summary.agent != AgentKind::Antigravity {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 Antigravity 账号卡"
        )));
    }
    // I-041 同款门禁：cargo test 构建默认跳过本机安装探测（保持离线测试稳定），
    // 生产构建恒校验。
    if !cfg!(test) && !crate::config::is_agent_cli_installed(AgentKind::Antigravity) {
        return Err(ApiError::bad_request(
            "本机未安装 Antigravity CLI（agy），无法打开登录终端；安装后即可使用",
        ));
    }

    let payload = decrypt_row_payload(&state, &row)?;
    let user_home = state.config.user_home.clone();
    let (target_home, is_host_default) = resolve_account_home(&payload, &user_home)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !is_host_default {
        let task_dir = target_home.clone();
        let task_user = user_home.clone();
        tokio::task::spawn_blocking(move || ensure_account_home_skeleton(&task_dir, &task_user))
            .await
            .map_err(|e| ApiError::internal(format!("account skeleton task failed: {e}")))?
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    let login_command = build_login_command(&target_home, is_host_default);
    let env = build_account_env(&target_home, is_host_default);

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), "antigravity".to_string());
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.purpose".to_string(), "agy-login".to_string());
    let terminal_name = format!(
        "agy-login-{}",
        row.summary.id.chars().take(8).collect::<String>()
    );
    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec!["agy".to_string()],
            cwd: user_home.display().to_string(),
            name: Some(terminal_name),
            env: env_to_btree(env),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    // 契约 AT2 / 前端 `AntigravityLoginTerminalResponse`：`terminal` 与
    // `address` 同值，并回带 accountHome（否则前端读 res.terminal 为 undefined）。
    Ok(Json(json!({
        "terminal": term.address.clone(),
        "address": term.address,
        "name": term.name,
        "accountHome": target_home.display().to_string(),
        "defaultHome": target_home.display().to_string(),
        "isHostDefault": is_host_default,
        "loginCommand": login_command,
    })))
}

/// D-017：POST /api/v1/profiles/accounts 请求体（camelCase 线格式，与前端
/// `CreateZeroCopyAccountRequest` 同源；agent 用 String 以便未知平台返回 400）。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateZeroCopyAccountRequest {
    pub agent: String,
    pub name: String,
    pub mode: String,
    pub import_host_credentials: Option<bool>,
    pub tags: Option<Vec<String>>,
    pub notes: Option<String>,
    /// D-021：`host_default` 建号时可选先备份并清理宿主默认目录内的旧第三方
    /// API 残留（真实官方 OAuth 凭据绝不删）；响应恒附 `hostApiRemnants`。
    #[serde(default)]
    pub clean_host_api_remnants: Option<bool>,
}

/// D-017：五平台统一零拷贝建号（host_default 绑定宿主默认目录 / isolated 新建
/// 独立副号目录）。零拷贝入库仅存目录指针（`PANEL_ACCOUNT_DIR`，Antigravity
/// 沿用 `AGY_ACCOUNT_HOME`），凭据永不入库；Antigravity 委托既有流程 100%
/// 兼容存量。
pub async fn create_zero_copy_account(
    State(state): State<AppState>,
    Json(req): Json<CreateZeroCopyAccountRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let agent = AgentKind::from_str(req.agent.trim())
        .map_err(|e| ApiError::bad_request(format!("无效的 agent '{}': {e}", req.agent.trim())))?;
    if !ZERO_COPY_AGENTS.contains(&agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 不支持零拷贝账号目录（仅 antigravity/claude/codex/kimi/grok）",
            agent
        )));
    }
    // Antigravity 委托既有 D-015 流程（AGY_ACCOUNT_HOME + agy 语义 100% 兼容）。
    if agent == AgentKind::Antigravity {
        let inner = CreateAntigravityAccountRequest {
            name: req.name,
            mode: req.mode,
            tags: req.tags,
            notes: req.notes,
        };
        let (status, Json(mut val)) = create_antigravity_account(State(state), Json(inner)).await?;
        // 统一响应字段：accountDir 与 accountHome 同值（非 agy 平台语义）。
        if let Some(home) = val.get("accountHome").cloned() {
            val["accountDir"] = home;
        }
        return Ok((status, Json(val)));
    }

    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("账号名称不能为空"));
    }
    let is_host_default = match req.mode.trim() {
        "host_default" | "host-default" => true,
        "isolated" => false,
        other => {
            return Err(ApiError::bad_request(format!(
                "无效的 mode '{other}'：仅支持 host_default（宿主主号）或 isolated（独立副号）"
            )))
        }
    };

    let user_home = state.config.user_home.clone();
    let import_host = req.import_host_credentials == Some(true);
    let mut payload = SecretPayload::default();
    let account_dir = if is_host_default {
        payload.extra_env.insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            HOST_DEFAULT_DIR_SENTINEL.to_string(),
        );
        // 宿主默认目录（含 kimi 的 ~/.kimi 回退语义）。
        let manifest = load_manifest(&state.config.data_dir, agent)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        user_home.join(&manifest.host_dir_rel)
    } else {
        let dir_id = Uuid::new_v4().simple().to_string();
        let account_dir = state
            .config
            .agent_accounts_dir(agent)
            .join(format!("account-{}", &dir_id[..8]));
        payload.extra_env.insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        );
        let task_agent = agent;
        let task_dir = account_dir.clone();
        let task_home = user_home.clone();
        let task_data = state.config.data_dir.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            crate::account_dirs::ensure_account_dir_skeleton(
                task_agent, &task_dir, &task_home, &task_data,
            )?;
            // 可选一次性收编：仅 isolated 副号且显式勾选时导入宿主登录态。
            if import_host {
                crate::account_dirs::import_host_isolated_auth(
                    task_agent, &task_dir, &task_home, &task_data,
                )?;
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("account skeleton task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
        account_dir
    };

    let hint = if is_host_default {
        "宿主主号（零拷贝）".to_string()
    } else {
        "独立账号目录（零拷贝）".to_string()
    };

    // D-021：`host_default` 建号时只读检测宿主旧第三方 API 残留（可选先备份
    // 清理；真实官方 OAuth 凭据绝不删）；`isolated` 副号与宿主目录零关联，
    // 恒报空数组。备份记录由本 handler 入库。
    let host_api_remnants: Vec<String> = if is_host_default {
        let user_home_task = user_home.clone();
        let data_dir_task = state.config.data_dir.clone();
        let clean_requested = req.clean_host_api_remnants == Some(true);
        let task_agent = agent;
        let (remnants, record) = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(Vec<String>, Option<crate::models::BackupRecord>)> {
                let mut record = None;
                if clean_requested {
                    let cleanup = clean_host_api_remnants_with_backup(
                        task_agent,
                        &user_home_task,
                        &data_dir_task,
                    )?;
                    record = cleanup.backup_record;
                }
                let remnants = inspect_host_api_remnants(task_agent, &user_home_task);
                Ok((remnants, record))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("host api remnants task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if let Some(rec) = record {
            state.db.insert_backup(&rec)?;
        }
        remnants
    } else {
        Vec::new()
    };

    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    let summary = ProfileSummary {
        id: Uuid::new_v4().to_string(),
        agent,
        name,
        auth_kind: AuthKind::OAuth,
        base_url: None,
        model: None,
        credential_hint: Some(hint),
        tags: req.tags.unwrap_or_default(),
        notes: req
            .notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        is_active_default: false,
        created_at: now.clone(),
        updated_at: now,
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
    };
    state.db.insert_profile(&ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    })?;
    let login_command =
        build_account_login_command(agent, &account_dir, is_host_default, &state.config.data_dir);
    // 075 S1 (T260/I-106)：响应 JSON 中的 profile 补宿主默认元数据派生标注
    // （建号即回带 isHostDefault/hostApiRemnants，与 GET 读路径同口径）。
    let mut summary = summary;
    annotate_host_default_metadata_one(&state, &mut summary);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "profile": summary,
            "accountDir": account_dir.display().to_string(),
            "accountHome": Value::Null,
            "loginCommand": login_command,
            "isHostDefault": is_host_default,
            "hostApiRemnants": host_api_remnants,
        })),
    ))
}

/// D-021：POST /profiles/{id}/login-terminal 可选 JSON 请求体（camelCase）。
/// 无请求体或空体完全向后兼容：handler 以 `axum::body::Bytes` 手动解析
/// （空 body → `Default`），彻底防空 body 缺 `Content-Type:
/// application/json` 时被 `Json` 提取器拒绝（415/400）。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchLoginTerminalRequest {
    /// `host_default` 主号登录终端拉起前可选先备份并清理宿主默认目录内的
    /// 旧第三方 API 残留（真实官方 OAuth 凭据绝不删）。
    #[serde(default)]
    pub clean_host_api_remnants: Option<bool>,
}

/// D-017：按卡片固定目录拉起原版 CLI 交互登录终端（零 token 读写；五平台
/// 统一路由，既有 `/profiles/{id}/antigravity/login-terminal` 100% 保留）。
pub async fn launch_account_login_terminal(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    // D-021：空 body（无请求体兼容）→ 默认请求；非空则按 camelCase JSON 解析。
    let req: LaunchLoginTerminalRequest = if body.is_empty() {
        LaunchLoginTerminalRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("无效的登录终端请求体: {e}")))?
    };
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    if !ZERO_COPY_AGENTS.contains(&agent) {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是支持零拷贝账号目录的平台（{}）",
            agent
        )));
    }
    // I-041 同款门禁：cargo test 构建默认跳过本机安装探测（保持离线测试稳定），
    // 生产构建恒校验。
    if !cfg!(test) && !crate::config::is_agent_cli_installed(agent) {
        return Err(ApiError::bad_request(format!(
            "本机未安装 {} CLI（{}），无法打开登录终端；安装后即可使用",
            agent,
            agent.default_binary()
        )));
    }

    let payload = decrypt_row_payload(&state, &row)?;
    let user_home = state.config.user_home.clone();
    let (target_dir, is_host_default) = resolve_account_dir(agent, &payload, &user_home)
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "profile {id} 未绑定零拷贝账号目录（旧快照/API 卡请走对应既有流程）"
            ))
        })?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !is_host_default {
        let task_agent = agent;
        let task_dir = target_dir.clone();
        let task_home = user_home.clone();
        let task_data = state.config.data_dir.clone();
        tokio::task::spawn_blocking(move || {
            crate::account_dirs::ensure_account_dir_skeleton(
                task_agent, &task_dir, &task_home, &task_data,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("account skeleton task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    }

    // D-021：`host_default` + 显式请求时先备份并清理宿主旧第三方 API 残留，
    // 再以 `build_account_launch_env`（含 `<AGENT>_SHIM_BYPASS=1`）拉起原版
    // CLI 登录终端 —— 即使当前指针指着 account-api/ 也精准回到宿主原生目录。
    let mut cleaned_host_api_remnants: Option<Vec<String>> = None;
    let mut cleaned_backup_id: Option<String> = None;
    if is_host_default && req.clean_host_api_remnants == Some(true) {
        let user_home_task = user_home.clone();
        let data_dir_task = state.config.data_dir.clone();
        let task_agent = agent;
        let (cleaned, record) = tokio::task::spawn_blocking(
            move || -> anyhow::Result<(Vec<String>, Option<crate::models::BackupRecord>)> {
                let cleanup = clean_host_api_remnants_with_backup(
                    task_agent,
                    &user_home_task,
                    &data_dir_task,
                )?;
                Ok((cleanup.cleaned_files, cleanup.backup_record))
            },
        )
        .await
        .map_err(|e| ApiError::internal(format!("clean host api remnants task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
        if let Some(rec) = record {
            cleaned_backup_id = Some(rec.id.clone());
            state.db.insert_backup(&rec)?;
        }
        cleaned_host_api_remnants = Some(cleaned);
    }

    let login_command =
        build_account_login_command(agent, &target_dir, is_host_default, &state.config.data_dir)
            .unwrap_or_else(|| agent.default_binary().to_string());
    let env = build_account_launch_env(agent, &target_dir, is_host_default, &state.config.data_dir);

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert(
        "agent_panel.purpose".to_string(),
        format!("{}-login", agent.as_str()),
    );
    let terminal_name = format!(
        "{}-login-{}",
        agent.as_str(),
        row.summary.id.chars().take(8).collect::<String>()
    );
    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec![agent.default_binary().to_string()],
            cwd: user_home.display().to_string(),
            name: Some(terminal_name),
            env: env_to_btree(env.into_iter().collect()),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    Ok(Json(json!({
        "terminal": term.address.clone(),
        "address": term.address,
        "name": term.name,
        "accountDir": target_dir.display().to_string(),
        "isHostDefault": is_host_default,
        "loginCommand": login_command,
        "cleanedHostApiRemnants": cleaned_host_api_remnants,
        "backupId": cleaned_backup_id,
    })))
}

/// D-017：读取五家当前生效的账号目录清单及各自落盘文件路径
/// （落盘 JSON 实时生效，未落盘时回内置默认）。
pub async fn list_account_manifests(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let data_dir = state.config.data_dir.clone();
    let rows = tokio::task::spawn_blocking(
        move || -> anyhow::Result<Vec<(AgentKind, AccountManifest, std::path::PathBuf)>> {
            let mut rows = Vec::new();
            for agent in ZERO_COPY_AGENTS {
                let manifest = load_manifest(&data_dir, *agent)?;
                let path = data_dir
                    .join("account-manifests")
                    .join(format!("{}.json", agent.as_str()));
                rows.push((*agent, manifest, path));
            }
            Ok(rows)
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("manifest load task failed: {e}")))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut manifests = Vec::new();
    let mut files = serde_json::Map::new();
    for (agent, manifest, path) in rows {
        files.insert(
            agent.as_str().to_string(),
            Value::String(path.display().to_string()),
        );
        manifests.push(
            serde_json::to_value(&manifest)
                .map_err(|e| ApiError::internal(format!("manifest serialize failed: {e}")))?,
        );
    }
    Ok(Json(json!({ "manifests": manifests, "files": files })))
}

/// D-017：校验并原子热更新某家账号目录清单（落盘
/// `<data_dir>/account-manifests/<agent>.json` 即刻生效）。
pub async fn update_account_manifest(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    Json(manifest): Json<AccountManifest>,
) -> Result<Json<Value>, ApiError> {
    let agent = AgentKind::from_str(agent_raw.trim())
        .map_err(|e| ApiError::bad_request(format!("无效的 agent '{}': {e}", agent_raw.trim())))?;
    if !ZERO_COPY_AGENTS.contains(&agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 不支持零拷贝账号目录清单热更新",
            agent
        )));
    }
    let data_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || save_manifest(&data_dir, agent, &manifest))
        .await
        .map_err(|e| ApiError::internal(format!("manifest save task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(json!({ "ok": true, "agent": agent.as_str() })))
}

/// Three-state `extra_env` patch (B7-02): `Some(value)` upserts the key,
/// `None` deletes it, and keys absent from the patch keep their current
/// values untouched.
fn apply_extra_env_patch(
    extra_env: &mut HashMap<String, String>,
    patch: &std::collections::BTreeMap<String, Option<String>>,
) {
    for (key, value) in patch {
        match value {
            Some(v) => {
                extra_env.insert(key.clone(), v.clone());
            }
            None => {
                extra_env.remove(key);
            }
        }
    }
}

/// `clearApiKey: Some(true)` drops the stored secret and its credential hint.
fn apply_clear_api_key(
    payload: &mut SecretPayload,
    credential_hint: &mut Option<String>,
    clear: Option<bool>,
) {
    if clear == Some(true) {
        payload.api_key = None;
        *credential_hint = None;
    }
}

pub async fn update_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProfileRequest>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let mut row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 历史档案只读展示，更新入口在解密/加锁/写盘之前拒止。
    guard_omp_config_entry(row.summary.agent)?;

    // Y4: agent 切换锁提前到临界区入口，覆盖「再读行 → 合并 → 写库 → 活跃卡
    // 落盘」全程；下方活跃卡同步复用此锁，绝不在持锁期间重复获取同一把锁。
    let agent = row.summary.agent;
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    let mut payload = decrypt_row_payload(&state, &row)?;
    let old_api_key = payload.api_key.clone();
    let old_base_url = payload.base_url.clone();
    let old_model = payload.model.clone();
    let old_provider_options = payload.provider_options.clone();

    // Stage-049 换 Key 同步基准：更新前先对旧 summary 做 annotate，得到
    // was_live（旧 Key 是否是宿主 auth.json 当前生效密钥）。必须在任何
    // summary/payload 变更之前采样。
    let mut pre_update_summary = row.summary.clone();
    annotate_pi_live_status_one(&state, &mut pre_update_summary);
    let was_live = pre_update_summary.pi_live_enabled == Some(true);

    if let Some(name) = req.name {
        let trimmed = name.trim().to_string();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("Profile 名称不能为空"));
        }
        row.summary.name = trimmed;
    }

    if let Some(api_key) = req.api_key {
        let trimmed = api_key.trim().to_string();
        if !trimmed.is_empty() {
            row.summary.credential_hint = Some(mask_secret(&trimmed));
            payload.api_key = Some(trimmed);
        }
    }

    // B7-02: explicit key clearing wins over a simultaneously supplied key.
    apply_clear_api_key(&mut payload, &mut row.summary.credential_hint, req.clear_api_key);

    if let Some(base_url) = req.base_url {
        let trimmed = base_url.trim().to_string();
        let val = (!trimmed.is_empty()).then_some(trimmed);
        row.summary.base_url = val.clone();
        payload.base_url = val;
    }

    if let Some(model) = req.model {
        let trimmed = model.trim().to_string();
        let val = (!trimmed.is_empty()).then_some(trimmed);
        row.summary.model = val.clone();
        payload.model = val;
    }

    // B7-02: a three-state patch increments on the existing map; without a
    // patch the legacy whole-map replacement (`extraEnv`) still applies.
    if let Some(patch) = &req.extra_env_patch {
        apply_extra_env_patch(&mut payload.extra_env, patch);
    } else if let Some(extra_env) = req.extra_env {
        payload.extra_env = extra_env;
    }

    if let Some(provider_options) = req.provider_options {
        payload.provider_options = sanitize_provider_options(provider_options);
    }

    if let Some(tags) = req.tags {
        row.summary.tags = tags;
    }

    if let Some(notes) = req.notes {
        let trimmed = notes.trim().to_string();
        row.summary.notes = (!trimmed.is_empty()).then_some(trimmed);
    }

    // S2 单源双向同步：API 表单（model/providerOptions）→ runtime_settings 合并；
    // 仅覆盖表单管辖字段，其余（Compact/Thinking 等）完整保留。
    let merged_runtime =
        if row.summary.auth_kind == AuthKind::ApiKey && supports_runtime_settings_agent(agent) {
            // R2: 无条件 `Some(merged)`——清空的表单也落 `{}` 而非 NULL（与 R1
            // 同防「清空后被惰性回填复活」）；官方鉴权卡不参与该同步。
            let merged = merge_api_payload_into_runtime_settings(
                agent,
                &payload,
                row.summary.runtime_settings.clone(),
            );
            row.summary.runtime_settings = Some(merged.clone());
            Some(merged)
        } else {
            None
        };

    // R3: 清除标记已在上方 merge 中消费完毕，落盘前剔除临时键，
    // `claudeAutoCompactWindowClear` 永不进密文 payload。
    payload
        .provider_options
        .remove("claudeAutoCompactWindowClear");

    row.summary.updated_at = Utc::now().to_rfc3339();
    row.encrypted_payload = state.crypto.encrypt_json(&payload)?.into_bytes();

    state.db.update_profile(&row)?;
    // R2: 支持 ApiKey 卡无条件写 `Some(&merged)`（merged_runtime 为 Some
    // 当且仅当命中该分支），空配置存 `{}`。
    if let Some(settings) = merged_runtime.as_ref() {
        state.db.update_runtime_settings(
            &row.summary.id,
            Some(settings),
            &row.summary.updated_at,
        )?;
    }

    // If this profile is already the active host default, immediately sync the updated
    // config (model, baseUrl, extra models, slots, API key, etc.) to host disk so edits
    // take effect without requiring the user to re-activate it. The pure-config
    // runtime channel layers right on top, so Compact/Thinking tunables are not
    // lost to the payload rewrite.
    if row.summary.is_active_default {
        // Y4: 函数入口已持有该 agent 的切换锁，此处直接复用，不再重复获取。
        let user_home = state.config.user_home.clone();
        let sync_payload = payload.clone();
        let sync_settings = merged_runtime.filter(|s| !s.is_empty());
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            let provider = provider_for(agent);
            provider.apply_to_default(&user_home, &sync_payload)?;
            if let Some(settings) = sync_settings {
                let ctx = runtime_apply_context(agent, &sync_payload);
                provider.apply_runtime_settings_only(&user_home, &settings, &ctx)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply updated profile task failed: {e}")))??;
    }

    // Stage-049 已生效 Pi/OMP 卡换 Key 同步：更新前已生效（was_live）且本次
    // 请求提供了新 Key → 新 Key 经共存通道刷新 `<agent_dir>/auth.json`
    // [provider_id]（硬红线：settings.json 绝不动）；同步失败不阻塞卡体更新
    // 已提交的事实。注意：若 provider_id 随 base_url 变化，按契约只写新
    // provider（不删旧 provider 键，旧键残留由用户显式 detach 清理）。
    // I-237：已挂载生效（was_live）的 Pi/OMP 共存 API 卡只要 api_key /
    // base_url / model / provider_options 任一变化，即在已持有的
    // `agent_switch_lock` 下调用 `apply_pi_provider_coexist_in` 同步落盘
    // `auth.json` 与 `models.json`（硬红线：settings.json 绝不动），免去
    // 「改模型后必须移除重挂才生效」；仅改名/标签等非管辖字段不触发同步。
    let coexist_changed = payload.api_key != old_api_key
        || payload.base_url != old_base_url
        || payload.model != old_model
        || payload.provider_options != old_provider_options;
    if was_live
        && matches!(agent, AgentKind::Pi | AgentKind::Omp)
        && row.summary.auth_kind == AuthKind::ApiKey
        && coexist_changed
        && (cfg!(test) || crate::config::is_agent_cli_installed(agent))
    {
        let sync_payload = payload.clone();
        let user_home = state.config.user_home.clone();
        // Y4: 函数入口已持有该 agent 的切换锁，此处直接复用，不再重复获取。
        tokio::task::spawn_blocking(move || {
            crate::providers::pi::apply_pi_provider_coexist_in(
                &crate::providers::pi::pi_family_dir(&user_home, agent),
                &sync_payload,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("pi-family key sync task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("pi-family key sync failed: {e}")))?;
    }

    // I-029: profile write path succeeded -> refresh the rotate snapshot.
    refresh_rotate_snapshot_best_effort(&state);

    // I-064: Pi 多厂商共存态实时标注后再回卡。
    let mut response_summary = row.summary;
    annotate_pi_live_status_one(&state, &mut response_summary);
    // 075 S1 (T260/I-106)：宿主默认元数据运行态标注后再回卡（编辑卡片不丢
    // isHostDefault/hostApiRemnants 徽章）。
    annotate_host_default_metadata_one(&state, &mut response_summary);
    Ok(Json(response_summary))
}

pub async fn delete_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // 074 S1 (T256)：内置宿主坑位卡不可删守卫（400）：系统固定坑位，删除
    // 后会被 reconcile_builtin_host_default_accounts 幂等重建；用户旧手动
    // 创建的非 `builtin-host-` 前缀主号卡不受影响，API 可删，100% 兼容
    // 既有删除用例。
    if crate::api::system::is_builtin_host_profile_id(&row.summary.id) {
        return Err(ApiError::bad_request(
            "宿主默认目录账号为系统内置固定坑位，不可删除",
        ));
    }

    let mut removed_account_home = false;
    if row.summary.agent == AgentKind::Antigravity {
        // D-015 删除安全边界：仅删除严格位于 `antigravity_accounts_dir()` 下、
        // 非主号且未被活进程占用的独立副号目录；主号绝不删 `user_home`；旧版卡
        // （无 AGY_ACCOUNT_HOME）仅删数据库行，不动文件系统。指针若指向该目录
        // 则一并清除。
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        if let Ok((target_home, is_host_default)) = resolve_account_home(&payload, &user_home) {
            if !is_host_default {
                let accounts_root = state.config.antigravity_accounts_dir();
                if !path_is_strictly_within(&target_home, &accounts_root) {
                    return Err(ApiError::bad_request(format!(
                        "拒绝删除：账号目录 {} 不在面板账号目录 {} 内（仅面板创建的独立副号可删除）",
                        target_home.display(),
                        accounts_root.display()
                    )));
                }
                if target_home.exists() {
                    if crate::api::instances::is_dir_in_use_by_live_process(&target_home) {
                        return Err(ApiError::conflict(format!(
                            "账号目录 {} 仍被活进程占用，请先终止对应的 agy 会话再删除",
                            target_home.display()
                        )));
                    }
                    let task_dir = target_home.clone();
                    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&task_dir))
                        .await
                        .map_err(|e| ApiError::internal(format!("delete task failed: {e}")))?
                        .map_err(|e| {
                            ApiError::internal(format!("failed to remove account home: {e}"))
                        })?;
                    removed_account_home = true;
                }
                let pointer = state.config.antigravity_default_home_file();
                if let Ok(content) = std::fs::read_to_string(&pointer) {
                    if content.trim() == target_home.display().to_string() {
                        let _ = std::fs::remove_file(&pointer);
                    }
                }
            }
        }
    } else if matches!(
        row.summary.agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) {
        // D-017 删除安全边界（同 D-015 范式）：仅删除严格位于
        // `agent_accounts_dir(agent)` 下、非宿主主号且未被活进程占用的独立副号
        // 目录；宿主主号（__HOST_DEFAULT__）绝不删宿主目录；旧快照/API 卡仅删
        // 数据库行。指向该目录的默认指针一并清除。
        let agent = row.summary.agent;
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        if let Some(Ok((target_dir, is_host_default))) =
            resolve_account_dir(agent, &payload, &user_home)
        {
            if !is_host_default {
                let accounts_root = state.config.agent_accounts_dir(agent);
                if !path_is_strictly_within(&target_dir, &accounts_root) {
                    return Err(ApiError::bad_request(format!(
                        "拒绝删除：账号目录 {} 不在面板账号目录 {} 内（仅面板创建的独立副号可删除）",
                        target_dir.display(),
                        accounts_root.display()
                    )));
                }
                if target_dir.exists() {
                    if crate::api::instances::is_dir_in_use_by_live_process(&target_dir) {
                        return Err(ApiError::conflict(format!(
                            "账号目录 {} 仍被活进程占用，请先终止对应的 {} 会话再删除",
                            target_dir.display(),
                            agent
                        )));
                    }
                    let task_dir = target_dir.clone();
                    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&task_dir))
                        .await
                        .map_err(|e| ApiError::internal(format!("delete task failed: {e}")))?
                        .map_err(|e| {
                            ApiError::internal(format!("failed to remove account dir: {e}"))
                        })?;
                    removed_account_home = true;
                }
                let pointer = state.config.account_default_pointer_file(agent);
                if let Ok(content) = std::fs::read_to_string(&pointer) {
                    if content.trim() == target_dir.display().to_string() {
                        let _ = std::fs::remove_file(&pointer);
                    }
                }
            }
        }
    }

    // I-081: Pi API Key 卡删除级联 —— 判定与 `annotate_pi_live_status_with`
    // 同源（is_live == true 才动磁盘）；必须在删除行之前判（annotate 需读该卡
    // 行解密比对磁盘密钥）。D4（088 S2）：omp 已退出配置体系，删除仅删 DB
    // 记录，跳过对 `~/.omp/agent/` 的级联删键改写。
    let mut pi_family_cleanup: Option<(AgentKind, String)> = None;
    if row.summary.agent == AgentKind::Pi && row.summary.auth_kind == AuthKind::ApiKey {
        let mut summaries = state.db.list_profiles(Some(row.summary.agent))?;
        annotate_pi_live_status_with(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &mut summaries,
        );
        pi_family_cleanup = summaries
            .iter()
            .find(|p| p.id == row.summary.id)
            .filter(|p| p.pi_live_enabled == Some(true))
            .and_then(|p| p.pi_provider_id.clone())
            .map(|provider_id| (row.summary.agent, provider_id));
    }

    let deleted = state.db.delete_profile(&id)?;
    if !deleted {
        return Err(ApiError::not_found(format!("profile {id} not found")));
    }
    // I-081: 已生效卡删除 → 在 agent 切换锁下级联清理磁盘（auth.json[pid] /
    // models.json.providers[pid] + 全局运行配置 + <agent_dir>/settings.json），
    // 失败不回滚删除本身（与 detach 同样遵循“数据库行已终结、磁盘尽力清”的
    // 语义）但报错提示。
    if let Some((agent, provider_id)) = pi_family_cleanup {
        let switch_lock = crate::quota::agent_switch_lock(agent);
        let _switch_guard = switch_lock.lock().await;
        let user_home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();
        tokio::task::spawn_blocking(move || {
            prune_pi_family_provider_cascade(&user_home, &data_dir, agent, &provider_id)
        })
        .await
        .map_err(|e| ApiError::internal(format!("pi-family delete cascade task failed: {e}")))?
        .map_err(|e| ApiError::internal(format!("pi-family delete cascade failed: {e}")))?;
    }
    // I-029: default-profile set changed -> refresh the rotate snapshot.
    // I-081: 级联清理完成后统一刷新（同一次响应内）。
    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(json!({
        "deleted": true,
        "id": id,
        "removedAccountHome": removed_account_home,
    })))
}

/// Deletion safety: `path` must canonicalize strictly inside `root` (and never
/// equal it), so a stray/symlinked pointer can never escape the accounts root.
fn path_is_strictly_within(path: &FsPath, root: &FsPath) -> bool {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon != canon_root && canon.starts_with(&canon_root)
}

/// I-041 激活前安装校验：未安装 CLI 的 agent 禁止设为默认生效（仅可保存预设），
/// 在创建备份/写盘之前直接拒绝，绝不在 `user_home` 下创建任何目录或文件。
/// `installed` 为探测结果（生产传 `config::is_agent_cli_installed(agent)`，单测可注入 false）；
/// `enforce` 为生产开关：运行构建恒 `true`，`cargo test` 构建经 `cfg!(test)` 默认跳过，
/// 保证既有离线测试不因宿主机未装某个 CLI 而误挂。
fn ensure_agent_installed_for_activate(
    agent: AgentKind,
    installed: bool,
    enforce: bool,
) -> Result<(), ApiError> {
    if enforce && !installed {
        return Err(ApiError::bad_request(format!(
            "本机未安装 {}（{}），仅支持保存预设，安装后即可设为默认生效",
            agent,
            agent.default_binary()
        )));
    }
    Ok(())
}

/// D-021：共享 API 副本目录激活前的备份目标清单 —— 与各 provider
/// `backup_targets(&user_home)` 相对布局逐项镜像，但根切换为 `api_dir`
/// （`apply_to_dir` 实际可能覆写的文件）。仅用于 `create_backup` 择盘，
/// 不存在的文件被自动跳过（全新副本得到零文件占位记录）。
fn shared_api_replica_backup_targets(
    agent: &AgentKind,
    api_dir: &FsPath,
) -> Vec<std::path::PathBuf> {
    use crate::providers::kimi;
    match agent {
        AgentKind::Claude => vec![
            api_dir.join(".credentials.json"),
            api_dir.join("settings.json"),
        ],
        AgentKind::Codex => vec![
            api_dir.join("auth.json"),
            api_dir.join("config.toml"),
            api_dir.join(crate::providers::codex::MODEL_CATALOG_FILE_NAME),
        ],
        AgentKind::Kimi => vec![
            api_dir.join(kimi::CONFIG_FILE_KEY),
            api_dir.join(kimi::KIMI_CODE_CREDENTIALS_KEY),
            api_dir.join(kimi::CREDENTIALS_FILE_KEY),
            api_dir.join(kimi::KIMI_DEVICE_ID_KEY),
            api_dir.join(kimi::KIMI_REGION_KEY),
        ],
        AgentKind::Grok => vec![api_dir.join("auth.json"), api_dir.join("config.toml")],
        _ => Vec::new(),
    }
}

pub async fn activate_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let initial_row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = initial_row.summary.agent;

    // I-041: 未安装 CLI 的 agent 禁止激活。纯 `which` 探测、无共享状态，
    // 必须先于备份/写盘，也先于 `agent_switch_lock`（Y4：TokioMutex 不可重入，
    // 取锁前完成校验即无需在临界区内二次探测）。
    ensure_agent_installed_for_activate(
        agent,
        crate::config::is_agent_cli_installed(agent),
        !cfg!(test),
    )?;

    // D4（088 S2）/ C158：omp 已退出配置体系 —— 激活只切换 DB 默认标记，
    // 跳过 backup_targets / apply_to_default / apply_runtime_settings_only，
    // 绝不写入或修改宿主 `~/.omp/`；已有实例仍可照常启动。
    if agent == AgentKind::Omp {
        let now = Utc::now().to_rfc3339();
        state
            .db
            .set_active_default(agent, &initial_row.summary.id, &now)?;
        let mut updated = state
            .db
            .get_profile(&id)?
            .map(|r| r.summary)
            .unwrap_or(initial_row.summary);
        // 074 S1：宿主默认目录元数据运行态标注后回卡（纯读）。
        annotate_host_default_metadata_one(&state, &mut updated);
        // I-029: default-profile set changed -> refresh the rotate snapshot.
        refresh_rotate_snapshot_best_effort(&state);
        return Ok(Json(json!({
            "activated": true,
            "backupId": Value::Null,
            "profile": updated,
        })));
    }

    // D-015 方案 A1：Antigravity 无拷贝分支 —— 零备份、零写宿主 .gemini /
    // Keyring，仅确保副号账号目录骨架并原子写 <data_dir>/antigravity-default-home
    // 指针。必须先于 `agent_switch_lock`（TokioMutex 不可重入）完成并提前 return。
    if agent == AgentKind::Antigravity {
        let payload = decrypt_row_payload(&state, &initial_row)?;
        let user_home = state.config.user_home.clone();
        let (target_home, is_host_default) = resolve_account_home(&payload, &user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let pointer = state.config.antigravity_default_home_file();
        let pointer_task = pointer;
        let target_task = target_home.clone();
        let user_home_task = user_home;
        let is_host_task = is_host_default;
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            if !is_host_task {
                ensure_account_home_skeleton(&target_task, &user_home_task)?;
            }
            backup::atomic_write_file(
                &pointer_task,
                format!("{}\n", target_task.display()).as_bytes(),
                false,
            )?;
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("activate task failed: {e}")))??;

        let now = Utc::now().to_rfc3339();
        state
            .db
            .set_active_default(agent, &initial_row.summary.id, &now)?;
        let mut updated = state
            .db
            .get_profile(&id)?
            .map(|r| r.summary)
            .unwrap_or(initial_row.summary);
        // 074 S1：宿主默认目录元数据运行态标注后回卡。
        annotate_host_default_metadata_one(&state, &mut updated);
        // I-029: default-profile set changed -> refresh the rotate snapshot.
        refresh_rotate_snapshot_best_effort(&state);
        return Ok(Json(json!({
            "activated": true,
            "backupId": Value::Null,
            "profile": updated,
            "defaultHome": target_home.display().to_string(),
        })));
    }

    // D-017：claude/codex/kimi/grok 零拷贝卡激活 = 确保骨架 + 原子写
    // `<data_dir>/accounts/<agent>-default-dir` 指针（宿主默认则删指针，交还
    // 薄 shim 透明回退宿主默认目录）；codex 同步清理同目录残留 managed-daemon。
    // 非零拷贝卡（api_key / 旧快照）先删除残留指针，绝不允许旧 OAuth 指针劫持
    // 第三方 API 默认卡。必须先于 `agent_switch_lock`（TokioMutex 不可重入）。
    // D-021：四平台 ApiKey 卡（uses_shared_api_replica）不在此处交还宿主 ——
    // 它们改道下方串行锁内的单一共享 API 副本目录分支（指针写向
    // `<data_dir>/accounts/<agent>/account-api/`，宿主默认目录零触碰）。
    if matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) && !uses_shared_api_replica(agent, initial_row.summary.auth_kind)
    {
        let payload = decrypt_row_payload(&state, &initial_row)?;
        let user_home = state.config.user_home.clone();
        let pointer = state.config.account_default_pointer_file(agent);
        match resolve_account_dir(agent, &payload, &user_home) {
            Some(Ok((target_dir, is_host_default))) => {
                let task_agent = agent;
                let task_dir = target_dir.clone();
                let task_home = user_home.clone();
                let task_data = state.config.data_dir.clone();
                let task_pointer = pointer.clone();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    if !is_host_default {
                        crate::account_dirs::ensure_account_dir_skeleton(
                            task_agent, &task_dir, &task_home, &task_data,
                        )?;
                        backup::atomic_write_file(
                            &task_pointer,
                            format!("{}\n", task_dir.display()).as_bytes(),
                            false,
                        )?;
                    } else {
                        // 宿主默认：删除指针文件使 shim 透明回退宿主默认目录。
                        let _ = std::fs::remove_file(&task_pointer);
                    }
                    Ok(())
                })
                .await
                .map_err(|e| ApiError::internal(format!("activate task failed: {e}")))??;
                // I-087：切换 Codex 默认目录后，精准清理绑同目录的残留 daemon。
                if agent == AgentKind::Codex {
                    crate::providers::codex::cleanup_stale_codex_managed_daemons(
                        &target_dir,
                        &user_home.join(".codex"),
                    );
                }
                let now = Utc::now().to_rfc3339();
                state
                    .db
                    .set_active_default(agent, &initial_row.summary.id, &now)?;
                let mut updated = state
                    .db
                    .get_profile(&id)?
                    .map(|r| r.summary)
                    .unwrap_or(initial_row.summary);
                // 074 S1：宿主默认目录元数据运行态标注后回卡。
                annotate_host_default_metadata_one(&state, &mut updated);
                // I-029: default-profile set changed -> refresh the rotate snapshot.
                refresh_rotate_snapshot_best_effort(&state);
                return Ok(Json(json!({
                    "activated": true,
                    "backupId": Value::Null,
                    "profile": updated,
                    "defaultDir": target_dir.display().to_string(),
                })));
            }
            Some(Err(e)) => return Err(ApiError::bad_request(e.to_string())),
            None => {
                // 防串卡红线：激活非零拷贝卡（api_key / 旧快照）先删残留指针，
                // 确保薄 shim 立即交还宿主默认目录。
                let _ = std::fs::remove_file(&pointer);
            }
        }
    }

    // Serialize account switches & OAuth token refreshes per agent to prevent single-use
    // refresh token rotation races, and sync back any newer rotated tokens from the host
    // into the outgoing active default profile before replacing them.
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    if let Ok(Some(prev_active)) = state.db.get_active_default(agent) {
        if prev_active.id != row.summary.id {
            if let Err(err) = crate::quota::sync_live_oauth_back_to_profile(
                &state,
                &prev_active.id,
                agent,
                &state.config.user_home,
                false,
            ) {
                tracing::warn!(
                    "failed to sync outgoing live OAuth back to profile '{}': {err}",
                    prev_active.name
                );
            }
        }
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload_unlocked(&state, &row, &mut payload, false).await
    {
        let check =
            check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }
    let profile_name = row.summary.name.clone();
    let data_dir = state.config.data_dir.clone();
    let user_home = state.config.user_home.clone();
    // Non-secret runtime settings ride along with the activation: after the
    // auth channel applies its payload, the pure-config channel layers this
    // profile's own tunables on top (never touching credential files).
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影——运行配置里
    // 清掉的参数（主模型 / 子代理槽位 / Codex 思考档位 / Compact 窗口）不会从
    // 旧 encrypted_payload 复活进宿主默认配置。
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey
            && supports_runtime_settings_agent(row.summary.agent)
        {
            apply_runtime_settings_overlay_to_api_view(
                row.summary.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }

    // D-021：四平台 ApiKey 卡（uses_shared_api_replica）激活统一落盘单一
    // 共享 API 副本目录 `<data_dir>/accounts/<agent>/account-api/`（全部第三方
    // API 卡共用这 1 个副本、随切随覆写、绝不产生 N 个目录），原子写平台默认
    // 指针指向该目录（薄 shim 透明注入 CLAUDE_CONFIG_DIR / CODEX_HOME /
    // KIMI_CODE_HOME / GROK_HOME）；宿主默认目录（`~/.codex/`、`~/.claude/`、
    // `~/.kimi-code/`、`~/.grok/`、`~/.claude.json`）字节与 mtime 零触碰。
    // Codex 的 `default_codex_home` 传空路径，绝不误杀宿主默认 managed-daemon。
    if uses_shared_api_replica(agent, row.summary.auth_kind) {
        let api_dir = state.config.agent_api_shared_dir(agent);
        let pointer = state.config.account_default_pointer_file(agent);
        let task_agent = agent;
        let task_api_dir = api_dir.clone();
        let task_pointer = pointer;
        let task_user_home = user_home.clone();
        let task_data_dir = data_dir.clone();
        let task_payload = payload.clone();
        let task_settings = runtime_settings.clone();
        let task_profile_name = profile_name.clone();
        let backup_record =
            tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
                // 先确保 D-017 非密共享软链骨架（sessions/history/sqlite 共享自
                // 宿主目录，核心凭据与配置严格隔离不软链）。
                crate::account_dirs::ensure_account_dir_skeleton(
                    task_agent,
                    &task_api_dir,
                    &task_user_home,
                    &task_data_dir,
                )?;
                // 覆写前备份 api_dir 内既有文件（镜像各 provider
                // `backup_targets` 相对布局；全新副本得到零文件占位记录）。
                let targets = shared_api_replica_backup_targets(&task_agent, &task_api_dir);
                let record = backup::create_backup(
                    &task_data_dir,
                    task_agent,
                    &format!("activate:{task_profile_name}"),
                    &targets,
                    &task_api_dir,
                )?;
                // 第三方 API 覆盖统一落盘到共享副本目录（原样复用各 provider
                // 既有 apply_to_dir 核心；宿主目录零触碰）。
                match task_agent {
                    AgentKind::Claude => {
                        crate::providers::claude::ClaudeProvider
                            .apply_to_dir(&task_api_dir, &task_payload)?;
                    }
                    AgentKind::Codex => {
                        crate::providers::codex::CodexProvider.apply_to_dir(
                            &task_api_dir,
                            &task_payload,
                            FsPath::new(""),
                        )?;
                    }
                    AgentKind::Kimi => {
                        crate::providers::kimi::KimiProvider
                            .apply_to_dir(&task_api_dir, &task_payload)?;
                    }
                    AgentKind::Grok => {
                        crate::providers::grok::GrokProvider
                            .apply_to_dir(&task_api_dir, &task_payload)?;
                    }
                    _ => {}
                }
                // 非空运行配置在 api_dir 上叠加纯配置通道（凭据零触碰）。
                if let Some(settings) = task_settings.as_ref() {
                    let ctx = runtime_apply_context(task_agent, &task_payload);
                    match task_agent {
                        AgentKind::Claude => {
                            crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                                &task_api_dir.join("settings.json"),
                                settings,
                                &ctx,
                            )?;
                        }
                        AgentKind::Codex => {
                            crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                                &task_api_dir,
                                settings,
                                &ctx,
                                FsPath::new(""),
                            )?;
                        }
                        AgentKind::Kimi => {
                            crate::providers::kimi::apply_kimi_runtime_settings(
                                &task_api_dir,
                                settings,
                            )?;
                        }
                        AgentKind::Grok => {
                            crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir(
                                &task_api_dir,
                                settings,
                            )?;
                        }
                        _ => {}
                    }
                }
                // 原子写平台默认指针指向共享副本目录。
                backup::atomic_write_file(
                    &task_pointer,
                    format!("{}\n", task_api_dir.display()).as_bytes(),
                    false,
                )?;
                Ok(record)
            })
            .await
            .map_err(|e| ApiError::internal(format!("activate task failed: {e}")))??;

        state.db.insert_backup(&backup_record)?;

        let now = Utc::now().to_rfc3339();
        state.db.set_active_default(agent, &row.summary.id, &now)?;

        let mut updated = state
            .db
            .get_profile(&id)?
            .map(|r| r.summary)
            .unwrap_or(row.summary);

        // 074 S1：宿主默认目录元数据运行态标注后回卡。
        annotate_host_default_metadata_one(&state, &mut updated);

        // I-029: default-profile set changed -> refresh the rotate snapshot.
        refresh_rotate_snapshot_best_effort(&state);

        return Ok(Json(json!({
            "activated": true,
            "backupId": backup_record.id,
            "profile": updated,
            "defaultDir": api_dir.display().to_string(),
        })));
    }

    // D3 (C158): non-secret apply context rides along with activation so the
    // agy write path can compose live display labels and Pi can gate subagent
    // settings on the detected extension.
    let mut runtime_ctx = runtime_apply_context(agent, &payload);
    if agent == AgentKind::Antigravity {
        runtime_ctx.agy_model_labels = build_agy_model_labels(
            &data_dir,
            &user_home,
            Some(&row.summary.id),
            row.summary.cached_models.as_deref(),
        );
    } else if agent == AgentKind::Pi {
        runtime_ctx.pi_subagents_installed = Some(
            crate::providers::pi::detect_pi_subagents_extension(&user_home),
        );
    }
    let backup_record =
        tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
            let provider = provider_for(agent);
            let targets = provider.backup_targets(&user_home);
            let record = backup::create_backup(
                &data_dir,
                agent,
                &format!("activate:{profile_name}"),
                &targets,
                &user_home,
            )?;
            provider.apply_to_default(&user_home, &payload)?;
            if let Some(settings) = runtime_settings {
                provider.apply_runtime_settings_only(&user_home, &settings, &runtime_ctx)?;
            }
            Ok(record)
        })
        .await
        .map_err(|e| ApiError::internal(format!("activate task failed: {e}")))??;

    state.db.insert_backup(&backup_record)?;

    let now = Utc::now().to_rfc3339();
    state
        .db
        .set_active_default(row.summary.agent, &row.summary.id, &now)?;

    let updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .unwrap_or(row.summary);

    // I-029: default-profile set changed -> refresh the rotate snapshot.
    refresh_rotate_snapshot_best_effort(&state);

    // I-064: Pi 多厂商共存态实时标注后再回卡。
    let mut updated = updated;
    annotate_pi_live_status_one(&state, &mut updated);
    // 074 S1：宿主默认目录元数据运行态标注后回卡。
    annotate_host_default_metadata_one(&state, &mut updated);

    Ok(Json(json!({
        "activated": true,
        "backupId": backup_record.id,
        "profile": updated,
    })))
}

/// Stage-049 Pi-family display name for guard/validation messages: Pi stays
/// "Pi"; Omp renders as "OMP". Any non-family agent falls back to its
/// `Display` spelling (never used by family-gated handlers).
fn family_display_name(agent: AgentKind) -> String {
    match agent {
        AgentKind::Pi => "Pi".to_string(),
        AgentKind::Omp => "OMP".to_string(),
        other => other.to_string(),
    }
}

/// C026 same-provider mutex helper (stage-049, shared by `pi_attach_profile`
/// and `create_profile` auto-attach): if a different card of the SAME agent
/// and provider was the active default, its flag is cleared so the stale card
/// never shows "使用中" alongside this card's live key. At most one active
/// default per agent exists, so the flag-only agent-wide clear hits exactly
/// that card.
fn clear_same_provider_active_default(
    state: &AppState,
    agent: AgentKind,
    provider_id: &str,
    keep_id: &str,
) {
    if let Ok(Some(active)) = state.db.get_active_default(agent) {
        if active.id != keep_id {
            let active_pid = state
                .db
                .get_profile(&active.id)
                .ok()
                .flatten()
                .and_then(|r| decrypt_row_payload_with(&state.crypto, &r).ok())
                .map(|p| crate::providers::pi::resolve_provider_and_api(&p).0);
            if active_pid.as_deref() == Some(provider_id) {
                let _ = state.db.clear_active_default_for_agent(agent);
            }
        }
    }
}

/// `POST /profiles/{id}/pi-attach` — I-064 multi-vendor coexist attach
/// (stage-049 Pi family: Pi and Omp cards share the route; each card operates
/// strictly on its own `pi_family_dir` — `~/.pi/agent` vs `~/.omp/agent`,
/// physically isolated): add this API-key card's provider key to the host
/// agent directory via the coexist channel (never exclusive) without
/// disturbing other providers or the existing default model (`settings.json`
/// is never touched by the coexist channel). Guards: Pi/Omp API-key card only
/// → CLI install gate (skipped under test) → `agent_switch_lock(agent)` →
/// backup → coexist write → same-provider active takeover (a previous active
/// card of the SAME provider loses its `is_active_default`, C026 mutex) →
/// rotate snapshot refresh.
pub async fn pi_attach_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，pi-attach 仅保留 Pi 卡。
    guard_omp_config_entry(agent)?;
    if agent != AgentKind::Pi || row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 {} API Key 卡，无法接入",
            family_display_name(agent)
        )));
    }
    // I-041-style install gate before backup/write; `cargo test` skips so
    // offline integration tests never depend on the host's pi installation.
    ensure_agent_installed_for_activate(
        agent,
        crate::config::is_agent_cli_installed(agent),
        !cfg!(test),
    )?;

    let payload = decrypt_row_payload(&state, &row)?;
    let has_key = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_key {
        return Err(ApiError::bad_request("该卡没有可接入的 API Key"));
    }
    let provider_id = crate::providers::pi::resolve_provider_and_api(&payload).0;

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    let profile_name = row.summary.name.clone();
    let data_dir = state.config.data_dir.clone();
    let user_home = state.config.user_home.clone();
    let attach_payload = payload.clone();
    let backup_record =
        tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
            let provider = provider_for(agent);
            let targets = provider.backup_targets(&user_home);
            let record = backup::create_backup(
                &data_dir,
                agent,
                &format!("pi-attach:{profile_name}"),
                &targets,
                &user_home,
            )?;
            crate::providers::pi::apply_pi_provider_coexist_in(
                &crate::providers::pi::pi_family_dir(&user_home, agent),
                &attach_payload,
            )?;
            Ok(record)
        })
        .await
        .map_err(|e| ApiError::internal(format!("pi-attach task failed: {e}")))??;
    state.db.insert_backup(&backup_record)?;

    clear_same_provider_active_default(&state, agent, &provider_id, &row.summary.id);

    refresh_rotate_snapshot_best_effort(&state);

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    annotate_pi_live_status_one(&state, &mut updated);
    Ok(Json(json!({
        "attached": true,
        "backupId": backup_record.id,
        "profile": updated,
    })))
}

/// `POST /profiles/{id}/pi-detach` — I-064 detach (stage-049 Pi family: the
/// route serves Pi and Omp cards; each card operates strictly on its own
/// `pi_family_dir`): only when this card is currently THE live key of its
/// provider (single shared annotate judgment, so a same-provider sibling
/// card's key is never removed from disk) is the `remove_pi_provider_in`
/// deletion performed. When the card is the active default its flag is
/// cleared. Rotate snapshot refreshed either way.
pub async fn pi_detach_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，pi-detach 仅保留 Pi 卡。
    guard_omp_config_entry(agent)?;
    if agent != AgentKind::Pi || row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 {} API Key 卡，无法移出",
            family_display_name(agent)
        )));
    }
    ensure_agent_installed_for_activate(
        agent,
        crate::config::is_agent_cli_installed(agent),
        !cfg!(test),
    )?;

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // Single shared judgment (C026): the card may delete its provider key
    // from disk only when annotate marks it as the live winner for its
    // provider id — otherwise another same-provider card owns the disk key.
    let mut summaries = state.db.list_profiles(Some(agent))?;
    annotate_pi_live_status_with(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        &mut summaries,
    );
    let is_live = summaries
        .iter()
        .find(|p| p.id == row.summary.id)
        .and_then(|p| p.pi_live_enabled)
        == Some(true);

    let mut backup_id: Option<String> = None;
    if is_live {
        let profile_name = row.summary.name.clone();
        let provider_id = summaries
            .iter()
            .find(|p| p.id == row.summary.id)
            .and_then(|p| p.pi_provider_id.clone());
        let Some(provider_id) = provider_id else {
            return Err(ApiError::internal("无法解析该卡的 provider_id"));
        };
        let data_dir = state.config.data_dir.clone();
        let user_home = state.config.user_home.clone();
        let record =
            tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
                let provider = provider_for(agent);
                let targets = provider.backup_targets(&user_home);
                let record = backup::create_backup(
                    &data_dir,
                    agent,
                    &format!("pi-detach:{profile_name}"),
                    &targets,
                    &user_home,
                )?;
                // I-081: 撤卡级联 —— 除 auth.json[pid] / models.json.providers[pid]
                // 外，同步 prune 全局运行配置与 <agent_dir>/settings.json 中的
                // <pid>/* 条目（归属的默认/子代理模型留空交 CLI 自选）。
                prune_pi_family_provider_cascade(&user_home, &data_dir, agent, &provider_id)?;
                Ok(record)
            })
            .await
            .map_err(|e| ApiError::internal(format!("pi-detach task failed: {e}")))??;
        state.db.insert_backup(&record)?;
        backup_id = Some(record.id);
    }

    // Detaching the active default clears its flag (rows are never deleted).
    if row.summary.is_active_default {
        let _ = state.db.clear_active_default_for_agent(agent);
    }

    refresh_rotate_snapshot_best_effort(&state);

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    annotate_pi_live_status_one(&state, &mut updated);
    Ok(Json(json!({
        "detached": true,
        "backupId": backup_id,
        "profile": updated,
    })))
}

/// D-017 S3 返工：四平台零拷贝卡的宿主默认哨兵需要面板 user_home 才能可靠
/// 解析（绝不猜进程真实 HOME）；持有 AppState 的调用层统一经此接线，让
/// host_default 与 isolated 都能只读检查绑定 account_dir 活凭据（零网络）。
pub(crate) fn check_payload_with_panel_home(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &FsPath,
) -> ProfileCheckResult {
    match agent {
        AgentKind::Claude => {
            crate::providers::claude::ClaudeProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Codex => {
            crate::providers::codex::CodexProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Kimi => {
            crate::providers::kimi::KimiProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Grok => {
            crate::providers::grok::GrokProvider.check_payload_with_home(payload, user_home)
        }
        _ => provider_for(agent).check_payload(payload),
    }
}

// ========== 076 S1 (T262/T263/I-107)：五平台零拷贝检测/刷新重缓存与登出清残留 ==========

/// 五家零拷贝 OAuth 平台统一「检测/刷新重检」纯本地零网络辅助（076 S1）。
/// 仅对 `auth_kind == OAuth && ZERO_COPY_AGENTS` 的真零拷贝指针卡生效：
/// `Antigravity` 经 `resolve_account_home` 为 `Ok` 时走 `inspect_account_home`；
/// 其余四家经 `resolve_account_dir` 为 `Some(Ok)` 时走
/// `check_payload_with_panel_home`；旧快照卡（agy 无 `AGY_ACCOUNT_HOME` /
/// 四家无 `PANEL_ACCOUNT_DIR`）一律返回 `Ok(None)`，调用层落回既有流程，
/// 行为 100% 不变。返回 `(检查结果, 新识别邮箱 hint, 是否宿主默认目录)`；
/// 邮箱 hint 统一从检查 details 的 `account` 字段提取（纯邮箱、无展示后缀；
/// 与 074 内置坑位初始回填同口径），绝不改写 `encrypted_payload`。
pub(crate) async fn run_zero_copy_oauth_check(
    state: &AppState,
    row: &ProfileRow,
) -> Result<Option<(ProfileCheckResult, Option<String>, bool)>, ApiError> {
    if row.summary.auth_kind != AuthKind::OAuth || !ZERO_COPY_AGENTS.contains(&row.summary.agent) {
        return Ok(None);
    }
    let payload = decrypt_row_payload(state, row)?;
    let user_home = state.config.user_home.clone();
    if row.summary.agent == AgentKind::Antigravity {
        let Ok((target_home, is_host_default)) = resolve_account_home(&payload, &user_home) else {
            // 旧版拷贝式卡（无 AGY_ACCOUNT_HOME 指针）：既有行为保持。
            return Ok(None);
        };
        let (result, _raw_hint) = tokio::task::spawn_blocking(move || {
            inspect_account_home(&target_home, is_host_default)
        })
        .await
        .map_err(|e| ApiError::internal(format!("check task failed: {e}")))?;
        let fresh_hint = zero_copy_check_email_hint(&result);
        return Ok(Some((result, fresh_hint, is_host_default)));
    }
    let Some(Ok((_, is_host_default))) =
        resolve_account_dir(row.summary.agent, &payload, &user_home)
    else {
        // 旧快照 / API 卡（无 PANEL_ACCOUNT_DIR 指针）：既有行为保持。
        return Ok(None);
    };
    let agent = row.summary.agent;
    let result = check_payload_with_panel_home(agent, &payload, &user_home);
    let fresh_hint = zero_copy_check_email_hint(&result);
    Ok(Some((result, fresh_hint, is_host_default)))
}

/// 从检查结果 details 提取新识别账号邮箱（`account` 字段；纯本地、零网络）。
fn zero_copy_check_email_hint(result: &ProfileCheckResult) -> Option<String> {
    result
        .details
        .get("account")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 五家零拷贝 OAuth 平台统一缓存同步辅助（076 S1）：恒回写检查结果。
/// 分支 A · 检测到已登出/无有效凭证（`!result.ok`）：`Db::clear_quota` 清空
/// 旧额度缓存（旧邮箱/旧套餐名/旧 100% 额度条），`credential_hint` 重置为
/// 干净占位（宿主默认 ⇒ 「宿主主号（默认目录）」，独立副号 ⇒
/// 「独立账号目录（待登录）」；仅与现值不同时写库）。分支 B · 检测到已
/// 登录（`result.ok`）：同目录换登另一账号（库内既有 `quota.account_email`
/// 或含 `@` 的 `credential_hint` 与新邮箱不匹配）时清空上一账号旧额度缓存，
/// 并按需更新 `credential_hint`。全程只触碰非密文列，`encrypted_payload`
/// 绝不改写。
pub(crate) async fn sync_zero_copy_oauth_check_cache(
    state: &AppState,
    row: &ProfileRow,
    result: &ProfileCheckResult,
    fresh_hint: Option<String>,
    is_host_default: bool,
) -> Result<(), ApiError> {
    let id = &row.summary.id;
    state
        .db
        .update_check_result(id, &result.checked_at, &result.status, &result.message)?;

    if !result.ok {
        // 分支 A · 已登出/无有效凭证：彻底抹掉旧额度缓存与旧邮箱痕迹。
        state.db.clear_quota(id)?;
        let placeholder = if is_host_default {
            "宿主主号（默认目录）"
        } else {
            "独立账号目录（待登录）"
        };
        if row.summary.credential_hint.as_deref() != Some(placeholder) {
            if let Some(mut fresh) = state.db.get_profile(id)? {
                fresh.summary.credential_hint = Some(placeholder.to_string());
                fresh.summary.updated_at = Utc::now().to_rfc3339();
                state.db.update_profile(&fresh)?;
            }
        }
        return Ok(());
    }

    // 分支 B · 已登录：同目录换登另一账号 ⇒ 清掉上一账号的旧额度缓存。
    if let Some(new_hint) = fresh_hint {
        let old_email = row
            .summary
            .quota
            .as_ref()
            .and_then(|q| q.account_email.as_deref());
        let old_hint = row.summary.credential_hint.as_deref();
        let email_switched = old_email.is_some_and(|old| !old.eq_ignore_ascii_case(&new_hint));
        let hint_switched =
            old_hint.is_some_and(|old| old.contains('@') && !old.eq_ignore_ascii_case(&new_hint));
        if email_switched || hint_switched {
            state.db.clear_quota(id)?;
        }
        if row.summary.credential_hint.as_deref() != Some(new_hint.as_str()) {
            if let Some(mut fresh) = state.db.get_profile(id)? {
                fresh.summary.credential_hint = Some(new_hint);
                fresh.summary.updated_at = Utc::now().to_rfc3339();
                state.db.update_profile(&fresh)?;
            }
        }
    }
    Ok(())
}

pub async fn check_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileCheckResult>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D-015 既有语义保持：旧版拷贝式 Antigravity 卡（无 AGY_ACCOUNT_HOME）
    // 检查恒 400 引导重建（antigravity_legacy_copy_card_activation_is_rejected）。
    // 076 S1 起 helper 对旧快照卡统一返回 Ok(None)，此处显式保住 400 语义。
    if row.summary.agent == AgentKind::Antigravity {
        let payload = decrypt_row_payload(&state, &row)?;
        if let Err(e) = resolve_account_home(&payload, &state.config.user_home) {
            return Err(ApiError::bad_request(e.to_string()));
        }
    }

    // 076 S1 (I-107)：五家零拷贝 OAuth 真指针卡统一「重检 + 重缓存 + 登出
    // 清残留」：恒回写检查结果；已登出 ⇒ 清旧额度缓存 + 重置干净
    // credential_hint；同目录换登 ⇒
    // 清旧账号额度缓存并更新 hint（全程绝不改写 encrypted_payload）。
    // 旧快照卡（helper 返回 None）落回下方泛化既有路径，行为 100% 不变。
    if let Some((result, fresh_hint, is_host_default)) =
        run_zero_copy_oauth_check(&state, &row).await?
    {
        sync_zero_copy_oauth_check_cache(&state, &row, &result, fresh_hint, is_host_default)
            .await?;
        // 074 S1：检查回填后同步派生宿主默认元数据（仅五家零拷贝 OAuth
        // 卡；标注值读取路径恒由 annotate_host_default_metadata_one 实时
        // 重算，此处仅让库内 summary JSON 与读视图一致，绝不落任何密钥）。
        if row.summary.auth_kind == AuthKind::OAuth && ZERO_COPY_AGENTS.contains(&row.summary.agent)
        {
            if let Ok(Some(mut fresh)) = state.db.get_profile(&id) {
                let before = (
                    fresh.summary.is_host_default,
                    fresh.summary.host_api_remnants.clone(),
                );
                annotate_host_default_metadata_one(&state, &mut fresh.summary);
                if fresh.summary.is_host_default != before.0
                    || fresh.summary.host_api_remnants != before.1
                {
                    let _ = state.db.update_profile(&fresh);
                }
            }
        }
        return Ok(Json(result));
    }

    let payload = decrypt_row_payload(&state, &row)?;
    let result =
        check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);

    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    // 074 S1：检查回填后同步派生宿主默认元数据（仅五家零拷贝 OAuth 卡；
    // 标注值读取路径恒由 annotate_host_default_metadata_one 实时重算，
    // 此处仅让库内 summary JSON 与读视图一致，绝不落任何密钥）。
    if row.summary.auth_kind == AuthKind::OAuth && ZERO_COPY_AGENTS.contains(&row.summary.agent) {
        if let Ok(Some(mut fresh)) = state.db.get_profile(&id) {
            let before = (
                fresh.summary.is_host_default,
                fresh.summary.host_api_remnants.clone(),
            );
            annotate_host_default_metadata_one(&state, &mut fresh.summary);
            if fresh.summary.is_host_default != before.0
                || fresh.summary.host_api_remnants != before.1
            {
                let _ = state.db.update_profile(&fresh);
            }
        }
    }

    Ok(Json(result))
}

pub async fn refresh_profile_quota(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 退出配置体系，单卡额度刷新入口拒止（批量刷新仍只
    // 返回不支持状态，不阻断其他平台）。
    guard_omp_config_entry(row.summary.agent)?;

    // 076 S1 (I-107)：五家零拷贝 OAuth 卡刷新额度前先重检本地目录并同步
    // 缓存（已登出 ⇒ 清旧额度缓存 + 重置干净 credential_hint，绝不残留）。
    // C065 裁 A：!result.ok 时仅 Antigravity/Codex/Kimi/Grok 严格短路
    // fetch_profile_quota 回干净 200 卡；Claude 的 fetch 是零网络纯本地
    // statusline 读盘，清旧后继续以磁盘实时真值重建 quota（062 兼容）。
    if let Some((result, fresh_hint, is_host_default)) =
        run_zero_copy_oauth_check(&state, &row).await?
    {
        sync_zero_copy_oauth_check_cache(&state, &row, &result, fresh_hint, is_host_default)
            .await?;
        if !result.ok && row.summary.agent != AgentKind::Claude {
            let mut updated = state
                .db
                .get_profile(&id)?
                .map(|r| r.summary)
                .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
            // 075 S1 (T260/I-106)：查额度回卡前补运行态派生标注（用户点「查额度」后
            // isHostDefault 瞬间被洗掉、默认目录徽章/隐藏删除钮/专属区失效的直接诱因）。
            annotate_pi_live_status_one(&state, &mut updated);
            annotate_host_default_metadata_one(&state, &mut updated);
            return Ok(Json(updated));
        }
    }

    let snap = crate::quota::fetch_profile_quota(&state, &row).await?;
    state.db.update_quota(&id, &snap)?;

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：查额度回卡前补运行态派生标注（用户点「查额度」后
    // isHostDefault 瞬间被洗掉、默认目录徽章/隐藏删除钮/专属区失效的直接诱因）。
    annotate_pi_live_status_one(&state, &mut updated);
    annotate_host_default_metadata_one(&state, &mut updated);
    Ok(Json(updated))
}

pub async fn refresh_profile_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 已退出配置体系，token 刷新鉴权入口一并拒止。
    guard_omp_config_entry(row.summary.agent)?;

    let mut payload = decrypt_row_payload(&state, &row)?;
    crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let result =
        check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);
    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：刷新 token 回卡前补运行态派生标注。
    annotate_pi_live_status_one(&state, &mut updated);
    annotate_host_default_metadata_one(&state, &mut updated);
    Ok(Json(updated))
}

pub async fn refresh_quotas_batch(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<Vec<ProfileSummary>>, ApiError> {
    let req: RefreshQuotasRequest = if body.iter().all(|b| b.is_ascii_whitespace()) {
        RefreshQuotasRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("请求体 JSON 格式无效: {e}")))?
    };

    let summaries = state.db.list_profiles(req.agent)?;
    let filter_ids = req.profile_ids;
    let mut updated_profiles = Vec::new();

    for summary in summaries {
        if let Some(ref ids) = filter_ids {
            if !ids.iter().any(|id| id == &summary.id) {
                continue;
            }
        }
        // 035 C014 补轮（撤销 027 S2 的「未点名跳过 Antigravity」）：D1 起
        // `fetch_profile_quota` 在入口把 Antigravity 短路到官方
        // `agy usage --json` CLI；确定性前置检查（legacy 卡 / 未登录 / 缺 agy）
        // 全离线返回 `supported=false` 安全形态，依然零 Google 内部接口、
        // 零 OAuth 刷新。
        let Some(row) = state.db.get_profile(&summary.id)? else {
            continue;
        };
        // 076 S1 (I-107)：零拷贝 OAuth 卡先重检 + 同步缓存（已登出 ⇒ 清旧
        // 额度缓存 + 重置干净 hint）。C065 裁 A：!result.ok 时仅
        // Antigravity/Codex/Kimi/Grok 严格短路 fetch_profile_quota 直接收进
        // 干净回卡；Claude 清旧后继续纯本地 statusline 读盘重建（062 兼容）。
        // 末尾仍统一批量 annotate_pi_live_status + annotate_host_default_metadata。
        if let Some((result, fresh_hint, is_host_default)) =
            run_zero_copy_oauth_check(&state, &row).await?
        {
            sync_zero_copy_oauth_check_cache(&state, &row, &result, fresh_hint, is_host_default)
                .await?;
            if !result.ok && row.summary.agent != AgentKind::Claude {
                if let Some(fresh) = state.db.get_profile(&row.summary.id)? {
                    updated_profiles.push(fresh.summary);
                }
                continue;
            }
        }
        let snap = match crate::quota::fetch_profile_quota(&state, &row).await {
            Ok(s) => s,
            Err(e) => QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(e.to_string()),
                updated_at: Utc::now().to_rfc3339(),
            },
        };
        let _ = state.db.update_quota(&row.summary.id, &snap);
        if let Some(fresh) = state.db.get_profile(&row.summary.id)? {
            updated_profiles.push(fresh.summary);
        }
    }

    // 075 S1 (T260/I-106)：批量刷额度回卡前补运行态派生标注。
    annotate_pi_live_status(&state, &mut updated_profiles);
    annotate_host_default_metadata(&state, &mut updated_profiles);
    Ok(Json(updated_profiles))
}

// ===================== Runtime settings (stage-026 S2) =====================
// Pure-config channel: these handlers only ever persist into
// `profiles.runtime_settings_json` via `Db::update_runtime_settings` and write
// agent config files through the providers' `apply_runtime_settings_*` path.
// The write path below never decrypts `encrypted_payload` and never touches
// `.credentials.json` / `auth.json` / `.claude.json` / Pi `models.json`.

/// Canonical Codex reasoning-effort ladder (must match
/// `codex::CODEX_REASONING_LEVEL_DESCRIPTIONS`).
const CODEX_RUNTIME_EFFORT_LEVELS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

fn unsupported_runtime_capabilities(agent: AgentKind) -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: false,
        note: Some(format!(
            "{} 暂不支持纯配置运行调优（无对应的 settings/config 键位）",
            agent
        )),
        ..Default::default()
    }
}

/// Default `<data_dir>` used by helpers that are not handed an `AppState`
/// (tests / legacy call sites). Mirrors `AppConfig::resolve`.
fn default_agent_data_dir(user_home: &FsPath) -> PathBuf {
    std::env::var_os("AGENT_PANEL_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".agent-panel"))
}

/// Stage-088 S8 / D2.2: read the authoritative `config/agents/<id>.toml`
/// (with the engines.rs-compatible fallback chain) and derive the capability
/// matrix from it. Explicit paths keep callers/tests independent of the
/// process environment (only the documented env overrides are consulted).
pub(crate) fn runtime_capabilities_for_paths(
    agent: AgentKind,
    auth_kind: Option<AuthKind>,
    pi_subagents_installed: Option<bool>,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> AgentRuntimeCapabilities {
    match load_agent_config_for_paths(agent, data_dir, user_home) {
        Some(config) => config.capabilities(auth_kind, pi_subagents_installed),
        None => unsupported_runtime_capabilities(agent),
    }
}

/// Stage-088 S8 / D2.2: capability matrix for an agent + card auth kind.
/// `pi_subagents_installed = Some(false)` greys out Pi's subagent settings.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn runtime_capabilities_for(
    agent: AgentKind,
    auth_kind: Option<AuthKind>,
    pi_subagents_installed: Option<bool>,
) -> AgentRuntimeCapabilities {
    let user_home = crate::config::resolve_user_home().unwrap_or_default();
    let data_dir = default_agent_data_dir(&user_home);
    runtime_capabilities_for_paths(
        agent,
        auth_kind,
        pi_subagents_installed,
        &data_dir,
        &user_home,
    )
}

/// Legacy wrapper kept for tests and call sites without card context.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn runtime_capabilities(agent: AgentKind) -> AgentRuntimeCapabilities {
    runtime_capabilities_for(agent, None, None)
}

/// 089 整改：能力裁剪共享 helper（读滤 / 存清同源）。完全以传入的能力矩阵
/// 字段为判据，不写死任何引擎名或鉴权名单；只改内存副本，调用方负责决定
/// 是否落库（读路径绝不落库）。
pub(crate) fn strip_unsupported_runtime_settings(
    settings: &mut ProfileRuntimeSettings,
    caps: &AgentRuntimeCapabilities,
) {
    if !caps.supports_default_model {
        settings.default_model = None;
    }
    if !caps.supports_global_thinking {
        settings.default_thinking_level = None;
    }
    if !caps.supports_per_model_thinking {
        settings.model_thinking_levels.clear();
    }
    if !caps.supports_subagent_model {
        settings.subagent_model = None;
        settings.subagent_model_force = None;
    }
    if !caps.supports_subagent_thinking {
        settings.subagent_thinking_level = None;
    }
    if !caps.supports_auto_compact_toggle {
        settings.auto_compact_enabled = None;
    }
    if !caps.supports_auto_compact_trigger {
        settings.auto_compact_trigger_tokens = None;
        settings.auto_compact_trigger_expr = None;
    }
    if !caps.supports_keep_recent_tokens {
        settings.auto_compact_keep_recent_tokens = None;
        settings.model_keep_recent_overrides.clear();
    }
    if !caps.supports_per_model_compact {
        settings.model_compact_overrides.clear();
    }
}

/// Curated official model lists for supported agents (no secrets involved).
/// Stage-088 S8 / D2.3: sourced from `[models.fallback]` in the agent TOML.
pub(crate) fn official_runtime_model_options(agent: AgentKind) -> Vec<RuntimeModelOption> {
    let user_home = crate::config::resolve_user_home().unwrap_or_default();
    let data_dir = default_agent_data_dir(&user_home);
    official_runtime_model_options_for_paths(agent, &data_dir, &user_home)
}

/// D2.3/AT7: load the `[models]` owning definition. The documented stage
/// harness may point `AGENT_PANEL_AGENTS_DIR` at an explicit agents directory;
/// when unset (production) the shared `load_agent_config` resolution applies.
fn load_agent_config_for_paths(
    agent: AgentKind,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> Option<crate::agent_config::AgentConfig> {
    let id = crate::agent_config::config_id_for_agent(agent)?;
    if let Some(raw) = std::env::var_os("AGENT_PANEL_AGENTS_DIR") {
        let text = raw.to_string_lossy();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if let Ok(config) =
                crate::agent_config::load_agent_config_from_dir(FsPath::new(trimmed), id)
            {
                return Some(config);
            }
        }
    }
    Some(crate::agent_config::load_agent_config(
        id, data_dir, user_home,
    ))
}

pub(crate) fn official_runtime_model_options_for_paths(
    agent: AgentKind,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    let options = load_agent_config_for_paths(agent, data_dir, user_home)
        .map(|config| config.official_model_options())
        .unwrap_or_default();
    // S8a / I-204：Antigravity 的 3 个 Orchestrator 变体在面板侧合成为单条
    // 规范项（不做二级选单）；其余平台原样返回。
    if agent == AgentKind::Antigravity {
        return collapse_agy_orchestrator_options(options);
    }
    options
}

fn codex_canonical_runtime_levels(raw_levels: &[Value]) -> Option<Vec<String>> {
    let levels: Vec<String> = raw_levels
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| CODEX_RUNTIME_EFFORT_LEVELS.contains(&s.as_str()))
        .collect();
    (!levels.is_empty()).then_some(levels)
}

// ============ 027 S2：单源双向同步（API 表单 ↔ runtime_settings） ============

fn trimmed(value: &str) -> Option<String> {
    let t = value.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// Platforms whose API form shares ownership of `ProfileRuntimeSettings`
/// fields (main model / subagent model / Codex thinking levels). Only these
/// agents participate in the single-source bidirectional sync and lazy
/// back-fill of old API-key cards. D4（088 S2）：omp 退出配置体系，不再参与
/// 任何运行配置同步（仅历史档案只读展示）。
pub(crate) fn supports_runtime_settings_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Pi
            | AgentKind::Claude
            | AgentKind::Codex
            | AgentKind::Opencode
            | AgentKind::Grok
    )
}

/// Stage-028 S2: platforms whose API form owns a bidirectional enabled-model
/// list (`piModelConfigs` / `codexModelConfigs` / `opencodeModelConfigs`).
/// Claude is deliberately excluded: its API form is the four-slot mapping
/// (`claudeHaikuModel` / `claudeSonnetModel` / `claudeOpusModel` /
/// `claudeFableModel`), and runtime-side model additions must never touch
/// those slots.
pub(crate) fn supports_enabled_models_sync(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Pi | AgentKind::Omp | AgentKind::Codex | AgentKind::Opencode
    )
}

/// Extract the fields an agent's API form owns from a decrypted payload into
/// `ProfileRuntimeSettings`. Read-only over the payload. Fields outside the
/// API form's ownership (`auto_compact_enabled`, `auto_compact_keep_recent_tokens`,
/// `model_compact_overrides`, and Pi/OMP/Claude/OpenCode thinking levels)
/// stay at their defaults.
pub(crate) fn extract_runtime_settings_from_payload(
    agent: AgentKind,
    payload: &SecretPayload,
) -> ProfileRuntimeSettings {
    let opts = &payload.provider_options;
    let opt = |key: &str| opts.get(key).and_then(|s| trimmed(s));
    let flag_true = |key: &str| opts.get(key).map(|s| s.trim()).is_some_and(|s| s == "true");
    let default_model = payload.model.as_deref().and_then(trimmed);
    let mut settings = match agent {
        AgentKind::Codex => {
            let subagent_clear = opts
                .get("codexSubagentModelClear")
                .or_else(|| opts.get("subagentModelClear"))
                .map(|s| s.trim())
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
            let subagent_model = if subagent_clear {
                None
            } else {
                opt("codexSubagentModel").or_else(|| opt("subagentModel"))
            };
            // Any of the three clear flags also wipes the subagent effort.
            let subagent_effort_clear =
                subagent_clear || flag_true("codexSubagentReasoningEffortClear");
            let subagent_thinking_level = if subagent_effort_clear {
                None
            } else {
                opt("codexSubagentReasoningEffort")
            };
            let mut model_thinking_levels = HashMap::new();
            // `codexModelConfigs` JSON array: collect each item's id (`id`/
            // `model`/`slug`) with its whitelisted per-model reasoning level.
            if let Some(raw) = opts
                .get("codexModelConfigs")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
                    for item in items {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let Some(id) = ["id", "model", "slug"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                            .and_then(trimmed)
                        else {
                            continue;
                        };
                        let Some(level) = ["defaultReasoningLevel", "default_reasoning_level"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                        else {
                            continue;
                        };
                        let level = level.trim().to_ascii_lowercase();
                        if CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str()) {
                            model_thinking_levels.insert(id, level);
                        }
                    }
                }
            }
            ProfileRuntimeSettings {
                default_model,
                default_thinking_level: opt("codexReasoningEffort"),
                model_thinking_levels,
                subagent_model,
                subagent_thinking_level,
                ..ProfileRuntimeSettings::default()
            }
        }
        AgentKind::Claude => ProfileRuntimeSettings {
            default_model,
            subagent_model: opt("claudeSubagentModel").or_else(|| opt("subagentModel")),
            // `claudeAutoCompactWindow`: valid integer at/above the floor.
            auto_compact_trigger_tokens: opts
                .get("claudeAutoCompactWindow")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|n| *n >= crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW),
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Pi | AgentKind::Omp => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                // Y6: 标准键 `subagentModel` 优先，旧别名 `piSubagentModel`
                // 仅兜底（与 overlay 写入顺序、前端 `subagentFieldFor` 读键一致）。
                opt("subagentModel").or_else(|| opt("piSubagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Opencode => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                opt("opencodeSubagentModel").or_else(|| opt("subagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Grok => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                opt("grokSubagentModel").or_else(|| opt("subagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        _ => ProfileRuntimeSettings {
            default_model,
            ..ProfileRuntimeSettings::default()
        },
    };
    // Stage-028 S2: on form-owned platforms the extracted model list doubles
    // as the `enabled_models` snapshot (configs first, then the profile's own
    // default model), so add/remove in the form reaches the runtime-side
    // catalog sync without a second write. Empty extraction stays `None`
    // (stage-027 providers keep their `None` behavior untouched).
    if supports_enabled_models_sync(agent) {
        let opts = runtime_model_options_from_payload(agent, payload);
        settings.enabled_models = (!opts.is_empty()).then_some(opts);
    }
    settings
}

/// Merge an API-form payload into the persisted runtime settings: the payload
/// overwrites only the fields its platform's form owns; everything else
/// (auto-compact toggles, per-model compact overrides, non-Codex thinking
/// levels, ...) is preserved verbatim from `existing`.
pub(crate) fn merge_api_payload_into_runtime_settings(
    agent: AgentKind,
    payload: &SecretPayload,
    existing: Option<ProfileRuntimeSettings>,
) -> ProfileRuntimeSettings {
    let mut merged = existing.unwrap_or_default();
    let extracted = extract_runtime_settings_from_payload(agent, payload);
    // All supported platforms: the form owns the main model + subagent model.
    merged.default_model = extracted.default_model;
    merged.subagent_model = extracted.subagent_model;
    // Stage-028 S2: the form's model list is the enabled-model source of
    // truth — add/remove a model in the form and the runtime snapshot (and
    // with it the third-party provider catalogs) follows immediately.
    if supports_enabled_models_sync(agent) {
        merged.enabled_models = extracted.enabled_models;
    }
    match agent {
        AgentKind::Codex => {
            merged.default_thinking_level = extracted.default_thinking_level;
            merged.model_thinking_levels = extracted.model_thinking_levels;
            merged.subagent_thinking_level = extracted.subagent_thinking_level;
        }
        AgentKind::Claude => {
            // Only sync the Compact window when the form explicitly carries
            // `claudeAutoCompactWindow`; an absent key keeps the existing
            // value so runtime-configured windows are never wiped by a form
            // that simply doesn't render the field.
            if payload
                .provider_options
                .contains_key("claudeAutoCompactWindow")
            {
                merged.auto_compact_trigger_tokens = extracted.auto_compact_trigger_tokens;
            }
            // R3: 显式清除标记 `claudeAutoCompactWindowClear == "true"` 清空
            // 持久化窗口（后置判定：与窗口值同时出现时清除优先）；该临时键
            // 由调用方在落盘前剔除，密文中永不出现。
            if payload
                .provider_options
                .get("claudeAutoCompactWindowClear")
                .map(|s| s.trim())
                == Some("true")
            {
                merged.auto_compact_trigger_tokens = None;
            }
        }
        _ => {}
    }
    merged
}

/// Project persisted runtime settings onto the API view (summary.model +
/// provider_options). Purely a read-only view transformation over an
/// already-decrypted in-memory payload — callers never persist the mutated
/// copy, so the encrypted payload stays byte-identical (AT2).
pub(crate) fn apply_runtime_settings_overlay_to_api_view(
    agent: AgentKind,
    rt: &ProfileRuntimeSettings,
    model: &mut Option<String>,
    provider_options: &mut HashMap<String, String>,
) {
    // Authoritative main-model sync: only when a configurable agent supports
    // runtime default_model does runtime_settings project onto `model`;
    // supported agents with default_model=no (e.g. Grok) keep the card's own
    // `profiles.model`. (`!caps.supported` retains legacy helper behavior for
    // deactivated/unsupported unit-test fixtures.)
    let view_caps = runtime_capabilities_for(agent, Some(AuthKind::ApiKey), None);
    if !view_caps.supported || view_caps.supports_default_model {
        *model = rt.default_model.clone();
    }

    let subagent_key = match agent {
        AgentKind::Claude => "claudeSubagentModel",
        AgentKind::Codex => "codexSubagentModel",
        // Pi/OMP: the frontend `ProfileFormModal.subagentFieldFor` reads the
        // generic `subagentModel` key — the legacy `piSubagentModel` alias
        // must only ever be cleaned up, never written.
        AgentKind::Pi | AgentKind::Omp => "subagentModel",
        AgentKind::Opencode => "opencodeSubagentModel",
        AgentKind::Grok => "grokSubagentModel",
        _ => "",
    };
    if !subagent_key.is_empty() {
        match rt
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(m) => {
                provider_options.insert(subagent_key.to_string(), m.to_string());
                // A concrete value supersedes the clear flags and stale
                // aliases so the form round-trips without conflicts. For
                // Pi/OMP the platform key IS the generic `subagentModel`,
                // so only the legacy `piSubagentModel` alias is cleared —
                // never the value just written.
                provider_options.remove("codexSubagentModelClear");
                provider_options.remove("subagentModelClear");
                if subagent_key == "subagentModel" {
                    provider_options.remove("piSubagentModel");
                } else {
                    provider_options.remove("subagentModel");
                }
            }
            None => {
                provider_options.remove(subagent_key);
                provider_options.remove("subagentModel");
                provider_options.remove("piSubagentModel");
            }
        }
    }

    if agent == AgentKind::Codex {
        match rt
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) => {
                provider_options.insert("codexReasoningEffort".to_string(), level.to_string());
            }
            None => {
                provider_options.remove("codexReasoningEffort");
            }
        }
        match rt
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) => {
                provider_options.insert(
                    "codexSubagentReasoningEffort".to_string(),
                    level.to_string(),
                );
                provider_options.remove("codexSubagentReasoningEffortClear");
                provider_options.remove("codexSubagentModelClear");
                provider_options.remove("subagentModelClear");
            }
            None => {
                provider_options.remove("codexSubagentReasoningEffort");
            }
        }
        // Per-entry sync inside the existing `codexModelConfigs` JSON array:
        // a configured level is written, an unconfigured one removes both key
        // spellings. Entries without a recognizable id are left untouched, and
        // the array is only re-serialized when something actually changed.
        if let Some(raw) = provider_options
            .get("codexModelConfigs")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
                let mut changed = false;
                let mut updated = Vec::with_capacity(items.len());
                for item in items {
                    let mut item = item;
                    if let Some(obj) = item.as_object_mut() {
                        let id = ["id", "model", "slug"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(id) = id {
                            let hit = rt
                                .model_thinking_levels
                                .iter()
                                .find(|(m, _)| m.trim() == id)
                                .map(|(_, level)| level.trim().to_ascii_lowercase())
                                .filter(|level| {
                                    CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str())
                                });
                            match hit {
                                Some(level) => {
                                    obj.insert(
                                        "defaultReasoningLevel".to_string(),
                                        Value::String(level),
                                    );
                                    changed = true;
                                }
                                None => {
                                    if obj.remove("defaultReasoningLevel").is_some()
                                        || obj.remove("default_reasoning_level").is_some()
                                    {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    updated.push(item);
                }
                if changed {
                    provider_options.insert(
                        "codexModelConfigs".to_string(),
                        Value::Array(updated).to_string(),
                    );
                }
            }
        }
    }

    if agent == AgentKind::Claude {
        match rt.auto_compact_trigger_tokens {
            Some(n) => {
                provider_options.insert("claudeAutoCompactWindow".to_string(), n.to_string());
            }
            None => {
                provider_options.remove("claudeAutoCompactWindow");
            }
        }
        // R3: 临时清除标记只服务于 merge 判定，视图永不回显，防表单回环
        // 把标记带回下一次提交。
        provider_options.remove("claudeAutoCompactWindowClear");
    }

    // Stage-028 S2: authoritative enabled-models projection. A non-empty
    // `enabled_models` snapshot rebuilds the form's JSON array key in
    // snapshot order: ids already present keep their full original JSON
    // object (`compat` / `input` / `maxTokens` / `reasoning` / … survive),
    // new ids get the platform's standard entry, ids missing from the
    // snapshot are removed. Codex additionally carries
    // `defaultReasoningLevel` from `model_thinking_levels` on new entries
    // (existing entries were already synced above). Claude never reaches
    // this branch (`supports_enabled_models_sync` == false), so its four
    // mapping slots are structurally untouched.
    if supports_enabled_models_sync(agent) {
        // I-064: Pi native builtin cards (`piNativeBuiltin == "true"`) never
        // project `enabled_models` into `piModelConfigs` — the disk
        // models.json must stay an empty shell (zero-write invariant), so the
        // form-side rebuild is skipped entirely for them.
        let pi_native_builtin_skip = agent == AgentKind::Pi
            && provider_options
                .get("piNativeBuiltin")
                .map(|s| s.trim())
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
        if !pi_native_builtin_skip {
            if let Some(enabled) = rt
                .enabled_models
                .as_ref()
                .filter(|models| !models.is_empty())
            {
                let key = match agent {
                    AgentKind::Pi | AgentKind::Omp => "piModelConfigs",
                    AgentKind::Codex => "codexModelConfigs",
                    AgentKind::Opencode => "opencodeModelConfigs",
                    _ => "",
                };
                if !key.is_empty() {
                    let id_keys: &[&str] = if agent == AgentKind::Codex {
                        &["id", "model", "slug"]
                    } else {
                        &["id"]
                    };
                    let original = provider_options
                        .get(key)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .and_then(|val| val.as_array().cloned())
                        .unwrap_or_default();
                    fn entry_id<'a>(item: &'a Value, id_keys: &[&str]) -> Option<&'a str> {
                        item.as_object().and_then(|obj| {
                            id_keys.iter().find_map(|k| {
                                obj.get(*k)
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|id| !id.is_empty())
                            })
                        })
                    }
                    let mut rebuilt: Vec<Value> = Vec::with_capacity(enabled.len());
                    let mut seen: Vec<&str> = Vec::with_capacity(enabled.len());
                    for option in enabled {
                        let id = option.id.trim();
                        if id.is_empty() || seen.contains(&id) {
                            continue;
                        }
                        seen.push(id);
                        if let Some(existing) = original
                            .iter()
                            .find(|item| entry_id(item, id_keys) == Some(id))
                        {
                            rebuilt.push(existing.clone());
                            continue;
                        }
                        rebuilt.push(enabled_models_standard_entry(agent, option, rt));
                    }
                    let rebuilt_raw = Value::Array(rebuilt).to_string();
                    if provider_options.get(key).map(|s: &String| s.trim())
                        != Some(rebuilt_raw.as_str())
                    {
                        provider_options.insert(key.to_string(), rebuilt_raw);
                    }
                }
            }
        }
    }
}

/// Standard JSON entry the enabled-models projection synthesizes for a model
/// id that has no existing entry in the form's array (stage-028 S2):
/// Pi/OMP `{ id, name, reasoning: true, input: ["text"], contextWindow? }`,
/// Codex `{ id, displayName?, contextWindow?, reasoningLevels?,
/// defaultReasoningLevel? }`, OpenCode `{ id, name?, contextWindow? }`.
fn enabled_models_standard_entry(
    agent: AgentKind,
    option: &RuntimeModelOption,
    rt: &ProfileRuntimeSettings,
) -> Value {
    let id = option.id.trim();
    let name = option
        .name
        .clone()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    let mut entry = serde_json::Map::new();
    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            entry.insert(
                "name".to_string(),
                Value::String(name.unwrap_or_else(|| id.to_string())),
            );
            entry.insert("reasoning".to_string(), Value::Bool(true));
            entry.insert("input".to_string(), json!(["text"]));
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
        }
        AgentKind::Codex => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            if let Some(name) = name {
                entry.insert("displayName".to_string(), Value::String(name));
            }
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
            if let Some(levels) = option
                .reasoning_levels
                .as_ref()
                .filter(|levels| !levels.is_empty())
            {
                entry.insert("reasoningLevels".to_string(), json!(levels));
            }
            let level = rt
                .model_thinking_levels
                .iter()
                .find(|(model, _)| model.trim() == id)
                .map(|(_, level)| level.trim().to_ascii_lowercase())
                .filter(|level| CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str()));
            if let Some(level) = level {
                entry.insert("defaultReasoningLevel".to_string(), Value::String(level));
            }
        }
        _ => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            if let Some(name) = name {
                entry.insert("name".to_string(), Value::String(name));
            }
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
        }
    }
    Value::Object(entry)
}

/// 老 API 卡惰性迁移：ApiKey 卡缺 `runtime_settings` 时解密提取一次并回填
/// `runtime_settings_json`（用原 `updated_at`，不改变卡片新鲜度），返回提取值；
/// 官方鉴权卡原样返回现有值（首次为 None）。回填一次后，列表/详情查询零解密。
pub(crate) fn ensure_api_runtime_settings_seeded(
    state: &AppState,
    row: &ProfileRow,
) -> Result<Option<ProfileRuntimeSettings>, ApiError> {
    if row.summary.runtime_settings.is_none()
        && row.summary.auth_kind == AuthKind::ApiKey
        && supports_runtime_settings_agent(row.summary.agent)
    {
        let payload = decrypt_row_payload(state, row)?;
        let extracted = extract_runtime_settings_from_payload(row.summary.agent, &payload);
        if !extracted.is_empty() {
            state.db.update_runtime_settings(
                &row.summary.id,
                Some(&extracted),
                &row.summary.updated_at,
            )?;
            return Ok(Some(extracted));
        }
    }
    Ok(row.summary.runtime_settings.clone())
}

/// One `[models."<alias>"]` entry extracted from a Kimi Code `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KimiConfigModel {
    /// Editor-facing model option (id/name/context window/effort levels).
    pub option: RuntimeModelOption,
    /// The model's own default effort level, when declared.
    pub default_effort: Option<String>,
}

/// Extract Kimi Code `[models."<alias>"]` entries from a `config.toml`:
/// `display_name` / `support_efforts` (string array; explicit empty AND
/// absent key both stay `Some(vec![])` = 明确无思考档位，对齐真实
/// `K2.7 Code Highspeed` 行为；键存在但非数组维持 `None` 未知) /
/// `default_effort` / `max_context_size`.
/// Zero network, zero secrets.
pub fn kimi_models_from_config_toml(toml_str: &str) -> Vec<KimiConfigModel> {
    let Ok(doc) = toml_str.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (alias, item) in models_tbl.iter() {
        let Some(tbl) = item.as_table() else {
            continue;
        };
        let display_name = tbl
            .get("display_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let support_efforts = match tbl.get("support_efforts") {
            // C022-c：`support_efforts` 键缺失 = 明确「无思考档位」
            // （`Some(vec![])`，对齐真实 `K2.7 Code Highspeed` 行为；`None`
            // 会让 rotate 快照回落平台档位）；键存在但非数组（legacy bool）
            // 维持 `None`（未知）。
            None => Some(Vec::new()),
            Some(v) => v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            }),
        };
        let default_effort = tbl
            .get("default_effort")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context_window = tbl
            .get("max_context_size")
            .and_then(|v| v.as_integer())
            .map(|v| v.max(0) as u64);
        out.push(KimiConfigModel {
            option: RuntimeModelOption {
                id: alias.to_string(),
                name: display_name,
                context_window,
                reasoning_levels: support_efforts,
            },
            default_effort,
        });
    }
    out
}

/// Extract model options for an API-key card from its `provider_options`
/// (`*ModelConfigs` declarations or Claude model slots). Never returns keys,
/// base URLs, or any other secret — ids/names/windows/effort levels only.
fn runtime_model_options_from_payload(
    agent: AgentKind,
    payload: &SecretPayload,
) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let parse_json_array = |raw: Option<&String>| -> Vec<Value> {
        let Some(raw) = raw.map(|s: &String| s.trim()).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Array(items)) => items,
            _ => Vec::new(),
        }
    };
    let push_option = |options: &mut Vec<RuntimeModelOption>,
                       id: &str,
                       name: Option<String>,
                       context_window: Option<u64>,
                       reasoning_levels: Option<Vec<String>>| {
        let id = id.trim();
        if id.is_empty()
            || options
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(id))
        {
            return;
        }
        options.push(RuntimeModelOption {
            id: id.to_string(),
            name: name.filter(|n| !n.trim().is_empty()),
            context_window,
            reasoning_levels,
        });
    };

    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            for cfg in crate::providers::pi::parse_pi_model_configs(
                payload.provider_options.get("piModelConfigs"),
            ) {
                push_option(&mut options, &cfg.id, cfg.name, cfg.context_window, None);
            }
        }
        AgentKind::Codex => {
            for item in parse_json_array(payload.provider_options.get("codexModelConfigs")) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let id = ["id", "model", "slug"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_str));
                let Some(id) = id else { continue };
                let name = ["displayName", "name"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_str))
                    .map(str::to_string);
                let window = ["contextWindow", "context_window"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_u64));
                let levels = ["reasoningLevels", "reasoning_levels"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_array))
                    .and_then(|arr| codex_canonical_runtime_levels(arr));
                push_option(&mut options, id, name, window, levels);
            }
        }
        AgentKind::Opencode => {
            for item in parse_json_array(payload.provider_options.get("opencodeModelConfigs")) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(id) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let name = obj.get("name").and_then(Value::as_str).map(str::to_string);
                let window = ["contextWindow", "context_window"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_u64));
                let variants = opencode_extract_variants(obj);
                push_option(&mut options, id, name, window, variants);
            }
        }
        AgentKind::Claude => {
            // Claude slots: each configured tier model is a selectable option.
            for slot in [
                "claudeHaikuModel",
                "claudeSonnetModel",
                "claudeOpusModel",
                "claudeFableModel",
            ] {
                if let Some(id) = payload.provider_options.get(slot) {
                    push_option(&mut options, id, None, None, None);
                }
            }
        }
        AgentKind::Kimi => {
            // Kimi Code cards: model catalog lives in the captured
            // `config.toml` `[models]` table (zero network, zero secrets).
            for cfg in kimi_models_from_config_toml(
                payload
                    .files
                    .get(crate::providers::kimi::CONFIG_FILE_KEY)
                    .map(String::as_str)
                    .unwrap_or(""),
            ) {
                push_option(
                    &mut options,
                    &cfg.option.id,
                    cfg.option.name,
                    cfg.option.context_window,
                    cfg.option.reasoning_levels,
                );
            }
        }
        _ => {}
    }

    // Fallback: the profile's own default model is always selectable.
    if let Some(model) = payload
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        push_option(&mut options, model, None, None, None);
    }
    options
}

/// Rich apply context for callers that already hold a decrypted payload
/// (activate / isolated-instance launch). The decryption itself belongs to the
/// auth channel; this function adds no additional decryption.
pub fn runtime_apply_context(agent: AgentKind, payload: &SecretPayload) -> RuntimeApplyContext {
    let is_third_party_api = payload
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || payload
            .base_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let provider_id = match agent {
        AgentKind::Pi | AgentKind::Omp => {
            Some(crate::providers::pi::resolve_provider_and_api(payload).0)
        }
        AgentKind::Opencode => Some(crate::providers::opencode::resolve_provider_id(payload)),
        _ => None,
    };
    let mut model_windows: HashMap<String, u64> = HashMap::new();
    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            for cfg in crate::providers::pi::parse_pi_model_configs(
                payload.provider_options.get("piModelConfigs"),
            ) {
                if let Some(window) = cfg.context_window {
                    model_windows.insert(cfg.id, window);
                }
            }
        }
        AgentKind::Codex | AgentKind::Opencode => {
            let key = if agent == AgentKind::Codex {
                "codexModelConfigs"
            } else {
                "opencodeModelConfigs"
            };
            if let Some(raw) = payload.provider_options.get(key) {
                if let Ok(serde_json::Value::Array(items)) =
                    serde_json::from_str::<serde_json::Value>(raw)
                {
                    for item in items {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let Some(id) = obj
                            .get("id")
                            .or_else(|| obj.get("model"))
                            .or_else(|| obj.get("slug"))
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        if let Some(window) = obj
                            .get("contextWindow")
                            .or_else(|| obj.get("context_window"))
                            .and_then(Value::as_u64)
                            .filter(|w| *w > 0)
                        {
                            model_windows.insert(id.trim().to_string(), window);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    RuntimeApplyContext {
        is_third_party_api,
        provider_id,
        model_windows,
        ..Default::default()
    }
}

/// Secret-free apply context for the pure-config update path: built only from
/// the non-secret `ProfileSummary` (auth kind / base url / model). The PUT
/// handler never decrypts `encrypted_payload` (AT2 red line).
pub fn runtime_context_from_summary(
    agent: AgentKind,
    summary: &ProfileSummary,
) -> RuntimeApplyContext {
    let is_third_party_api = summary.auth_kind == AuthKind::ApiKey;
    let provider_id = match agent {
        AgentKind::Pi | AgentKind::Omp => Some(
            crate::providers::pi::infer_provider_and_api(
                summary.base_url.as_deref(),
                summary.model.as_deref(),
            )
            .0
            .to_string(),
        ),
        AgentKind::Opencode => Some(crate::providers::opencode::derive_provider_id(
            summary.base_url.as_deref(),
        )),
        _ => None,
    };
    // Model windows live in the encrypted payload's provider_options; the
    // pure-config channel reads no secrets, so compaction reserve derivation
    // falls back to the 1M default window inside the provider helpers.
    RuntimeApplyContext {
        is_third_party_api,
        provider_id,
        model_windows: HashMap::new(),
        ..Default::default()
    }
}

fn validate_runtime_settings(
    agent: AgentKind,
    capabilities: &AgentRuntimeCapabilities,
    settings: &ProfileRuntimeSettings,
) -> Result<(), ApiError> {
    validate_runtime_settings_with_models(agent, capabilities, &[], settings)
}

/// D3 (C158): candidate-model aware validation. Candidate models come from the
/// card's current catalog (`enabledModels` + the shared read-only resolution
/// chain); an empty slice keeps the legacy capability-only behavior.
fn validate_runtime_settings_with_models(
    agent: AgentKind,
    capabilities: &AgentRuntimeCapabilities,
    candidate_models: &[RuntimeModelOption],
    settings: &ProfileRuntimeSettings,
) -> Result<(), ApiError> {
    let invalid_level = |field: &str, level: &str, allowed: &[String]| {
        ApiError::bad_request(format!(
            "{field} 取值 \"{level}\" 不受支持，允许: {}",
            if allowed.is_empty() {
                "（无）".to_string()
            } else {
                allowed.join("/")
            }
        ))
    };
    let check_level = |field: &str,
                       raw: Option<&str>,
                       allowed: &[String],
                       extra: &[&str]|
     -> Result<(), ApiError> {
        let Some(level) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        let ok = allowed
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(level))
            || extra
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(level));
        if ok {
            Ok(())
        } else {
            let mut all = allowed.to_vec();
            all.extend(extra.iter().map(|value| (*value).to_string()));
            Err(invalid_level(field, level, &all))
        }
    };

    if !capabilities.supported {
        return Err(ApiError::bad_request(format!(
            "{} 暂不支持运行配置调优",
            agent
        )));
    }

    if capabilities.supports_global_thinking && !capabilities.thinking_levels.is_empty() {
        // D3 Claude: provider-only levels outside the persistent TOML ladder
        // (currently `max`, env-only) stay accepted for the default model.
        let provider_extra: Vec<&str> = if agent == AgentKind::Claude {
            crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS
                .iter()
                .copied()
                .filter(|level| {
                    !capabilities
                        .thinking_levels
                        .iter()
                        .any(|toml_level| toml_level.eq_ignore_ascii_case(level))
                })
                .collect()
        } else {
            Vec::new()
        };
        let extra: &[&str] = &provider_extra;
        check_level(
            "defaultThinkingLevel",
            settings.default_thinking_level.as_deref(),
            &capabilities.thinking_levels,
            extra,
        )?;
    }
    // Kimi / Antigravity declare `per_model_thinking = no` in TOML but have
    // historically validated `modelThinkingLevels` against the global ladder
    // (legacy stored keys). Keep that guard without re-enabling the UI flag.
    let per_model_allowed: Option<&[String]> = if capabilities.supports_per_model_thinking
        && !capabilities.per_model_thinking_levels.is_empty()
    {
        Some(&capabilities.per_model_thinking_levels)
    } else if matches!(agent, AgentKind::Antigravity | AgentKind::Kimi)
        && !capabilities.thinking_levels.is_empty()
    {
        Some(&capabilities.thinking_levels)
    } else {
        None
    };
    if let Some(allowed) = per_model_allowed {
        for (model, level) in &settings.model_thinking_levels {
            check_level(
                &format!("modelThinkingLevels[{model}]"),
                Some(level),
                allowed,
                &[],
            )?;
        }
    }
    if capabilities.supports_subagent_thinking && !capabilities.subagent_thinking_levels.is_empty()
    {
        check_level(
            "subagentThinkingLevel",
            settings.subagent_thinking_level.as_deref(),
            &capabilities.subagent_thinking_levels,
            &[],
        )?;
    }

    if let Some(min_tokens) = capabilities.min_compact_tokens {
        if let Some(tokens) = settings.auto_compact_trigger_tokens {
            if tokens < min_tokens {
                return Err(ApiError::bad_request(format!(
                    "{agent} autoCompactTriggerTokens 不得低于 {min_tokens}（当前 {tokens}）"
                )));
            }
        }
        for (model, tokens) in &settings.model_compact_overrides {
            if *tokens < min_tokens {
                return Err(ApiError::bad_request(format!(
                    "{agent} modelCompactOverrides[{model}] 不得低于 {min_tokens}（当前 {tokens}）"
                )));
            }
        }
    }

    // D3 (C158): symbolic compact trigger expressions are validated per
    // platform; invalid ones must never be silently ignored by the writers.
    if let Some(raw) = settings
        .auto_compact_trigger_expr
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        match agent {
            AgentKind::Antigravity => validate_auto_compact_trigger_expr(
                agent,
                raw,
                capabilities.min_compact_tokens.unwrap_or(10_000),
            )?,
            AgentKind::Opencode => validate_auto_compact_trigger_expr(
                agent,
                raw,
                capabilities.min_compact_tokens.unwrap_or(1),
            )?,
            _ => {}
        }
    }

    // D3 (C158): Codex rejects out-of-list models and levels the selected
    // model does not declare. Checks only apply when the candidate catalog is
    // known (an empty list keeps the legacy permissive behavior).
    if agent == AgentKind::Codex {
        if !candidate_models.is_empty() {
            if let Some(sub) = settings
                .subagent_model
                .as_deref()
                .map(str::trim)
                .filter(|sub| !sub.is_empty())
            {
                if !candidate_models
                    .iter()
                    .any(|model| model.id.eq_ignore_ascii_case(sub))
                {
                    return Err(ApiError::bad_request(format!(
                        "subagentModel 取值 \"{sub}\" 不在当前可用模型列表中"
                    )));
                }
            }
        }
        let target_model_id = settings
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|sub| !sub.is_empty())
            .or_else(|| {
                settings
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
            });
        if let Some(level) = settings
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            if let Some(model) = candidate_model_by_id(candidate_models, target_model_id) {
                if let Some(levels) = model.reasoning_levels.as_ref() {
                    if levels.is_empty()
                        || !levels
                            .iter()
                            .any(|candidate| candidate.trim().eq_ignore_ascii_case(level))
                    {
                        return Err(ApiError::bad_request(format!(
                            "subagentThinkingLevel 取值 \"{level}\" 不受模型 \"{}\" 支持，允许: {}",
                            model.id,
                            if levels.is_empty() {
                                "（无）".to_string()
                            } else {
                                levels.join("/")
                            }
                        )));
                    }
                }
            }
        }
        if let Some(level) = settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            if let Some(model) =
                candidate_model_by_id(candidate_models, settings.default_model.as_deref())
            {
                if let Some(levels) = model.reasoning_levels.as_ref() {
                    if !levels
                        .iter()
                        .any(|candidate| candidate.trim().eq_ignore_ascii_case(level))
                    {
                        return Err(ApiError::bad_request(format!(
                            "defaultThinkingLevel 取值 \"{level}\" 不受模型 \"{}\" 支持，允许: {}",
                            model.id,
                            if levels.is_empty() {
                                "（无）".to_string()
                            } else {
                                levels.join("/")
                            }
                        )));
                    }
                }
            }
        }
        for (model_id, level) in &settings.model_thinking_levels {
            if let Some(model) = candidate_model_by_id(candidate_models, Some(model_id)) {
                if let Some(levels) = model.reasoning_levels.as_ref() {
                    if !levels
                        .iter()
                        .any(|candidate| candidate.trim().eq_ignore_ascii_case(level.trim()))
                    {
                        return Err(ApiError::bad_request(format!(
                            "modelThinkingLevels[{model_id}] 取值 \"{level}\" 不受模型支持，允许: {}",
                            if levels.is_empty() {
                                "（无）".to_string()
                            } else {
                                levels.join("/")
                            }
                        )));
                    }
                }
            }
        }
    }

    // D3 / R1-3: OpenCode subagent variants must exist on the selected model.
    if agent == AgentKind::Opencode {
        if let Some(level) = settings
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|level| !level.is_empty())
        {
            let target_model_id = settings
                .subagent_model
                .as_deref()
                .map(str::trim)
                .filter(|sub| !sub.is_empty())
                .or_else(|| {
                    settings
                        .default_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|model| !model.is_empty())
                });
            if let Some(model) = candidate_model_by_id(candidate_models, target_model_id) {
                if let Some(levels) = model.reasoning_levels.as_ref() {
                    if levels.is_empty()
                        || !levels
                            .iter()
                            .any(|candidate| candidate.trim().eq_ignore_ascii_case(level))
                    {
                        return Err(ApiError::bad_request(format!(
                            "subagentThinkingLevel 取值 \"{level}\" 不受模型 \"{}\" 支持，允许: {}",
                            model.id,
                            if levels.is_empty() {
                                "（无）".to_string()
                            } else {
                                levels.join("/")
                            }
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn candidate_model_by_id<'a>(
    models: &'a [RuntimeModelOption],
    raw: Option<&str>,
) -> Option<&'a RuntimeModelOption> {
    let id = raw.map(str::trim).filter(|id| !id.is_empty())?;
    if let Some(exact) = models
        .iter()
        .find(|model| model.id.eq_ignore_ascii_case(id))
    {
        return Some(exact);
    }
    // OpenCode local config stores bare keys under `provider.<pid>.models`
    // while runtime settings may reference `<pid>/<bare>` (or vice versa).
    if let Some((_, bare)) = id.split_once('/') {
        return models
            .iter()
            .find(|model| model.id.eq_ignore_ascii_case(bare));
    }
    let suffix = format!("/{id}");
    models.iter().find(|model| {
        model.id.len() > suffix.len()
            && model.id[model.id.len() - suffix.len()..].eq_ignore_ascii_case(&suffix)
    })
}

fn parse_compact_percent(raw: &str) -> Option<f64> {
    let number = raw.strip_suffix('%')?;
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|percent| percent.is_finite() && *percent > 0.0 && *percent < 100.0)
}

fn parse_compact_scaled_tokens(raw: &str) -> Option<u64> {
    let (number, factor) = if let Some(number) = raw.strip_suffix('K') {
        (number, 1_000.0_f64)
    } else if let Some(number) = raw.strip_suffix('M') {
        (number, 1_000_000.0_f64)
    } else {
        return None;
    };
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| (value * factor).round() as u64)
}

fn parse_compact_integer(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}

fn validate_auto_compact_trigger_expr(
    agent: AgentKind,
    raw: &str,
    min_tokens: u64,
) -> Result<(), ApiError> {
    if parse_compact_percent(raw).is_some() {
        return Ok(());
    }
    if agent == AgentKind::Antigravity {
        if let Some(tokens) = parse_compact_scaled_tokens(raw) {
            if tokens >= min_tokens {
                return Ok(());
            }
            return Err(ApiError::bad_request(format!(
                "{agent} autoCompactTriggerExpr 折算后不得低于 {min_tokens}（当前 {raw}）"
            )));
        }
    }
    let Some(tokens) = parse_compact_integer(raw) else {
        return Err(ApiError::bad_request(format!(
            "{agent} autoCompactTriggerExpr 取值 \"{raw}\" 非法（支持百分比、K/M 或整数 token）"
        )));
    };
    if tokens < min_tokens {
        return Err(ApiError::bad_request(format!(
            "{agent} autoCompactTriggerExpr 不得低于 {min_tokens}（当前 {tokens}）"
        )));
    }
    Ok(())
}

pub async fn get_profile_runtime_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileRuntimeSettingsResponse>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // D4（088 S2 / R1-4）：omp 已退出配置体系，单卡 GET/PUT/刷新均返回 400。
    let agent = row.summary.agent;
    guard_omp_config_entry(agent)?;
    // 老卡惰性回填（ApiKey 卡一次性解密提取落盘；官方卡原样返回现有值）。
    let mut summary = row.summary.clone();
    summary.runtime_settings = ensure_api_runtime_settings_seeded(&state, &row)?;
    let pi_subagents_installed = (agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
    let capabilities = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        pi_subagents_installed,
        &state.config.data_dir,
        &state.config.user_home,
    );
    // 035 S2：Antigravity 卡只读回显 —— 无已保存运行配置时，解密零 token 指针
    // payload 解析该卡自身 target_home，从 settings.json / .codinghub-env 读出
    // 既有配置作为初值（零写入、零网络；旧版无 AGY_ACCOUNT_HOME 卡回落缺省）。
    let mut current_settings = summary.runtime_settings.clone().unwrap_or_default();
    if agent == AgentKind::Antigravity && current_settings.is_empty() {
        if let Some(echoed) = read_only_agy_runtime_echo(&state, &row) {
            current_settings = echoed;
        }
    }
    // I-049：Kimi 卡无已存运行配置时只读回显既有 config.toml（default_model /
    // 逐模型 default_effort / [thinking].effort / [secondary_model]），零写入。
    // 062 S4：零拷贝副号优先回显自身绑定账号目录的 config.toml；目录缺
    // config.toml 时再回退宿主 live dir（旧快照卡/宿主语义零回归）。
    if agent == AgentKind::Kimi && current_settings.is_empty() {
        if let Some(echoed) = read_only_kimi_runtime_echo(&state, &row) {
            current_settings = echoed;
        } else {
            // D-021：活跃 Kimi ApiKey 卡的 live `config.toml` 就是单一共享 API
            // 副本目录（薄 shim 注入 KIMI_CODE_HOME 指向它），回读优先命中
            // `accounts/kimi/account-api/config.toml`，不存在再回落宿主目录
            // （旧快照卡/非活跃卡语义零回归）。
            let echo_dir = if row.summary.is_active_default
                && uses_shared_api_replica(AgentKind::Kimi, row.summary.auth_kind)
            {
                let shared = state.config.agent_api_shared_dir(AgentKind::Kimi);
                if shared
                    .join(crate::providers::kimi::CONFIG_FILE_KEY)
                    .is_file()
                {
                    shared
                } else {
                    crate::providers::kimi::KimiProvider::resolve_live_dir(&state.config.user_home)
                }
            } else {
                crate::providers::kimi::KimiProvider::resolve_live_dir(&state.config.user_home)
            };
            current_settings =
                crate::providers::kimi::read_runtime_settings_from_kimi_dir(&echo_dir);
        }
    }
    // 089 整改 / C182：读时按 TOML 静态能力（pi_subagents_installed=None）裁剪
    // 不支持字段；返回前端的 capabilities 仍保留实时探测，绝不回写 DB。
    let storage_caps = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    strip_unsupported_runtime_settings(&mut current_settings, &storage_caps);
    if agent == AgentKind::Antigravity {
        let persisted = summary
            .cached_models
            .clone()
            .filter(|models| !models.is_empty())
            .or_else(|| {
                state
                    .db
                    .get_profile_cached_models(&summary.id)
                    .ok()
                    .flatten()
                    .filter(|models| !models.is_empty())
            });
        #[allow(unused_mut)]
        let (mut available_models, mut is_fallback, mut cached_at, _is_stale) =
            resolve_agy_models_with_meta(Some(&state.config.data_dir), &summary, persisted);

        // S8a / I-204：历史落盘的 Orchestrator 变体（`gemini-pro-orchestrator-neon`
        // / `-argon` 或 `Orchestrator (Neon)` 展示名）读回时归一为规范 id，
        // 确保前端下拉稳定选中单条 Orchestrator、不触发过时警告。
        if let Some(raw) = current_settings.default_model.as_deref() {
            let canonical = canonicalize_agy_model_id(raw);
            if canonical != raw.trim() {
                current_settings.default_model = Some(canonical.to_string());
            }
        }

        #[cfg(not(test))]
        if (is_fallback || _is_stale)
            && crate::config::is_agent_cli_installed(AgentKind::Antigravity)
        {
            match tokio::time::timeout(
                Duration::from_secs(3),
                refresh_agy_models_into_caches(state.clone()),
            )
            .await
            {
                Ok(Ok(fresh)) if !fresh.is_empty() => {
                    available_models = fresh;
                    is_fallback = false;
                    cached_at = agy_disk_cache_read(&state.config.data_dir).map(|d| d.cached_at);
                }
                Ok(Ok(_)) | Ok(Err(_)) => {}
                Err(_) => {
                    spawn_agy_models_startup_refresh(state.clone());
                }
            }
        }

        let configured_model = current_settings
            .default_model
            .as_deref()
            .or(summary.model.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (stale_model_warning, suggested_models) =
            detect_stale_agy_model(configured_model, &available_models, is_fallback);

        return Ok(Json(ProfileRuntimeSettingsResponse {
            runtime_settings: current_settings,
            available_models,
            capabilities,
            is_fallback: Some(is_fallback),
            cached_at,
            stale_model_warning,
            suggested_models,
        }));
    }

    // Stage-028 S2: ApiKey 卡优先把持久化的非空 enabledModels 快照作为可选模型
    // 列表（运行配置是单源，模型增删后编辑器立即看到权威列表）；快照缺失或为空
    // 时回落 provider_options 提取。modelThinkingLevels 中可能存在但不在列表里的
    // 模型键交由前端结合 runtimeSettings 自行兜底。
    // I-051：模型来源单一同源 —— 与 rotate-capabilities 快照共用共享解析链
    // （ApiKey 卡绝不跌落官方精选；Kimi 卡零网络读宿主 config.toml 优先）。
    let available_models = resolve_profile_available_models(&state, &row)?;
    Ok(Json(ProfileRuntimeSettingsResponse {
        runtime_settings: current_settings,
        available_models,
        capabilities,
        is_fallback: None,
        cached_at: None,
        stale_model_warning: None,
        suggested_models: Vec::new(),
    }))
}

/// 035 S2：Antigravity 只读回显辅助（`get_profile_runtime_settings` 专用）。
/// 任何失败（旧版卡缺 AGY_ACCOUNT_HOME / 目录缺失）都回落 `None`，绝不报错。
fn read_only_agy_runtime_echo(
    state: &AppState,
    row: &ProfileRow,
) -> Option<ProfileRuntimeSettings> {
    let payload = decrypt_row_payload(state, row).ok()?;
    let (target_home, _is_host_default) =
        resolve_account_home(&payload, &state.config.user_home).ok()?;
    Some(read_runtime_settings_from_account_home(&target_home))
}

/// 062 S4：Kimi 零拷贝副号只读回显辅助（`get_profile_runtime_settings` 专用）。
/// 解密零 token 指针 payload 定位该卡绑定账号目录；目录缺 config.toml、
/// 旧快照卡（无目录指针）或任何一步失败回落 `None`，由调用方再回退宿主
/// `KimiProvider::resolve_live_dir`。零写入、零网络、凭据零触碰。
fn read_only_kimi_runtime_echo(
    state: &AppState,
    row: &ProfileRow,
) -> Option<ProfileRuntimeSettings> {
    let payload = decrypt_row_payload(state, row).ok()?;
    let resolved = resolve_account_dir(AgentKind::Kimi, &payload, &state.config.user_home)?;
    let (dir, _is_host_default) = resolved.ok()?;
    if !dir.join(crate::providers::kimi::CONFIG_FILE_KEY).is_file() {
        return None;
    }
    Some(crate::providers::kimi::read_runtime_settings_from_kimi_dir(
        &dir,
    ))
}

/// I-051: 共享只读模型解析链（`AppState` 在手时的便捷入口），与
/// `get_profile_runtime_settings` / rotate-capabilities 快照单源同构。
pub(crate) fn resolve_profile_available_models(
    state: &AppState,
    row: &ProfileRow,
) -> Result<Vec<RuntimeModelOption>, ApiError> {
    resolve_profile_available_models_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        row,
    )
}

/// I-051 核心纯函数（无需完整 `AppState`，供 rotate-capabilities 快照与
/// 单测直接调用）。模型来源优先级：
/// - `ApiKey` 卡（硬红线：绝不跌落 `official_runtime_model_options`）：
///   `enabled_models`(非空) → `cached_models_json`(非空) → 解密 payload 提取
///   → 仍空且 `summary.model` 非空则构造单元素兑底；
/// - Kimi（官方/快照卡）：宿主 `config.toml` → `cached_models_json` →
///   解密快照 `files["config.toml"]`；
/// - Codex：`codex_models_from_cache` → `cached_models_json` → 官方精选；
/// - Claude（官方/OAuth 卡）：`claude_models_from_cache_for_row`（本地真源
///   模型目录，零拷贝副号优先）→ `cached_models_json` → 官方精选；
/// - Antigravity：`agy_models_cache_read` → `cached_models_json` → 官方精选；
/// - 其余：`cached_models_json` → 官方精选。
///
/// 解密失败严格传播（`Err`），由调用方决定整请求报错还是按卡降级。
pub(crate) fn resolve_profile_available_models_with(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    row: &ProfileRow,
) -> Result<Vec<RuntimeModelOption>, ApiError> {
    resolve_profile_available_models_with_data_dir(db, crypto, user_home, None, row)
}

pub(crate) fn resolve_profile_available_models_with_data_dir(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
    row: &ProfileRow,
) -> Result<Vec<RuntimeModelOption>, ApiError> {
    let summary = &row.summary;
    let agent = summary.agent;
    let persisted = summary
        .cached_models
        .clone()
        .filter(|models| !models.is_empty())
        // 双保险：row 快照缺失时直读 `cached_models_json` 列（同一数据源，
        // 覆盖调用方持未水合 row 的极端情形；其余路径零额外查询）。
        .or_else(|| {
            db.get_profile_cached_models(&summary.id)
                .ok()
                .flatten()
                .filter(|models| !models.is_empty())
        });
    if summary.auth_kind == AuthKind::ApiKey {
        if let Some(models) = summary
            .runtime_settings
            .as_ref()
            .and_then(|rt| rt.enabled_models.as_ref())
            .filter(|models| !models.is_empty())
            .cloned()
        {
            return Ok(models);
        }
        if let Some(models) = persisted {
            return Ok(models);
        }
        let payload = decrypt_row_payload_with(crypto, row)?;
        let mut models = runtime_model_options_from_payload(agent, &payload);
        // I-064: single-provider Pi native builtin API cards walk the local
        // authoritative chain (models-store[pid] → `pi --list-models` rows
        // filtered to the card's provider → builtin data/<pid>.json) before
        // the payload extraction fallback. The chain never mixes other
        // providers and never errors (missing sources → empty → next source).
        if agent == AgentKind::Pi {
            let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
            if crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&pid.as_str()) {
                let chain = pi_native_builtin_chain_models(user_home, &pid);
                if !chain.is_empty() {
                    return Ok(chain);
                }
            }
        }
        if models.is_empty() {
            if let Some(model) = summary
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.push(RuntimeModelOption {
                    id: model.to_string(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                });
            }
        }
        return Ok(models);
    }
    if agent == AgentKind::Kimi {
        // 062 S4：零拷贝副号优先读自身绑定账号目录 config.toml 的 `[models]`
        // 表；目录缺 config.toml（或表为空）再走既有宿主链（宿主 live dir →
        // cached_models_json → payload 快照），旧快照卡零回归。
        if let Some(options) = kimi_account_dir_models(crypto, row, user_home) {
            if !options.is_empty() {
                return Ok(options);
            }
        }
        let from_config = kimi_host_config_models(user_home);
        if !from_config.is_empty() {
            return Ok(from_config);
        }
        if let Some(models) = persisted {
            return Ok(models);
        }
        let payload = decrypt_row_payload_with(crypto, row)?;
        return Ok(payload
            .files
            .get(crate::providers::kimi::CONFIG_FILE_KEY)
            .map(|toml_str| {
                kimi_models_from_config_toml(toml_str)
                    .into_iter()
                    .map(|cfg| cfg.option)
                    .collect()
            })
            .unwrap_or_default());
    }
    if agent == AgentKind::Codex {
        // D2.3: Codex official cards prefer their own account-dir
        // `<target_dir>/models_cache.json`; host `~/.codex` stays the fallback.
        let cached = codex_models_from_cache_for_row(crypto, row, user_home);
        if !cached.is_empty() {
            return Ok(cached);
        }
        let official = data_dir
            .map(|dir| official_runtime_model_options_for_paths(agent, dir, user_home))
            .unwrap_or_else(|| official_runtime_model_options(agent));
        return Ok(persisted.unwrap_or(official));
    }
    if agent == AgentKind::Claude {
        // 077 I-108：Claude 官方 OAuth 卡优先直读本地真源模型目录
        // （零拷贝副号账号目录优先、宿主回落；零网络、跳过 badges/overflow）。
        // 非空即直接返回（绝不拼进陈旧 `claude-opus-4-5` 内置表或裸别名）；
        // 为空再回落 `cached_models_json` → 官方内置精选（离线测试与无缓存
        // 机器 100% 兼容）。ApiKey 卡已在上方分支先行返回，绝不受影响。
        let cached = claude_models_from_cache_for_row(crypto, row, user_home);
        if !cached.is_empty() {
            return Ok(cached);
        }
        return Ok(persisted.unwrap_or_else(|| official_runtime_model_options(agent)));
    }
    if agent == AgentKind::Antigravity {
        // 039 S1 / I-029 / I-135：Antigravity 官方鉴权卡优先读最近一次
        // `agy models` 进程内缓存 → 磁盘共享缓存 `<data_dir>/agy-models-cache.json`
        // → 每卡 `cached_models_json` 持久化缓存 → 内置精选基座列表。
        let (models, _is_fallback, _cached_at, _is_stale) =
            resolve_agy_models_with_meta(data_dir, summary, persisted);
        return Ok(models);
    }
    if agent == AgentKind::Opencode {
        if let Some(models) = persisted {
            return Ok(models);
        }
        let mut options = host_config_models(user_home, agent);
        let fallback = data_dir
            .map(|dir| official_runtime_model_options_for_paths(agent, dir, user_home))
            .unwrap_or_else(|| official_runtime_model_options(agent));
        merge_runtime_model_options(&mut options, fallback);
        return Ok(options);
    }
    let fallback = data_dir
        .map(|dir| official_runtime_model_options_for_paths(agent, dir, user_home))
        .unwrap_or_else(|| official_runtime_model_options(agent));
    Ok(persisted.unwrap_or(fallback))
}

/// 062 S4：零拷贝 Kimi 副号绑定账号目录的 config.toml `[models]` 只读解析。
/// 无目录指针（旧快照卡）回落 `None`；解密失败/目录缺 config.toml/坏 TOML
/// 亦回落 `None`，由调用方按既有宿主链回退。零写入、零网络、凭据零触碰。
fn kimi_account_dir_models(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Option<Vec<RuntimeModelOption>> {
    let payload = decrypt_row_payload_with(crypto, row).ok()?;
    let resolved = resolve_account_dir(AgentKind::Kimi, &payload, user_home)?;
    let (dir, _is_host_default) = resolved.ok()?;
    let toml_str =
        std::fs::read_to_string(dir.join(crate::providers::kimi::CONFIG_FILE_KEY)).ok()?;
    Some(
        kimi_models_from_config_toml(&toml_str)
            .into_iter()
            .map(|cfg| cfg.option)
            .collect(),
    )
}

/// 零网络读取宿主 Kimi CLI `config.toml` 的 `[models]` 表（缺文件/坏 TOML
/// 返回空 Vec，由调用方回落下一来源）。
fn kimi_host_config_models(user_home: &FsPath) -> Vec<RuntimeModelOption> {
    let toml_str = std::fs::read_to_string(
        crate::providers::kimi::KimiProvider::resolve_live_dir(user_home)
            .join(crate::providers::kimi::CONFIG_FILE_KEY),
    )
    .unwrap_or_default();
    kimi_models_from_config_toml(&toml_str)
        .into_iter()
        .map(|cfg| cfg.option)
        .collect()
}

// ==================== I-064: Pi 多厂商共存（后端内存比对 + 本地权威链） ====================

/// One provider-tagged `pi --list-models` row: `Some(provider)` for 6-column
/// tables, `None` for the legacy single-column shape.
pub(crate) type PiCliModelRow = (Option<String>, RuntimeModelOption);

/// Borrowed view used by the same-provider mutex grouping in
/// [`annotate_pi_live_status_with`] (keyed by `(agent, provider_id)` —
/// stage-049: Pi and Omp judge their own directories independently).
type PiCardGroup<'a> =
    HashMap<(AgentKind, &'a str), Vec<(usize, &'a ProfileSummary, &'a Option<String>)>>;

/// I-064 same-provider live-status annotation — the single shared judgment
/// (C026 invariant) behind `list/get/create/update/activate/pi-attach/
/// pi-detach` and the rotate snapshot. Stage-049 extends it to the whole
/// Pi family: for every `agent ∈ {Pi, Omp} && auth_kind == ApiKey` card it
/// fills `pi_provider_id` (resolved from the payload via
/// `resolve_provider_and_api`) and `pi_live_enabled`, where `Some(true)`
/// requires the host `<agent_dir>/auth.json` key for that provider to equal
/// the card's decrypted key (Pi reads `~/.pi/agent/auth.json`, Omp reads
/// `~/.omp/agent/auth.json` — physically isolated dirs, never cross-read)
/// AND the card to be the unique winner among same-`(agent, provider_id)`
/// cards (priority: `is_active_default` → newest `updated_at` → smallest
/// `id`, so duplicates stay deterministic). Same-provider cards that lose
/// get `Some(false)`; non-Pi-family / non-API-key cards keep both fields
/// `None` (omitted on the wire). Decryption failures degrade to `None`/`None`
/// for that card only. Plaintext keys exist purely in memory here and are
/// never logged or serialized.
pub(crate) fn annotate_pi_live_status_with(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    profiles: &mut [ProfileSummary],
) {
    let is_family_api_card = |p: &ProfileSummary| {
        p.auth_kind == AuthKind::ApiKey && matches!(p.agent, AgentKind::Pi | AgentKind::Omp)
    };
    if !profiles.iter().any(is_family_api_card) {
        return;
    }
    // One keys map per agent directory, read only when that family branch
    // actually has cards (Pi and Omp dirs are physically isolated).
    let pi_keys = std::cell::OnceCell::new();
    let omp_keys = std::cell::OnceCell::new();
    let live_keys_for = |agent: AgentKind| -> &HashMap<String, Option<String>> {
        match agent {
            AgentKind::Omp => omp_keys.get_or_init(|| {
                crate::providers::pi::read_pi_auth_provider_keys_in(
                    &crate::providers::pi::pi_family_dir(user_home, AgentKind::Omp),
                )
            }),
            _ => pi_keys.get_or_init(|| {
                crate::providers::pi::read_pi_auth_provider_keys_in(
                    &crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi),
                )
            }),
        }
    };

    // (profiles index, agent, provider_id, decrypted card key) per Pi-family
    // API-key card.
    let mut cards: Vec<(usize, AgentKind, String, Option<String>)> = Vec::new();
    for (idx, summary) in profiles.iter().enumerate() {
        if !is_family_api_card(summary) {
            continue;
        }
        let agent = summary.agent;
        let resolved = db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload_with(crypto, &row).ok())
            .map(|payload| {
                let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
                let key = payload
                    .api_key
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                (pid, key)
            });
        let Some((provider_id, key)) = resolved else {
            continue;
        };
        cards.push((idx, agent, provider_id, key));
    }
    for (idx, _, provider_id, _) in &cards {
        profiles[*idx].pi_provider_id = Some(provider_id.clone());
    }

    // One winner per (agent, provider id): the card whose key equals the
    // live key on disk in that agent's own directory, with
    // `is_active_default` first, then newest `updated_at`, then smallest
    // `id` (stable tie-break for identical duplicate cards).
    let mut winner: HashMap<(AgentKind, String), usize> = HashMap::new();
    {
        let mut per_pid: PiCardGroup<'_> = HashMap::new();
        for (idx, agent, pid, key) in &cards {
            per_pid
                .entry((*agent, pid.as_str()))
                .or_default()
                .push((*idx, &profiles[*idx], key));
        }
        for ((agent, pid), group) in per_pid {
            let live_key = live_keys_for(agent).get(pid);
            let candidates: Vec<usize> = group
                .iter()
                .filter(|(_, _, key)| {
                    matches!(
                        (live_key, *key),
                        (Some(Some(live)), Some(card)) if live == card
                    )
                })
                .map(|(idx, _, _)| *idx)
                .collect();
            if candidates.is_empty() {
                continue;
            }
            let best = candidates.into_iter().min_by(|a, b| {
                let sa = &profiles[*a];
                let sb = &profiles[*b];
                sb.is_active_default
                    .cmp(&sa.is_active_default)
                    .then_with(|| sb.updated_at.cmp(&sa.updated_at))
                    .then_with(|| sa.id.cmp(&sb.id))
            });
            if let Some(best) = best {
                winner.insert((agent, pid.to_string()), best);
            }
        }
    }

    for (idx, agent, pid, _) in &cards {
        profiles[*idx].pi_live_enabled =
            Some(winner.get(&(*agent, pid.clone())).copied() == Some(*idx));
    }
}

/// `AppState` convenience wrapper over [`annotate_pi_live_status_with`] for
/// the HTTP handlers.
pub(crate) fn annotate_pi_live_status(state: &AppState, profiles: &mut [ProfileSummary]) {
    annotate_pi_live_status_with(&state.db, &state.crypto, &state.config.user_home, profiles);
}

/// Annotate a single summary in place (single-card handlers).
pub(crate) fn annotate_pi_live_status_one(state: &AppState, summary: &mut ProfileSummary) {
    let mut one = vec![summary.clone()];
    annotate_pi_live_status(state, &mut one);
    if let Some(annotated) = one.pop() {
        *summary = annotated;
    }
}

/// 074 S1 (T256)：宿主默认目录元数据运行态派生标注（零网络、零密钥泄露）。
/// 仅对五家零拷贝平台的 OAuth 卡生效：以内置坑位 id 前缀
/// (`builtin-host-*`) 或解密零 token 指针解析结果判定宿主默认，命中则设
/// `isHostDefault = true`，并只读探测宿主旧第三方 API 残留
/// （`inspect_host_api_remnants`，D-021 口径）非空时填充
/// `hostApiRemnants`。纯派生：永不写库、永不落任何密钥内容。
pub(crate) fn annotate_host_default_metadata_one(state: &AppState, summary: &mut ProfileSummary) {
    if summary.auth_kind != AuthKind::OAuth || !ZERO_COPY_AGENTS.contains(&summary.agent) {
        return;
    }
    let is_host_default = crate::api::system::is_builtin_host_profile_id(&summary.id)
        || state
            .db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload(state, &row).ok())
            .and_then(|payload| {
                resolve_account_dir(summary.agent, &payload, &state.config.user_home)
            })
            .map(|resolved| matches!(resolved, Ok((_, true))))
            .unwrap_or(false);
    if !is_host_default {
        return;
    }
    summary.is_host_default = Some(true);
    let remnants = inspect_host_api_remnants(summary.agent, &state.config.user_home);
    if !remnants.is_empty() {
        summary.host_api_remnants = Some(remnants);
    }
}

/// 074 S1：批量标注（`list_profiles` 列表路径；单卡标注恒实时重算）。
pub(crate) fn annotate_host_default_metadata(state: &AppState, profiles: &mut [ProfileSummary]) {
    for summary in profiles.iter_mut() {
        annotate_host_default_metadata_one(state, summary);
    }
}

// ---- I-064 local model sources: models-store.json / builtin catalog / CLI rows ----

/// Non-null keys of a Pi `thinkingLevelMap` ordered by the canonical ladder
/// (`off,minimal,low,medium,high,xhigh,max`), unknown keys following in map
/// order. Absent/empty map (or an all-null map) → `None`.
fn pi_thinking_levels_from_map(
    map: Option<&serde_json::Map<String, Value>>,
) -> Option<Vec<String>> {
    const LADDER: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    let map = map?;
    if map.is_empty() {
        return None;
    }
    let mut levels: Vec<String> = Vec::new();
    for key in LADDER {
        if map.get(key).is_some_and(|v| !v.is_null()) {
            levels.push(key.to_string());
        }
    }
    for (key, v) in map {
        if !v.is_null() && !LADDER.contains(&key.as_str()) {
            levels.push(key.clone());
        }
    }
    (!levels.is_empty()).then_some(levels)
}

/// Normalize one Pi model JSON entry (`models-store.json` item or builtin
/// catalog value) into a `RuntimeModelOption`; `fallback_id` covers builtin
/// catalog entries whose id only lives in the `"chat:<id>"` map key.
fn pi_model_json_to_option(model: &Value, fallback_id: Option<&str>) -> Option<RuntimeModelOption> {
    let obj = model.as_object()?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            fallback_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(RuntimeModelOption {
        id,
        name,
        context_window: obj.get("contextWindow").and_then(Value::as_u64),
        reasoning_levels: pi_thinking_levels_from_map(
            obj.get("thinkingLevelMap").and_then(Value::as_object),
        ),
    })
}

/// Read-only rows `(provider_id, option)` from the host
/// `~/.pi/agent/models-store.json` (top-level provider map). Missing or bad
/// JSON → empty Vec.
/// Read-only rows `(provider_id, option)` from one Pi-family dir's
/// `models-store.json` (top-level provider map; stage-049 parameterized —
/// callers pass `pi_family_dir(user_home, agent)`). Missing or bad JSON →
/// empty Vec.
fn pi_models_store_rows_in(dir: &FsPath) -> Vec<(String, RuntimeModelOption)> {
    let bytes = match std::fs::read(dir.join("models-store.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(providers) = val.as_object() else {
        return Vec::new();
    };
    let mut rows: Vec<(String, RuntimeModelOption)> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for (pid, entry) in providers {
        let models = entry
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for model in models {
            let Some(option) = pi_model_json_to_option(model, None) else {
                continue;
            };
            if seen
                .iter()
                .any(|(p, id)| p == pid && id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            seen.push((pid.clone(), option.id.to_ascii_lowercase()));
            rows.push((pid.clone(), option));
        }
    }
    rows
}

/// I-064: read-only extraction from the host Pi `models-store.json`, exact
/// `provider_filter` match (`None` keeps every provider). Missing/bad file →
/// empty Vec; zero network.
pub(crate) fn pi_models_store_models(
    user_home: &FsPath,
    provider_filter: Option<&str>,
) -> Vec<RuntimeModelOption> {
    pi_models_store_rows_in(&crate::providers::pi::pi_family_dir(
        user_home,
        AgentKind::Pi,
    ))
    .into_iter()
    .filter(|(pid, _)| match provider_filter {
        Some(filter) => pid == filter,
        None => true,
    })
    .map(|(_, option)| option)
    .collect()
}

/// Semantic-version triple from a release directory name (`1.6.0`, `v1.6.0`);
/// anything non-numeric → `None` (caller falls back to mtime).
fn parse_pi_release_version(name: &str) -> Option<(u64, u64, u64)> {
    let name = name.trim().trim_start_matches('v');
    let mut parts = name.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Release-candidate tuple for [`pi_pick_newest_release`]: `(version,
/// mtime, path)` — `version` is `None` for non-semver directory names.
type PiReleaseCandidate = (
    Option<(u64, u64, u64)>,
    std::time::SystemTime,
    std::path::PathBuf,
);

/// Newest Pi release directory under `install/releases/`: highest semantic
/// version wins; directories without a parseable version compare by mtime
/// (and always lose against versioned ones).
fn pi_pick_newest_release(releases_dir: &FsPath) -> Option<std::path::PathBuf> {
    let mut best: Option<PiReleaseCandidate> = None;
    for entry in std::fs::read_dir(releases_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let version = entry
            .file_name()
            .to_str()
            .and_then(parse_pi_release_version);
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        let better = match (&best, version) {
            (None, _) => true,
            (Some((best_version, _, _)), Some(v)) => match best_version {
                Some(bv) => v > *bv,
                None => true,
            },
            (Some((None, best_mtime, _)), None) => mtime > *best_mtime,
            (Some((Some(_), _, _)), None) => false,
        };
        if better {
            best = Some((version, mtime, path));
        }
    }
    best.map(|(_, _, path)| path)
}

/// I-064: read-only extraction from the newest Pi release's builtin catalog
/// `install/releases/<ver>/node_modules/@earendil-works/pi-ai/dist/providers/
/// data/<provider>.json` (shape `{ "<api>": { "chat:<id>": <model> } }`).
/// `provider_filter` is an exact provider-id match (`None` scans every data
/// file). Missing release tree / data file → empty Vec; zero network.
pub(crate) fn pi_builtin_catalog_models(
    user_home: &FsPath,
    provider_filter: Option<&str>,
) -> Vec<RuntimeModelOption> {
    let releases = user_home
        .join(".pi")
        .join("agent")
        .join("install")
        .join("releases");
    let Some(release) = pi_pick_newest_release(&releases) else {
        return Vec::new();
    };
    let data_dir = release
        .join("node_modules")
        .join("@earendil-works")
        .join("pi-ai")
        .join("dist")
        .join("providers")
        .join("data");

    let read_provider_file = |file_stem: &str| -> Vec<RuntimeModelOption> {
        let Ok(bytes) = std::fs::read(data_dir.join(format!("{file_stem}.json"))) else {
            return Vec::new();
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            return Vec::new();
        };
        let mut options: Vec<RuntimeModelOption> = Vec::new();
        for (_api, models) in val.as_object().into_iter().flatten() {
            for (key, model) in models.as_object().into_iter().flatten() {
                let fallback_id = key.split_once(':').map(|(_, rest)| rest);
                let Some(option) = pi_model_json_to_option(model, fallback_id) else {
                    continue;
                };
                if options
                    .iter()
                    .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
                {
                    continue;
                }
                options.push(option);
            }
        }
        options
    };

    match provider_filter {
        Some(filter) => read_provider_file(filter),
        None => {
            let mut options: Vec<RuntimeModelOption> = Vec::new();
            for entry in std::fs::read_dir(&data_dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                for option in read_provider_file(stem) {
                    if options
                        .iter()
                        .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
                    {
                        continue;
                    }
                    options.push(option);
                }
            }
            options
        }
    }
}

/// Best-effort synchronous `<pi> --list-models` probe with a 5s poll budget
/// (child process killed-orphaned past the deadline). Test builds never
/// spawn the host binary — hermetic unit tests always run against tempdir
/// homes without a `pi` install, so the probe is skipped there.
fn pi_cli_list_models_sync() -> Vec<PiCliModelRow> {
    if cfg!(test) {
        return Vec::new();
    }
    let binary = AgentKind::Pi.default_binary().to_string();
    run_pi_cli_list_models_with_timeout(&binary, Duration::from_secs(5))
}

/// Spawn-and-hold implementation behind [`pi_cli_list_models_sync`]: stdout
/// and stderr are drained on concurrent threads (a chatty child can never
/// deadlock on a full pipe), and on deadline the child is explicitly
/// `kill()`ed + `wait()`ed so no orphan `pi` process survives the probe.
fn run_pi_cli_list_models_with_timeout(binary: &str, timeout: Duration) -> Vec<PiCliModelRow> {
    use std::io::Read;
    let mut child = match std::process::Command::new(binary)
        .arg("--list-models")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return Vec::new(),
    };
    let mut stdout_pipe = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => {
                let stdout = stdout_thread.join().unwrap_or_default();
                let _ = stderr_thread.join();
                return parse_pi_cli_model_rows(&String::from_utf8_lossy(&stdout));
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_thread.join();
                    let _ = stderr_thread.join();
                    return Vec::new();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_thread.join();
                let _ = stderr_thread.join();
                return Vec::new();
            }
        }
    }
}

/// I-064 local authoritative chain for one single-provider native builtin Pi
/// card: `models-store.json[provider_id]` → `pi --list-models` rows filtered
/// to `provider == provider_id` → builtin `data/<provider_id>.json`. First
/// non-empty source wins; missing sources never error and never mix in other
/// providers' models.
fn pi_native_builtin_chain_models(
    user_home: &FsPath,
    provider_id: &str,
) -> Vec<RuntimeModelOption> {
    let from_store = pi_models_store_models(user_home, Some(provider_id));
    if !from_store.is_empty() {
        return from_store;
    }
    let from_cli: Vec<RuntimeModelOption> = pi_cli_list_models_sync()
        .into_iter()
        .filter(|(provider, _)| provider.as_deref() == Some(provider_id))
        .map(|(_, option)| option)
        .collect();
    if !from_cli.is_empty() {
        return from_cli;
    }
    pi_builtin_catalog_models(user_home, Some(provider_id))
}

/// Provider-tagged rows from the host Pi `models.json`
/// (`providers.<id>.models[]`, Pi dir only — no keys/URLs).
/// Provider-tagged rows from one Pi-family dir's `models.json`
/// (`providers.<id>.models[]`, stage-049 parameterized — callers pass
/// `pi_family_dir(user_home, agent)`; no keys/URLs).
fn pi_host_models_rows_in(dir: &FsPath) -> Vec<(String, RuntimeModelOption)> {
    let bytes = match std::fs::read(dir.join("models.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut rows: Vec<(String, RuntimeModelOption)> = Vec::new();
    let providers = val
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten();
    for (pid, provider) in providers {
        let models = provider
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for model in models {
            let Some(option) = pi_model_json_to_option(model, None) else {
                continue;
            };
            rows.push((pid.clone(), option));
        }
    }
    rows
}

/// I-064 merged local catalog for snapshot / official Pi cards:
/// `models-store.json` + host `models.json` + `pi --list-models` rows (the
/// CLI probe runs in the async caller and is passed in). While a single
/// provider contributes, ids stay bare; once more than one distinct provider
/// appears, every provider-tagged entry is annotated `<provider>/<model>`
/// (entries with unknown provider keep their bare id) so ids never collide
/// across vendors. Deduped by final id, first occurrence wins.
fn pi_snapshot_merged_models(
    user_home: &FsPath,
    cli_rows: Vec<PiCliModelRow>,
) -> Vec<RuntimeModelOption> {
    let pi_dir = crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi);
    let mut tagged: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    for (pid, option) in pi_models_store_rows_in(&pi_dir) {
        tagged.push((Some(pid), option));
    }
    for (pid, option) in pi_host_models_rows_in(&pi_dir) {
        tagged.push((Some(pid), option));
    }
    for row in cli_rows {
        tagged.push(row);
    }

    let mut distinct_providers: Vec<&str> = Vec::new();
    for (pid, _) in &tagged {
        if let Some(pid) = pid.as_deref() {
            if !distinct_providers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(pid))
            {
                distinct_providers.push(pid);
            }
        }
    }
    let qualify = distinct_providers.len() > 1;

    let mut out: Vec<RuntimeModelOption> = Vec::new();
    for (pid, mut option) in tagged {
        if qualify {
            if let Some(pid) = pid.as_deref() {
                if !option.id.contains('/') {
                    option.id = format!("{pid}/{}", option.id);
                }
            }
        }
        if out
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
        {
            continue;
        }
        out.push(option);
    }
    out
}

pub async fn update_profile_runtime_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(settings): Json<ProfileRuntimeSettings>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，运行设置写入口在加锁/写库/写盘之前拒止。
    guard_omp_config_entry(agent)?;
    // Y4: agent 切换锁提前到临界区入口，覆盖「校验 → 写库 → 活跃卡落盘」
    // 全程；下方活跃卡同步复用此锁，绝不在持锁期间重复获取同一把锁
    // （临界区内无其他 `agent_switch_lock` 获取点，已审计）。
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;
    // Stage-028 S2: `enabledModels` is only meaningful for form-owned
    // platforms on ApiKey cards — Claude (four-slot mapping) and official-auth
    // cards strip it before validation/persist (no meaningless snapshot).
    // The write stays pure-config: `encrypted_payload` is never read or
    // decrypted here (AT2 red line; 035 S2 exception: Antigravity cards
    // read-only decrypt their zero-token pointer payload solely to locate the
    // card's own account home — the payload is never rewritten).
    let mut settings = settings;
    // D3 (C158): Codex mutual exclusion. Official cards never persist the
    // per-model thinking / compact maps; API cards that set a global default
    // thinking level drop per-model levels (the global value wins).
    if agent == AgentKind::Codex {
        if row.summary.auth_kind != AuthKind::ApiKey {
            settings.model_thinking_levels.clear();
            settings.model_compact_overrides.clear();
        } else if settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .is_some_and(|level| !level.is_empty())
            && !settings.model_thinking_levels.is_empty()
        {
            settings.model_thinking_levels.clear();
        }
    }
    if !supports_enabled_models_sync(agent) || row.summary.auth_kind != AuthKind::ApiKey {
        settings.enabled_models = None;
    }
    // R4/Y1: 表单管辖平台的 ApiKey 卡，主模型缺席 `enabledModels` 时自动
    // 补齐进列表尾部（不区分大小写匹配 id）；补齐后仍为空列表（`Some([])`
    // 且无主模型）直接 400，绝不落一个空启用列表。
    if row.summary.auth_kind == AuthKind::ApiKey && supports_enabled_models_sync(agent) {
        if let Some(list) = settings.enabled_models.as_mut() {
            if let Some(dm) = settings
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !list.iter().any(|m| m.id.eq_ignore_ascii_case(dm)) {
                    list.push(RuntimeModelOption {
                        id: dm.to_string(),
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    });
                }
            }
            if list.is_empty() {
                return Err(ApiError::bad_request("请至少保留一个启用模型"));
            }
        }
    }
    let pi_subagents_installed = (agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
    let capabilities = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        pi_subagents_installed,
        &state.config.data_dir,
        &state.config.user_home,
    );
    // D3 (C158): validate against the card's actual candidate catalog
    // (`enabledModels` + shared read-only resolution chain), deduped by id.
    let mut candidate_models: Vec<RuntimeModelOption> = Vec::new();
    if let Some(list) = settings.enabled_models.as_ref() {
        for model in list {
            if !candidate_models
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&model.id))
            {
                candidate_models.push(model.clone());
            }
        }
    }
    for model in resolve_profile_available_models_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        &row,
    )? {
        if !candidate_models
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&model.id))
        {
            candidate_models.push(model);
        }
    }
    validate_runtime_settings_with_models(agent, &capabilities, &candidate_models, &settings)?;
    // 089 整改 / C182：PUT 先走既有校验（非法值照旧 400），通过后再按 TOML
    // 静态 support="no"（pi_subagents_installed=None）裁剪不支持字段落库清存量。
    let storage_caps = runtime_capabilities_for_paths(
        agent,
        Some(row.summary.auth_kind),
        None,
        &state.config.data_dir,
        &state.config.user_home,
    );
    strip_unsupported_runtime_settings(&mut settings, &storage_caps);

    // Pure-config write: only `runtime_settings_json` (+ `updated_at`) changes;
    // `encrypted_payload` is never read, decrypted, or rewritten here (AT2).
    // ApiKey 卡同时同步普通列 `profiles.model`（单源双向同步）；官方鉴权卡不动 model 列。
    // R1: 支持 ApiKey 卡永远 `Some`——空配置也落 `{}` 而非 NULL，惰性回填门
    // （`runtime_settings.is_none()`）自然短路，清空不再被旧 payload 复活；
    // 官方鉴权卡保持旧语义（非空才落盘）。
    let stored =
        if row.summary.auth_kind == AuthKind::ApiKey && supports_runtime_settings_agent(agent) {
            Some(settings.clone())
        } else {
            (!settings.is_empty()).then_some(settings.clone())
        };
    let updated_at = Utc::now().to_rfc3339();
    let sync_model = (row.summary.auth_kind == AuthKind::ApiKey
        && storage_caps.supports_default_model)
        .then_some(settings.default_model.as_deref());
    let updated = state.db.update_runtime_settings_and_model(
        &id,
        stored.as_ref(),
        sync_model,
        &updated_at,
    )?;
    if !updated {
        return Err(ApiError::not_found(format!("profile {id} not found")));
    }

    // Live-apply to the host config when this profile is the active default.
    // Secret-free context: built from the summary only, no payload decryption.
    // Y4: 复用函数入口持有的 agent 切换锁，不再重复获取。
    if agent == AgentKind::Antigravity {
        // 035 S2：Antigravity 运行配置直接落盘到该卡自身账号目录 —— 解密
        // 零 token 指针 payload 后 `resolve_account_home`（旧版卡 400），
        // 无论该卡是否 is_active_default 都不走 "激活 → 宿主 user_home"
        // 通道，绝不写错到宿主机或其他账号。
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        let (target_home, _is_host_default) = resolve_account_home(&payload, &user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let apply_settings = settings.clone();
        let mut ctx = runtime_context_from_summary(agent, &row.summary);
        ctx.agy_model_labels = build_agy_model_labels(
            &state.config.data_dir,
            &user_home,
            Some(&row.summary.id),
            row.summary.cached_models.as_deref(),
        );
        tokio::task::spawn_blocking(move || {
            crate::providers::antigravity::apply_runtime_settings_to_account_home_with(
                &target_home,
                &apply_settings,
                &ctx,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    } else if matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) && row.summary.auth_kind != AuthKind::ApiKey
    {
        // 062 S4：D-017 五平台运行配置直写统一 —— Claude/Codex/Kimi/Grok
        // 零拷贝卡解密零 token 指针 payload 定位该卡绑定账号目录，命中
        // `PANEL_ACCOUNT_DIR` 时无论 is_active_default 与否直接写 target_dir
        // （独立副号改运行配置不再依赖 is_active_default，绝不写错到宿主
        // 或其他账号）；旧快照卡（无目录指针）与 ApiKey 卡保持既有活跃卡
        // 落盘通道零回归。Codex 的 `default_codex_home` 语义：宿主默认卡传
        // 目录自身（精准结束同 CODE_HOME 旧 managed-daemon），独立副号传空
        // 路径（绝不误杀宿主机默认 daemon）。
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        match resolve_account_dir(agent, &payload, &user_home) {
            Some(Ok((target_dir, is_host_default))) => {
                let apply_settings = settings.clone();
                let ctx = runtime_context_from_summary(agent, &row.summary);
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    // Codex 的 `default_codex_home` 语义（闭包内借用已移动的
                    // 自有 target_dir）：宿主默认卡传目录自身，独立副号传空
                    // 路径（绝不误杀宿主机默认 managed-daemon）。
                    let default_codex_home: &FsPath = if is_host_default {
                        &target_dir
                    } else {
                        FsPath::new("")
                    };
                    match agent {
                        AgentKind::Kimi => {
                            crate::providers::kimi::apply_kimi_runtime_settings(
                                &target_dir,
                                &apply_settings,
                            )?;
                        }
                        AgentKind::Claude => {
                            crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                                &target_dir.join("settings.json"),
                                &apply_settings,
                                &ctx,
                            )?;
                        }
                        AgentKind::Codex => {
                            crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                                &target_dir,
                                &apply_settings,
                                &ctx,
                                default_codex_home,
                            )?;
                        }
                        AgentKind::Grok => {
                            crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir(
                                &target_dir,
                                &apply_settings,
                            )?;
                        }
                        _ => {}
                    }
                    Ok(())
                })
                .await
                .map_err(|e| {
                    ApiError::internal(format!("apply runtime settings task failed: {e}"))
                })??;
            }
            // 旧快照卡（resolve_account_dir 返回 None）：保持既有活跃卡落盘通道。
            _ => {
                if row.summary.is_active_default {
                    let ctx = runtime_context_from_summary(agent, &row.summary);
                    let apply_settings = settings.clone();
                    tokio::task::spawn_blocking(move || {
                        provider_for(agent).apply_runtime_settings_only(
                            &user_home,
                            &apply_settings,
                            &ctx,
                        )
                    })
                    .await
                    .map_err(|e| {
                        ApiError::internal(format!("apply runtime settings task failed: {e}"))
                    })??;
                }
            }
        }
    } else if uses_shared_api_replica(agent, row.summary.auth_kind) && row.summary.is_active_default
    {
        // D-021：活跃 ApiKey 卡的运行配置直接写单一共享 API 副本目录
        // `<data_dir>/accounts/<agent>/account-api/`（先确保 D-017 骨架再写），
        // 绝不写宿主默认目录（字节与 mtime 零触碰）。Codex 的
        // `default_codex_home` 传空路径，绝不误杀宿主默认 managed-daemon。
        let api_dir = state.config.agent_api_shared_dir(agent);
        let user_home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();
        let ctx = runtime_context_from_summary(agent, &row.summary);
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
            crate::account_dirs::ensure_account_dir_skeleton(
                agent, &api_dir, &user_home, &data_dir,
            )?;
            match agent {
                AgentKind::Kimi => {
                    crate::providers::kimi::apply_kimi_runtime_settings(&api_dir, &apply_settings)?;
                }
                AgentKind::Claude => {
                    crate::providers::claude::ClaudeProvider::apply_runtime_settings_to_file(
                        &api_dir.join("settings.json"),
                        &apply_settings,
                        &ctx,
                    )?;
                }
                AgentKind::Codex => {
                    crate::providers::codex::CodexProvider::apply_runtime_settings_to_dir(
                        &api_dir,
                        &apply_settings,
                        &ctx,
                        FsPath::new(""),
                    )?;
                }
                AgentKind::Grok => {
                    crate::providers::grok::GrokProvider::apply_runtime_settings_to_dir(
                        &api_dir,
                        &apply_settings,
                    )?;
                }
                _ => {}
            }
            Ok(())
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    } else if row.summary.is_active_default {
        let mut ctx = runtime_context_from_summary(agent, &row.summary);
        ctx.pi_subagents_installed = (agent == AgentKind::Pi)
            .then(|| crate::providers::pi::detect_pi_subagents_extension(&state.config.user_home));
        let user_home = state.config.user_home.clone();
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            provider_for(agent).apply_runtime_settings_only(&user_home, &apply_settings, &ctx)
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    }

    let mut refreshed = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：运行配置回卡前补运行态派生标注。
    annotate_pi_live_status_one(&state, &mut refreshed);
    annotate_host_default_metadata_one(&state, &mut refreshed);
    // I-029: runtime settings write path succeeded -> refresh the snapshot.
    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(refreshed))
}

/// Response for `POST /profiles/{id}/runtime-settings/refresh-models`:
/// merged model options plus where they came from; upstream failures degrade
/// to the locally-known candidates with a clear `warning` (never a 500).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshRuntimeModelsResponse {
    pub models: Vec<RuntimeModelOption>,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_fallback: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_at: Option<String>,
}

/// Dedupe-merge upstream model options into the card-configured ones
/// (card metadata wins; only new ids are appended; never returns secrets).
fn merge_runtime_model_options(
    options: &mut Vec<RuntimeModelOption>,
    upstream: Vec<RuntimeModelOption>,
) {
    for option in upstream {
        if options
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
        {
            continue;
        }
        options.push(option);
    }
}

fn runtime_options_from_details(details: &[FetchedModelDetail]) -> Vec<RuntimeModelOption> {
    details
        .iter()
        .map(|d| RuntimeModelOption {
            id: d.id.clone(),
            name: d.name.clone(),
            context_window: d.context_window,
            reasoning_levels: d.reasoning_levels.clone(),
        })
        .collect()
}

/// Parse `~/.codex/models_cache.json` (Codex CLI model cache) into runtime
/// model options: `models[]` entries keyed by `slug`/`id`, with
/// `display_name`, `context_window` and `supported_reasoning_levels`
/// (both plain strings and `{"effort": ...}` objects) normalized onto the
/// canonical Codex effort whitelist. Missing/empty file yields an empty vec;
/// callers fall back to `official_runtime_model_options`.
fn codex_models_from_cache(user_home: &FsPath) -> Vec<RuntimeModelOption> {
    codex_models_from_cache_in(&user_home.join(".codex"))
}

/// D2.3: read `<codex_dir>/models_cache.json`. The caller decides which
/// directory is authoritative (card account dir first, host `~/.codex` next).
fn codex_models_from_cache_in(codex_dir: &FsPath) -> Vec<RuntimeModelOption> {
    let path = codex_dir.join("models_cache.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(items) = val.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = ["slug", "id"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))
            .and_then(trimmed)
        else {
            continue;
        };
        if options
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let name = obj
            .get("display_name")
            .and_then(Value::as_str)
            .and_then(trimmed);
        let context_window = obj.get("context_window").and_then(Value::as_u64);
        let reasoning_levels = obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|level| {
                        level
                            .get("effort")
                            .and_then(Value::as_str)
                            .or_else(|| level.as_str())
                    })
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| CODEX_RUNTIME_EFFORT_LEVELS.contains(&s.as_str()))
                    .collect::<Vec<String>>()
            })
            .filter(|levels| !levels.is_empty());
        options.push(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        });
    }
    options
}

/// D2.3: Codex official cards prefer their own account-dir
/// `<target_dir>/models_cache.json`; only when that misses does the host
/// `~/.codex/models_cache.json` fallback apply. Decryption / pointer
/// resolution failures degrade to the host source (never an error).
fn codex_models_from_cache_for_row(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
        if let Some(Ok((account_dir, _is_host_default))) =
            resolve_account_dir(AgentKind::Codex, &payload, user_home)
        {
            let models = codex_models_from_cache_in(&account_dir);
            if !models.is_empty() {
                return models;
            }
        }
    }
    codex_models_from_cache(user_home)
}

/// 077 I-108：Claude 官方 OAuth 卡本地真源模型目录解析（纯本地只读、零
/// 网络）。原版 Claude Code 登录后会在 `<claude_dir>/cache/model-catalog/`
/// 落盘 `*-cc.json`（跳过 `*.badges.json`）；按 JSON 内 `fetchedAt` 降序
/// （缺省以文件修改时间/文件名兑底）选最新有效 catalog，优先
/// `section == "main"` 条目（全无 main 回落全部），顺序去重（忽略大小写）
/// 提取 id/name/runtime.max_input_tokens/runtime.effort_levels（按
/// `CLAUDE_EFFORT_LEVELS` 白名单小写过滤，非空才填）。缺目录/坏 JSON/
/// 无有效 catalog 返回空 Vec，由调用方回落既有链。
fn claude_models_from_cache(claude_dir: &FsPath) -> Vec<RuntimeModelOption> {
    let dir = claude_dir.join("cache").join("model-catalog");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(i64, u64, String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // 仅收 `-cc.json` 结尾且非 `.badges.json` 的普通文件。
        if !name.ends_with("-cc.json") || name.ends_with(".badges.json") {
            continue;
        }
        let fetched_at = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|val| val.get("fetchedAt").and_then(Value::as_i64))
            .unwrap_or(0);
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        candidates.push((fetched_at, mtime, name.to_string(), path));
    }
    // fetchedAt 降序，缺省以 mtime/文件名兑底；坏 JSON/无 models 数组的
    // 非有效 catalog 逐个跳过。
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    for (_, _, _, path) in candidates {
        let Some(val) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        let Some(models) = val
            .pointer("/catalog/config/models")
            .and_then(Value::as_array)
        else {
            continue;
        };
        return claude_runtime_options_from_catalog_models(models);
    }
    Vec::new()
}

/// 从 catalog `models[]` 条目提取运行模型选项：优先 `section == "main"`
/// （全无 main 回落全部条目），按顺序去重（忽略大小写）；无 effort 白名单
/// 命中时不填档位（None 让前端回落平台全集）。
fn claude_runtime_options_from_catalog_models(models: &[Value]) -> Vec<RuntimeModelOption> {
    let main_models: Vec<&Value> = models
        .iter()
        .filter(|m| m.get("section").and_then(Value::as_str) == Some("main"))
        .collect();
    let source: Vec<&Value> = if main_models.is_empty() {
        models.iter().collect()
    } else {
        main_models
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    for model in source {
        let Some(obj) = model.as_object() else {
            continue;
        };
        let Some(id) = obj.get("id").and_then(Value::as_str).and_then(trimmed) else {
            continue;
        };
        if options
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let reasoning_levels = obj
            .get("runtime")
            .and_then(|rt| rt.get("effort_levels"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|level| level.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| {
                        crate::providers::claude::CLAUDE_EFFORT_LEVELS.contains(&s.as_str())
                    })
                    .collect::<Vec<String>>()
            })
            .filter(|levels| !levels.is_empty());
        options.push(RuntimeModelOption {
            id,
            name: obj.get("name").and_then(Value::as_str).and_then(trimmed),
            context_window: obj
                .get("runtime")
                .and_then(|rt| rt.get("max_input_tokens"))
                .and_then(Value::as_u64),
            reasoning_levels,
        });
    }
    options
}

/// 077 I-108：带卡解析版——零拷贝 Claude 副号优先读自身绑定账号目录的
/// `<account_dir>/cache/model-catalog/`；未命中（旧快照卡/目录缺失/无有效
/// catalog）回落宿主 `<user_home>/.claude/cache/model-catalog/`。零写入、
/// 零网络、凭据零触碰；解密失败亦回落宿主，绝不报错。
fn claude_models_from_cache_for_row(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
        if let Some(Ok((account_dir, _is_host_default))) =
            resolve_account_dir(AgentKind::Claude, &payload, user_home)
        {
            let models = claude_models_from_cache(&account_dir);
            if !models.is_empty() {
                return models;
            }
        }
    }
    claude_models_from_cache(&user_home.join(".claude"))
}

/// Collect model options declared in the host Pi/OMP `models.json`
/// (`providers.<id>.models[]`, id/name/contextWindow only — no keys/URLs).
fn pi_host_file_models(user_home: &FsPath, agent: AgentKind) -> Vec<RuntimeModelOption> {
    let dir = match agent {
        AgentKind::Pi => user_home.join(".pi").join("agent"),
        AgentKind::Omp => user_home.join(".omp").join("agent"),
        _ => return Vec::new(),
    };
    let Ok(bytes) = std::fs::read(dir.join("models.json")) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let providers = val.get("providers").and_then(Value::as_object);
    for provider in providers.into_iter().flat_map(|p| p.values()) {
        let models = provider.get("models").and_then(Value::as_array);
        for model in models.into_iter().flatten() {
            let Some(obj) = model.as_object() else {
                continue;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str).and_then(trimmed) else {
                continue;
            };
            if options
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&id))
            {
                continue;
            }
            options.push(RuntimeModelOption {
                id,
                name: obj.get("name").and_then(Value::as_str).and_then(trimmed),
                context_window: obj.get("contextWindow").and_then(Value::as_u64),
                reasoning_levels: None,
            });
        }
    }
    options
}

/// A plausible `pi --list-models` model-id column value: skips header
/// keywords, box-drawing rule lines, pure numbers and non-model-looking
/// tokens; otherwise returns the id verbatim.
fn cli_model_id_candidate(raw: &str) -> Option<String> {
    let id = raw.trim();
    if id.is_empty() {
        return None;
    }
    let lower = id.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "model" | "models" | "id" | "provider" | "name"
    ) || id.contains('─')
        || id.contains('━')
        || id.contains('┼')
        || id.parse::<u64>().is_ok()
        || !id.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-@:".contains(c))
    {
        return None;
    }
    Some(id.to_string())
}

/// Context-window token from a `pi --list-models` cell: whole millions
/// (`1M`), one-decimal millions (`1.0M`, formatter-rounded from 1048576),
/// whole thousands (`384K` / `128K`), one-decimal thousands (`262.1K` from
/// 262144), or a plain number. Parse failure → `None`.
fn parse_pi_window_token(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    if let Some(num) = lower.strip_suffix('m') {
        return num
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| (v * 1_000_000.0).round() as u64);
    }
    if let Some(num) = lower.strip_suffix('k') {
        return num
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| (v * 1_000.0).round() as u64);
    }
    raw.parse::<u64>().ok()
}

/// Parse `pi --list-models` stdout into `(provider, option)` rows. Two
/// recognized shapes:
///
/// 1. 6-column table with header `provider  model  context  max-out  thinking  images`
///    (lowercase, ≥2-space separated): `col0=provider`, `col1=model`,
///    `col2=context` (K/M abbreviations or plain number). Warning lines
///    before the header are ignored entirely; `thinking == "yes"` does NOT
///    synthesize reasoning levels (the CLI table carries no ladder — the
///    local catalog chain fills those).
/// 2. legacy single-column table (no `provider` header): first column is the
///    model id, first later pure-numeric column is the context window.
///
/// Header/rule lines and non-model-looking rows are skipped; rows dedupe by
/// `(provider, id)` in six-column mode and by `id` in legacy mode.
pub(crate) fn parse_pi_cli_model_rows(stdout: &str) -> Vec<PiCliModelRow> {
    let six_col = stdout.lines().any(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        cols.len() >= 2
            && cols[0].eq_ignore_ascii_case("provider")
            && cols[1].eq_ignore_ascii_case("model")
    });

    let mut rows: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    if six_col {
        // Everything before the 6-column header is warning/CLI chatter and is
        // ignored entirely.
        let mut header_seen = false;
        for line in stdout.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 2
                && cols[0].eq_ignore_ascii_case("provider")
                && cols[1].eq_ignore_ascii_case("model")
            {
                header_seen = true;
                continue; // header line
            }
            if !header_seen || cols.len() < 2 {
                continue;
            }
            let provider = cols[0].trim();
            let Some(id) = cli_model_id_candidate(cols[1]) else {
                continue;
            };
            let key = (provider.to_ascii_lowercase(), id.to_ascii_lowercase());
            if rows.iter().any(|(p, o)| {
                (
                    p.as_deref().unwrap_or("").to_ascii_lowercase(),
                    o.id.to_ascii_lowercase(),
                ) == key
            }) {
                continue;
            }
            rows.push((
                Some(provider.to_string()),
                RuntimeModelOption {
                    id,
                    name: None,
                    context_window: cols.get(2).and_then(|c| parse_pi_window_token(c)),
                    reasoning_levels: None,
                },
            ));
        }
        return rows;
    }

    // Legacy single-column table: first column is the model id.
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(id) = cols.first().and_then(|c| cli_model_id_candidate(c)) else {
            continue;
        };
        if rows
            .iter()
            .any(|(_, existing)| existing.id.eq_ignore_ascii_case(&id))
        {
            continue;
        }
        let context_window = cols.iter().skip(1).find_map(|c| c.parse::<u64>().ok());
        rows.push((
            None,
            RuntimeModelOption {
                id,
                name: None,
                context_window,
                reasoning_levels: None,
            },
        ));
    }
    rows
}

/// Parse a `pi --list-models`-style table: first column is the model id,
/// any later purely-numeric column is the context window. Header/rule
/// lines and non-model-looking rows are skipped. Thin wrapper over
/// [`parse_pi_cli_model_rows`] (signature preserved for existing callers —
/// production code consumes the provider-tagged rows directly; this bare-id
/// projection is kept for the historical table tests).
#[cfg_attr(not(test), allow(dead_code))]
fn parse_cli_model_table(stdout: &str) -> Vec<RuntimeModelOption> {
    parse_pi_cli_model_rows(stdout)
        .into_iter()
        .map(|(_, option)| option)
        .collect()
}

/// Parse `omp models --json` stdout (`{"models":[{"provider","id","selector","name","contextWindow","thinking":[...]}]}`).
/// Supports empty `"models": []` (returns `Ok(Vec::new())`) and multi-API providers cleanly;
/// returns `Err` on malformed JSON or missing `"models"` array so callers fall back safely.
fn parse_omp_models_json(stdout: &str) -> anyhow::Result<Vec<PiCliModelRow>> {
    let val: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| anyhow::anyhow!("解析 `omp models --json` 输出失败: {e}"))?;
    let arr = val
        .get("models")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("`omp models --json` 缺少 models 数组"))?;

    let mut rows: Vec<PiCliModelRow> = Vec::new();
    for item in arr {
        let provider = item
            .get("provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let raw_id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.get("selector")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|sel| {
                        if let (Some(pid), Some((prefix, rest))) =
                            (provider.as_deref(), sel.split_once('/'))
                        {
                            if prefix.eq_ignore_ascii_case(pid) && !rest.trim().is_empty() {
                                return rest.trim().to_string();
                            }
                        }
                        sel.to_string()
                    })
            });
        let Some(id) = raw_id else {
            continue;
        };
        if rows.iter().any(|(existing_p, existing_o)| {
            existing_p.as_deref().map(str::to_ascii_lowercase)
                == provider.as_deref().map(str::to_ascii_lowercase)
                && existing_o.id.eq_ignore_ascii_case(&id)
        }) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context_window = item
            .get("contextWindow")
            .or_else(|| item.get("context_window"))
            .and_then(Value::as_u64);
        let reasoning_levels = if let Some(arr) = item.get("thinking").and_then(Value::as_array) {
            let levels: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            Some(levels)
        } else if item.get("reasoning").and_then(Value::as_bool) == Some(false) {
            Some(Vec::new())
        } else {
            None
        };
        rows.push((
            provider,
            RuntimeModelOption {
                id,
                name,
                context_window,
                reasoning_levels,
            },
        ));
    }
    Ok(rows)
}

async fn omp_cli_list_models_with_bin(
    binary: &str,
    user_home: &FsPath,
) -> anyhow::Result<Vec<PiCliModelRow>> {
    let mut cmd = tokio::process::Command::new(binary);
    cmd.args(["models", "--json"])
        .env("HOME", user_home)
        .stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（5s）"))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    parse_omp_models_json(&String::from_utf8_lossy(&output.stdout))
}

/// Best-effort CLI model list probe with a hard 5s timeout:
/// - `AgentKind::Omp`: `omp models --json` (JSON stdout, `{"models":[...]}`)
/// - `AgentKind::Pi`: `pi --list-models` (tabular stdout)
async fn pi_cli_list_models(
    agent: AgentKind,
    user_home: &FsPath,
) -> anyhow::Result<Vec<PiCliModelRow>> {
    if agent == AgentKind::Omp {
        return omp_cli_list_models_with_bin(agent.default_binary(), user_home).await;
    }
    // Hold the Child handle: drain stdout/stderr concurrently (spawned
    // reader tasks owned by this future) and, on the 5s deadline, explicitly
    // kill + wait so a hung `pi` never survives as an orphan. Dropping a
    // `cmd.output()` future alone would detach the child instead.
    let mut child = tokio::process::Command::new(agent.default_binary())
        .arg("--list-models")
        .env("HOME", user_home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    let mut stdout_pipe = child.stdout.take();
    let stdout_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf).await;
        }
        buf
    });
    let status = match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(anyhow::anyhow!("执行失败: {e}"));
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(anyhow::anyhow!("超时（5s）"));
        }
    };
    if !status.success() {
        anyhow::bail!("退出码 {:?}", status.code());
    }
    let stdout = stdout_task.await.unwrap_or_default();
    let _ = stderr_task.await;
    Ok(parse_pi_cli_model_rows(&String::from_utf8_lossy(&stdout)))
}

/// Host-config model ids for Claude / OpenCode / Grok (merge candidates on
/// top of the official builtin list; ids only, no secrets):
/// Claude `~/.claude/settings.json` (`model` + `modelSettings` keys),
/// OpenCode `~/.config/opencode/opencode.json` (`model` + `provider.*.models`),
/// R1-3: extract ordered, case-insensitively deduped OpenCode variant names
/// from a model JSON object (`variants` map/array, else `reasoningLevels` array).
fn opencode_extract_variants(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    if let Some(raw_variants) = obj.get("variants") {
        let mut out: Vec<String> = Vec::new();
        match raw_variants {
            Value::Object(map) => {
                for key in map.keys() {
                    if let Some(cleaned) = trimmed(key) {
                        if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                            out.push(cleaned);
                        }
                    }
                }
                return Some(out);
            }
            Value::Array(arr) => {
                for item in arr {
                    if let Some(cleaned) = item.as_str().and_then(trimmed) {
                        if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                            out.push(cleaned);
                        }
                    }
                }
                return Some(out);
            }
            _ => {}
        }
    }
    for key in ["reasoningLevels", "reasoning_levels"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            let mut out: Vec<String> = Vec::new();
            for item in arr {
                if let Some(cleaned) = item.as_str().and_then(trimmed) {
                    if !out.iter().any(|v| v.eq_ignore_ascii_case(&cleaned)) {
                        out.push(cleaned);
                    }
                }
            }
            return Some(out);
        }
    }
    None
}

/// STAGE-089 S1 / AT2: shared OpenCode local `opencode.json(c)` declaration
/// parser. Each entry keeps its provider id (`None` for the root `model`
/// field) so live `opencode models` rows can be enriched without ever
/// adding or removing entries. `host_config_models` upserts the bare ids to
/// preserve the original Claude/OpenCode/Grok merge contract.
fn opencode_host_model_declarations(
    user_home: &FsPath,
) -> Vec<(Option<String>, RuntimeModelOption)> {
    let mut declarations: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    let dir = crate::providers::opencode::resolve_config_dir(user_home);
    for file in ["opencode.json", "opencode.jsonc"] {
        let Ok(raw) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        let cleaned = crate::providers::opencode::strip_json_comments(&raw);
        let Ok(val) = serde_json::from_str::<Value>(&cleaned) else {
            continue;
        };
        if let Some(model) = val.get("model").and_then(Value::as_str) {
            // `model` is provider-qualified ("zhipu/glm-5" or
            // "zhipu/glm-5#deep"); the bare id is the selectable option.
            let base = model.split_once('#').map(|(m, _)| m).unwrap_or(model);
            let bare = base.rsplit_once('/').map(|(_, name)| name).unwrap_or(base);
            if let Some(id) = trimmed(bare) {
                declarations.push((
                    None,
                    RuntimeModelOption {
                        id,
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    },
                ));
            }
        }
        for key in ["provider", "providers"] {
            let providers = val.get(key).and_then(Value::as_object);
            for (pid, provider) in providers.into_iter().flat_map(|p| p.iter()) {
                let models = provider.get("models").and_then(Value::as_object);
                for (model_key, model_val) in models.into_iter().flatten() {
                    let Some(id) = trimmed(model_key) else {
                        continue;
                    };
                    let obj = model_val.as_object();
                    let name = obj
                        .and_then(|m| m.get("name"))
                        .and_then(Value::as_str)
                        .and_then(trimmed);
                    let context_window = obj
                        .and_then(|m| m.get("limit"))
                        .and_then(|l| l.get("context"))
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            obj.and_then(|m| m.get("contextWindow"))
                                .and_then(Value::as_u64)
                        });
                    let variants = obj.and_then(opencode_extract_variants);
                    declarations.push((
                        Some(pid.clone()),
                        RuntimeModelOption {
                            id,
                            name,
                            context_window,
                            reasoning_levels: variants,
                        },
                    ));
                }
            }
        }
    }
    declarations
}

/// STAGE-089 S1 / AT2: fill missing live-model `reasoning_levels` from the
/// local OpenCode config without adding or deleting any live entry and
/// without rewriting live ids. Matching is provider-aware: exact qualified
/// (`fixture/demo`) or bare equality first, then a same-provider bare
/// fallback (`fixture/demo` live ↔ `demo` declared by `fixture`).
fn enrich_opencode_live_models_with_host_variants(
    user_home: &FsPath,
    models: &mut [RuntimeModelOption],
) {
    if models.iter().all(|m| m.reasoning_levels.is_some()) {
        return;
    }
    let declarations = opencode_host_model_declarations(user_home);
    if declarations.is_empty() {
        return;
    }
    for live in models.iter_mut() {
        if live.reasoning_levels.is_some() {
            continue;
        }
        let live_id = live.id.trim();
        if live_id.is_empty() {
            continue;
        }
        let exact = declarations.iter().find(|(decl_pid, decl)| {
            decl_pid
                .as_deref()
                .is_some_and(|pid| format!("{pid}/{}", decl.id).eq_ignore_ascii_case(live_id))
                || decl.id.eq_ignore_ascii_case(live_id)
        });
        let matched = exact.or_else(|| {
            let (live_pid, live_bare) = live_id.split_once('/')?;
            declarations.iter().find(|(decl_pid, decl)| {
                decl.id.eq_ignore_ascii_case(live_bare)
                    && decl_pid
                        .as_deref()
                        .is_none_or(|pid| pid.eq_ignore_ascii_case(live_pid))
            })
        });
        if let Some((_, decl)) = matched {
            if let Some(levels) = decl.reasoning_levels.clone() {
                live.reasoning_levels = Some(levels);
            }
        }
    }
}

/// Grok `~/.grok/config.toml` (`model` + `subagents.models.explore`).
fn host_config_models(user_home: &FsPath, agent: AgentKind) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let upsert_option = |options: &mut Vec<RuntimeModelOption>,
                         raw_id: &str,
                         name: Option<String>,
                         context_window: Option<u64>,
                         reasoning_levels: Option<Vec<String>>| {
        let Some(id) = trimmed(raw_id) else {
            return;
        };
        if let Some(existing) = options
            .iter_mut()
            .find(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            if existing.name.is_none() && name.is_some() {
                existing.name = name;
            }
            if existing.context_window.is_none() && context_window.is_some() {
                existing.context_window = context_window;
            }
            if existing.reasoning_levels.is_none() && reasoning_levels.is_some() {
                existing.reasoning_levels = reasoning_levels;
            }
            return;
        }
        options.push(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        });
    };
    let push_id = |options: &mut Vec<RuntimeModelOption>, raw: &str| {
        upsert_option(options, raw, None, None, None);
    };
    match agent {
        AgentKind::Claude => {
            let path = user_home.join(".claude").join("settings.json");
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(model) = val.get("model").and_then(Value::as_str) {
                        push_id(&mut options, model);
                    }
                    if let Some(settings) = val.get("modelSettings").and_then(Value::as_object) {
                        for key in settings.keys() {
                            push_id(&mut options, key);
                        }
                    }
                }
            }
        }
        AgentKind::Opencode => {
            for (_, option) in opencode_host_model_declarations(user_home) {
                upsert_option(
                    &mut options,
                    &option.id,
                    option.name,
                    option.context_window,
                    option.reasoning_levels,
                );
            }
        }
        AgentKind::Grok => {
            let path = user_home.join(".grok").join("config.toml");
            if let Ok(doc) = std::fs::read_to_string(&path).and_then(|s| {
                s.parse::<toml_edit::DocumentMut>()
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.message()))
            }) {
                if let Some(model) = doc.get("model").and_then(|v| v.as_str()) {
                    push_id(&mut options, model);
                }
                if let Some(explore) = doc
                    .get("subagents")
                    .and_then(|s| s.get("models"))
                    .and_then(|m| m.get("explore"))
                    .and_then(|e| e.as_str())
                {
                    push_id(&mut options, explore);
                }
            }
        }
        _ => {}
    }
    options
}

/// 035 S2 测试隔离：此环境变量存在时，`agy models` 探测改用它指定的二进制
/// （指向临时 mock 脚本）；生产环境未设置 → PATH 上的原版 `agy`。保证单测
/// 永不真实拉起原版 agy / 真实网络。
const AGY_MODELS_BIN_ENV: &str = "AGENT_PANEL_AGY_MODELS_BIN";
/// D2.3 test/product override for the `opencode models` binary. When set and
/// non-empty it replaces argv[0] of the TOML `live_command`; arguments stay
/// exactly as declared (never `sh -c`).
const OPENCODE_MODELS_BIN_ENV: &str = "AGENT_PANEL_OPENCODE_MODELS_BIN";
#[cfg(test)]
pub(crate) static AGY_MODELS_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(test)]
pub(crate) static OPENCODE_MODELS_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
const AGY_DISK_CACHE_FILE: &str = "agy-models-cache.json";
const AGY_CACHE_TTL_SECS: i64 = 24 * 60 * 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyModelsDiskCache {
    pub cached_at: String,
    pub models: Vec<RuntimeModelOption>,
}

#[derive(Debug, Clone)]
struct AgyMemCacheEntry {
    cached_at: String,
    models: Vec<RuntimeModelOption>,
}

/// 039 S1 / I-135：Antigravity 基座模型进程内缓存（`profile_id` → 最近一次
/// `agy models` 非空聚合列表及时间戳）。
static AGY_MODELS_CACHE: OnceLock<RwLock<HashMap<String, AgyMemCacheEntry>>> = OnceLock::new();
#[cfg_attr(test, allow(dead_code))]
static AGY_STARTUP_REFRESH_RUNNING: AtomicBool = AtomicBool::new(false);

fn agy_models_cache() -> &'static RwLock<HashMap<String, AgyMemCacheEntry>> {
    AGY_MODELS_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 写入该卡最近一次非空 `agy models` 聚合结果（锁中毒静默跳过，不影响主流程）。
fn agy_models_cache_write(profile_id: &str, models: &[RuntimeModelOption]) {
    if let Ok(mut cache) = agy_models_cache().write() {
        cache.insert(
            profile_id.to_string(),
            AgyMemCacheEntry {
                cached_at: Utc::now().to_rfc3339(),
                models: models.to_vec(),
            },
        );
    }
}

/// 零网络读取该卡缓存；未命中（或锁中毒）返回空 Vec，由调用方回落兑底列表。
fn agy_models_cache_read(profile_id: &str) -> Vec<RuntimeModelOption> {
    agy_models_cache()
        .read()
        .ok()
        .and_then(|cache| cache.get(profile_id).map(|e| e.models.clone()))
        .unwrap_or_default()
}

fn agy_models_cache_read_entry(profile_id: &str) -> Option<(String, Vec<RuntimeModelOption>)> {
    agy_models_cache().read().ok().and_then(|cache| {
        cache
            .get(profile_id)
            .filter(|e| !e.models.is_empty())
            .map(|e| (e.cached_at.clone(), e.models.clone()))
    })
}

pub fn agy_disk_cache_path(data_dir: &FsPath) -> PathBuf {
    data_dir.join(AGY_DISK_CACHE_FILE)
}

pub fn agy_disk_cache_read(data_dir: &FsPath) -> Option<AgyModelsDiskCache> {
    let bytes = std::fs::read(agy_disk_cache_path(data_dir)).ok()?;
    let parsed: AgyModelsDiskCache = serde_json::from_slice(&bytes).ok()?;
    (!parsed.models.is_empty()).then_some(parsed)
}

pub fn agy_disk_cache_write(
    data_dir: &FsPath,
    models: &[RuntimeModelOption],
) -> anyhow::Result<String> {
    if models.is_empty() {
        anyhow::bail!("cannot write empty agy models disk cache");
    }
    let cached_at = Utc::now().to_rfc3339();
    let payload = AgyModelsDiskCache {
        cached_at: cached_at.clone(),
        models: models.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    backup::atomic_write_file(&agy_disk_cache_path(data_dir), &bytes, false)?;
    Ok(cached_at)
}

pub fn agy_cache_is_stale(cached_at: Option<&str>) -> bool {
    let Some(raw) = cached_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) else {
        return true;
    };
    let age_secs = Utc::now()
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    age_secs >= AGY_CACHE_TTL_SECS
}

/// D3 (C158): build the `base/level -> official display label` map applied by
/// the agy write path. TOML `[models.fallback.*]` labels are the static base;
/// live sources overlay them in priority order: per-profile memory cache ->
/// shared disk cache -> the profile's persisted `cached_models` snapshot.
fn build_agy_model_labels(
    data_dir: &FsPath,
    user_home: &FsPath,
    profile_id: Option<&str>,
    cached_models: Option<&[RuntimeModelOption]>,
) -> HashMap<String, String> {
    let mut labels: HashMap<String, String> = HashMap::new();
    if let Some(config) = load_agent_config_for_paths(AgentKind::Antigravity, data_dir, user_home) {
        for model in &config.models.fallback {
            labels.insert(
                crate::providers::agy_label_lookup_key(&model.id, None),
                model.display.clone(),
            );
            for (level, label) in &model.labels {
                labels.insert(
                    crate::providers::agy_label_lookup_key(&model.id, Some(level)),
                    label.clone(),
                );
            }
        }
    }

    let live_models: Vec<RuntimeModelOption> = profile_id
        .map(agy_models_cache_read)
        .filter(|models| !models.is_empty())
        .or_else(|| {
            agy_disk_cache_read(data_dir)
                .map(|cache| cache.models)
                .filter(|models| !models.is_empty())
        })
        .or_else(|| {
            cached_models
                .filter(|models| !models.is_empty())
                .map(|models| models.to_vec())
        })
        .unwrap_or_default();

    for option in live_models {
        // S8a / I-204：Orchestrator 变体已在面板侧合成为单条规范项。内存/磁盘
        // 缓存的变体展示名（Neon/Carbon/Argon）或裸名 `Orchestrator` 绝不能
        // 覆盖 TOML/内建兜底表里 `agy models` 实际认的规范展示名
        // `Orchestrator (Carbon)`（决定 settings.json `model` 写入值）。
        if is_agy_orchestrator_model_id(&option.id) {
            continue;
        }
        let Some(base_name) = option
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        labels.insert(
            crate::providers::agy_label_lookup_key(&option.id, None),
            base_name.to_string(),
        );
        let Some(levels) = option.reasoning_levels.as_ref() else {
            continue;
        };
        for level in levels {
            let Some(title) = agy_label_title(level) else {
                continue;
            };
            let suffix = format!("({title})");
            let label = if base_name.ends_with(&suffix) {
                base_name.to_string()
            } else {
                format!("{base_name} ({title})")
            };
            labels.insert(
                crate::providers::agy_label_lookup_key(&option.id, Some(level)),
                label,
            );
        }
    }
    labels
}

/// D3: title-cased agy thinking level used inside official display labels.
fn agy_label_title(level: &str) -> Option<&'static str> {
    let canonical = AGY_RUNTIME_THINKING_LEVELS
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(level.trim()))?;
    Some(match *canonical {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "XHigh",
        "max" => "Max",
        _ => return None,
    })
}

/// Resolve Antigravity models with fallback & staleness metadata:
/// `(models, is_fallback, cached_at, is_stale)`.
/// Priority: per-profile memory cache -> `<data_dir>/agy-models-cache.json` ->
/// per-profile `cached_models_json` -> `official_runtime_model_options`.
pub fn resolve_agy_models_with_meta(
    data_dir: Option<&FsPath>,
    summary: &ProfileSummary,
    persisted: Option<Vec<RuntimeModelOption>>,
) -> (Vec<RuntimeModelOption>, bool, Option<String>, bool) {
    let disk_cache = data_dir.and_then(agy_disk_cache_read);
    if let Some((mem_ts, mem_models)) = agy_models_cache_read_entry(&summary.id) {
        let cached_at = Some(mem_ts);
        let is_stale = agy_cache_is_stale(cached_at.as_deref());
        // S8a / I-204：旧内存缓存里的 3 个 Orchestrator 变体读时归一。
        return (
            collapse_agy_orchestrator_options(mem_models),
            false,
            cached_at,
            is_stale,
        );
    }
    if let Some(disk) = disk_cache {
        let is_stale = agy_cache_is_stale(Some(&disk.cached_at));
        // S8a / I-204：升级前落盘的旧磁盘缓存自动归一，无残留 3 项。
        return (
            collapse_agy_orchestrator_options(disk.models),
            false,
            Some(disk.cached_at),
            is_stale,
        );
    }
    if let Some(models) = persisted.filter(|m| !m.is_empty()) {
        return (
            collapse_agy_orchestrator_options(models),
            false,
            None,
            true,
        );
    }
    (
        official_runtime_model_options(AgentKind::Antigravity),
        true,
        None,
        true,
    )
}

pub fn detect_stale_agy_model(
    configured_model: Option<&str>,
    available_models: &[RuntimeModelOption],
    is_fallback: bool,
) -> (Option<String>, Vec<String>) {
    let Some(model) = configured_model.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, Vec::new());
    };
    // S8a / I-204：历史已落盘的 Orchestrator 变体（`Orchestrator (Neon)` /
    // `gemini-pro-orchestrator-argon` 等）经归一后与规范项比较，绝不误报过时。
    let canonical_model = canonicalize_agy_model_id(model);
    let present = available_models.iter().any(|opt| {
        canonicalize_agy_model_id(&opt.id).eq_ignore_ascii_case(canonical_model)
            || opt
                .name
                .as_deref()
                .is_some_and(|name| canonicalize_agy_model_id(name).eq_ignore_ascii_case(canonical_model))
    });
    if present {
        return (None, Vec::new());
    }
    let suggested: Vec<String> = available_models
        .iter()
        .take(5)
        .map(|o| o.id.clone())
        .collect();
    let warning = if is_fallback {
        format!(
            "当前默认模型「{model}」不在当前兜底模型列表中，建议点击「读取可用模型」刷新或切换推荐模型"
        )
    } else {
        format!("当前默认模型「{model}」已不在实机可用模型列表中（可能已过时或下线），请切换以下推荐模型")
    };
    (Some(warning), suggested)
}

/// Check whether `model_id` is valid against any available Antigravity cache
/// (memory -> disk -> per-profile DB cache). If zero cache exists anywhere,
/// fail-open (`true`) so uncached installations never lose explicit models.
pub fn is_agy_model_valid_in_cache(
    data_dir: Option<&FsPath>,
    profile_id: &str,
    cached_models: Option<&[RuntimeModelOption]>,
    model_id: &str,
) -> bool {
    let canonical_id = canonicalize_agy_model_id(model_id);
    if canonical_id.is_empty() {
        return false;
    }
    // S8a / I-204：Orchestrator 变体 id / 展示名统一归一后比较，历史落盘的
    // `gemini-pro-orchestrator-neon` 等值不会被静默判为无效。
    let matches = |models: &[RuntimeModelOption]| {
        models.iter().any(|m| {
            canonicalize_agy_model_id(&m.id).eq_ignore_ascii_case(canonical_id)
                || m.name
                    .as_deref()
                    .is_some_and(|name| canonicalize_agy_model_id(name).eq_ignore_ascii_case(canonical_id))
        })
    };
    let mem = agy_models_cache_read(profile_id);
    if !mem.is_empty() {
        return matches(&mem);
    }
    if let Some(disk) = data_dir.and_then(agy_disk_cache_read) {
        return matches(&disk.models);
    }
    if let Some(persisted) = cached_models.filter(|m| !m.is_empty()) {
        return matches(persisted);
    }
    true
}

pub async fn refresh_agy_models_into_caches(
    state: AppState,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let profiles = state.db.list_profiles(Some(AgentKind::Antigravity))?;
    let mut target: Option<(PathBuf, bool)> = None;
    let mut ordered: Vec<&ProfileSummary> = profiles.iter().collect();
    ordered.sort_by_key(|p| !p.is_active_default);
    for summary in ordered {
        if let Ok(Some(row)) = state.db.get_profile(&summary.id) {
            if let Ok(payload) = decrypt_row_payload(&state, &row) {
                if let Ok(resolved) = resolve_account_home(&payload, &state.config.user_home) {
                    target = Some(resolved);
                    break;
                }
            }
        }
    }
    let (target_home, is_host_default) =
        target.unwrap_or_else(|| (state.config.user_home.clone(), true));

    let models = agy_cli_models(&target_home, is_host_default).await?;
    if models.is_empty() {
        anyhow::bail!("`agy models` returned no model rows");
    }
    agy_disk_cache_write(&state.config.data_dir, &models)?;
    for p in &profiles {
        agy_models_cache_write(&p.id, &models);
        let _ = state.db.set_profile_cached_models(&p.id, Some(&models));
    }
    refresh_rotate_snapshot_best_effort(&state);
    Ok(models)
}

#[cfg_attr(test, allow(dead_code))]
pub fn spawn_agy_models_startup_refresh(state: AppState) {
    if AGY_STARTUP_REFRESH_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            AGY_STARTUP_REFRESH_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    tokio::spawn(async move {
        let _guard = ResetGuard;
        let has_override = std::env::var_os(AGY_MODELS_BIN_ENV)
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_override && !crate::config::is_agent_cli_installed(AgentKind::Antigravity) {
            return;
        }
        if let Err(err) = refresh_agy_models_into_caches(state).await {
            tracing::warn!("I-135 background agy models refresh failed: {err}");
        }
    });
}

/// S8a / I-204：面板侧 Orchestrator 规范 id（3 个 agy 变体 Neon / Carbon /
/// Argon 合成后的唯一选项）。写入 `agy` 时仍使用其实际认的展示名
/// `Orchestrator (Carbon)`（由 TOML 兜底表 / `AGY_FALLBACK_MODEL_LABELS` 提供）。
const AGY_ORCHESTRATOR_CANONICAL_ID: &str = "gemini-pro-orchestrator";

/// 忽略大小写判断 `id` 是否属于 Orchestrator 家族：规范 id、任意
/// `gemini-pro-orchestrator-*` 变体 id，或展示名 `Orchestrator` /
/// `Orchestrator (...)`。仅做字符串判断，绝不联网。
fn is_agy_orchestrator_model_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == AGY_ORCHESTRATOR_CANONICAL_ID
        || lower.starts_with("gemini-pro-orchestrator-")
        || lower == "orchestrator"
        || lower.starts_with("orchestrator (")
}

/// S8a / I-204：把 Orchestrator 变体 id / 展示名归一为规范 id；其余 id 仅
/// 去除首尾空白后原样返回。
fn canonicalize_agy_model_id(id: &str) -> &str {
    if is_agy_orchestrator_model_id(id) {
        AGY_ORCHESTRATOR_CANONICAL_ID
    } else {
        id.trim()
    }
}

/// S8a / I-204：遍历列表，遇到首个 Orchestrator 项时在原位置插入单条规范项
/// `{ id: "gemini-pro-orchestrator", name: Some("Orchestrator"),
/// context_window: None, reasoning_levels: Some([]) }`，跳过后续重复变体；
/// 其余模型顺序与字段完全不变。幂等（对已归一列表再次调用结果不变）。
fn collapse_agy_orchestrator_options(options: Vec<RuntimeModelOption>) -> Vec<RuntimeModelOption> {
    let mut collapsed: Vec<RuntimeModelOption> = Vec::with_capacity(options.len());
    let mut inserted = false;
    for option in options {
        let is_orchestrator = is_agy_orchestrator_model_id(&option.id)
            || option
                .name
                .as_deref()
                .is_some_and(is_agy_orchestrator_model_id);
        if is_orchestrator {
            if inserted {
                continue;
            }
            inserted = true;
            collapsed.push(RuntimeModelOption {
                id: AGY_ORCHESTRATOR_CANONICAL_ID.to_string(),
                name: Some("Orchestrator".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            });
            continue;
        }
        collapsed.push(option);
    }
    collapsed
}

/// 解析 `agy models` stdout 为**基座模型聚合**列表（039 S1 / C015）：逐行取
/// `<slug>\t<Display Name>`（跳过空行、`Fetching available models` 提示行与
/// 无 `\t` 行）。`Display Name` 行尾形如 ` (<Effort>)` 且 `Effort` 忽略大小写
/// 命中 [`AGY_RUNTIME_THINKING_LEVELS`] 时：`effort` 取规范小写、`base_name`
/// 去尾并 `trim()`、`base_id` 在 slug 忽略大小写以 `-{effort}` 结尾时剥离该
/// 尾缀（否则保留 slug）；未命中（如 `Orchestrator (Neon)`）或无括号 →
/// `effort=None`、`base_id=slug`、`base_name=display_name`。按 `base_id`
/// 忽略大小写归并并保留首次出现顺序：已有基座补齐缺失 `name`、去重加入
/// `effort`；新基座 `reasoning_levels` 初始化为 `Some([effort])` 或显式
/// `Some([])`（无思考档位的模型**必须**是 `Some(vec![])` 而非 `None`：前端
/// `Array.isArray(declared) && declared.length===0` 据此显「无可用档位」，
/// `None` 会回落平台全集档位）。最终每个基座的 `reasoning_levels` 按阶梯序
/// `low→medium→high→xhigh→max` 排序。
fn parse_agy_models_table(stdout: &str) -> Vec<RuntimeModelOption> {
    let mut bases: Vec<RuntimeModelOption> = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains("Fetching available models") {
            continue;
        }
        let Some((id, name)) = trimmed.split_once('\t') else {
            continue;
        };
        let slug = id.trim();
        if slug.is_empty() {
            continue;
        }
        let display = name.trim();

        // 行尾 ` (<Effort>)` 且 Effort 命中思考档位阶梯 → 拆出基座与档位。
        let mut effort: Option<&str> = None;
        let mut base_name = display;
        if display.ends_with(')') {
            if let Some(open) = display.rfind('(') {
                let inner = display[open + 1..display.len() - 1].trim();
                if let Some(hit) = AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .find(|level| inner.eq_ignore_ascii_case(level))
                {
                    effort = Some(hit);
                    base_name = display[..open].trim();
                }
            }
        }
        // slug 忽略大小写以 `-{effort}` 结尾 → 剥离该尾缀得到干净基座 id。
        let base_id = match effort {
            Some(eff) => strip_case_insensitive_suffix(slug, eff).unwrap_or(slug),
            None => slug,
        };

        if let Some(existing) = bases
            .iter_mut()
            .find(|base| base.id.eq_ignore_ascii_case(base_id))
        {
            // 已有基座：补齐缺失 name；本次有 effort 则去重加入档位。
            if existing.name.is_none() && !base_name.is_empty() {
                existing.name = Some(base_name.to_string());
            }
            if let Some(eff) = effort {
                let levels = existing.reasoning_levels.get_or_insert_with(Vec::new);
                if !levels.iter().any(|level| level.eq_ignore_ascii_case(eff)) {
                    levels.push(eff.to_string());
                }
            }
            continue;
        }
        bases.push(RuntimeModelOption {
            id: base_id.to_string(),
            name: (!base_name.is_empty()).then(|| base_name.to_string()),
            context_window: None,
            reasoning_levels: Some(match effort {
                Some(eff) => vec![eff.to_string()],
                // 无思考档位的基座显式 `Some([])`，绝不 `None`。
                None => Vec::new(),
            }),
        });
    }
    // 每个基座的档位按固定阶梯序排序（low→medium→high→xhigh→max）。
    for base in &mut bases {
        if let Some(levels) = base.reasoning_levels.as_mut() {
            levels.sort_by_key(|level| {
                AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .position(|known| known.eq_ignore_ascii_case(level))
                    .unwrap_or(usize::MAX)
            });
        }
    }
    // S8a / I-204：3 个 Orchestrator 变体合成单条规范项（27 行样本 11 → 9 条）。
    collapse_agy_orchestrator_options(bases)
}

/// 忽略大小写剥离 `-{suffix}` 尾缀（须有前置 `-` 且剥离后非空），返回剥后前缀。
fn strip_case_insensitive_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    if value.len() > suffix.len() + 1 {
        let (head, tail) = value.split_at(value.len() - suffix.len());
        if tail.eq_ignore_ascii_case(suffix) && head.ends_with('-') {
            return Some(&head[..head.len() - 1]);
        }
    }
    None
}

/// D2.3: strip ANSI CSI escape sequences from CLI output before parsing.
fn strip_ansi_escape_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            // CSI: consume parameter/intermediate bytes up to the final byte.
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}

/// D2.3 / R1-3: parse `opencode models` stdout. Supports:
/// - full JSON (`[...]` / `{"models":[...]}`) or per-line JSON objects;
/// - verbose text blocks (`<provider/model>` followed by a `{ ... "variants": ... }` block);
/// - plain one-per-line `provider/model` (plus optional `#v1,v2` variant suffix).
/// ANSI colors are stripped first, banners skipped, and ids deduped case-insensitively.
fn parse_opencode_models_output(stdout: &str) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let upsert_option = |options: &mut Vec<RuntimeModelOption>, next: RuntimeModelOption| {
        if let Some(existing) = options
            .iter_mut()
            .find(|existing| existing.id.eq_ignore_ascii_case(&next.id))
        {
            if existing.name.is_none() && next.name.is_some() {
                existing.name = next.name;
            }
            if existing.context_window.is_none() && next.context_window.is_some() {
                existing.context_window = next.context_window;
            }
            if existing.reasoning_levels.is_none() && next.reasoning_levels.is_some() {
                existing.reasoning_levels = next.reasoning_levels;
            }
            return;
        }
        options.push(next);
    };
    let option_from_obj = |obj: &serde_json::Map<String, Value>| -> Option<RuntimeModelOption> {
        let id = ["id", "slug", "model"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))
            .and_then(trimmed)?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .and_then(trimmed);
        let context_window = obj
            .get("limit")
            .and_then(|l| l.get("context"))
            .and_then(Value::as_u64)
            .or_else(|| obj.get("contextWindow").and_then(Value::as_u64));
        let reasoning_levels = opencode_extract_variants(obj);
        Some(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        })
    };

    let stripped_all = strip_ansi_escape_codes(stdout);
    let doc_trimmed = stripped_all.trim();
    if doc_trimmed.starts_with('[') || doc_trimmed.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(doc_trimmed) {
            if let Some(arr) = parsed
                .as_array()
                .or_else(|| parsed.get("models").and_then(Value::as_array))
            {
                for item in arr {
                    if let Some(opt) = item.as_object().and_then(&option_from_obj) {
                        upsert_option(&mut options, opt);
                    }
                }
                if !options.is_empty() {
                    return options;
                }
            } else if let Some(obj) = parsed.as_object() {
                if let Some(opt) = option_from_obj(obj) {
                    upsert_option(&mut options, opt);
                    return options;
                }
            }
        }
    }

    let lines: Vec<&str> = stripped_all.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx].trim();
        idx += 1;
        if line.is_empty() {
            continue;
        }
        // Single-line JSON object `{...}` (JSONL shape).
        if line.starts_with('{') && line.ends_with('}') {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
                if let Some(opt) = option_from_obj(&obj) {
                    upsert_option(&mut options, opt);
                    continue;
                }
            }
        }
        // Verbose output: JSON metadata block attached to the last pushed model.
        if line.starts_with('{') {
            let mut depth = 0isize;
            let mut block = String::from(line);
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth -= 1;
                }
            }
            while depth > 0 && idx < lines.len() {
                let next_line = lines[idx];
                idx += 1;
                block.push('\n');
                block.push_str(next_line);
                for ch in next_line.chars() {
                    if ch == '{' {
                        depth += 1;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
            }
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&block) {
                if let Some(last) = options.last_mut() {
                    if last.name.is_none() {
                        last.name = obj.get("name").and_then(Value::as_str).and_then(trimmed);
                    }
                    if last.context_window.is_none() {
                        last.context_window = obj
                            .get("limit")
                            .and_then(|l| l.get("context"))
                            .and_then(Value::as_u64)
                            .or_else(|| obj.get("contextWindow").and_then(Value::as_u64));
                    }
                    if last.reasoning_levels.is_none() {
                        last.reasoning_levels = opencode_extract_variants(&obj);
                    }
                }
            }
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            continue;
        }
        // Multi-column rows are banners/headers unless one cell already looks
        // like a provider-qualified model id.
        let candidate = if line.split_whitespace().count() == 1 {
            line
        } else if let Some(token) = line.split_whitespace().find(|token| token.contains('/')) {
            token
        } else {
            continue;
        };
        if candidate.chars().any(char::is_whitespace)
            || !candidate.chars().any(|ch| ch.is_ascii_alphanumeric())
            || !candidate
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "/_.-:@#+,".contains(ch))
        {
            continue;
        }
        let (clean_id, inline_variants) = if let Some((id_part, variant_part)) =
            candidate.split_once('#')
        {
            let parsed_variants: Vec<String> = variant_part
                .split(',')
                .filter_map(trimmed)
                .collect();
            (
                id_part,
                (!parsed_variants.is_empty()).then_some(parsed_variants),
            )
        } else {
            (candidate, None)
        };
        if clean_id.is_empty() || clean_id.contains(',') {
            continue;
        }
        let header = clean_id.trim_end_matches(':').to_ascii_lowercase();
        if matches!(
            header.as_str(),
            "model"
                | "models"
                | "model-list"
                | "model_list"
                | "provider"
                | "providers"
                | "id"
                | "name"
                | "provider/model"
                | "provider/models"
                | "provider-model"
        ) {
            continue;
        }
        upsert_option(
            &mut options,
            RuntimeModelOption {
                id: clean_id.to_string(),
                name: None,
                context_window: None,
                reasoning_levels: inline_variants,
            },
        );
    }
    options
}

/// D2.3: run the TOML `live_command` directly (whitespace argv split, never
/// `sh -c`), with `HOME=user_home` and a hard 10s timeout. An empty
/// `AGENT_PANEL_OPENCODE_MODELS_BIN` override replaces argv[0] only.
/// `live_command == None` keeps the product default `opencode models`.
async fn opencode_cli_models(
    live_command: Option<&str>,
    user_home: &FsPath,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let command_line = live_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("opencode models");
    let mut parts = command_line.split_whitespace();
    let default_bin = parts.next().unwrap_or("opencode");
    let binary = std::env::var(OPENCODE_MODELS_BIN_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_bin.to_string());
    let mut command = tokio::process::Command::new(binary);
    for arg in parts {
        command.arg(arg);
    }
    command.env("HOME", user_home);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（10s）"))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    Ok(parse_opencode_models_output(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// 在该账号隔离 env 下执行原版 `agy models`（零 `-p`、10s 硬超时、argv 逐项
/// 直传绝不经 `sh -c` 拼接）。二进制缺失 / 非零退出 / 超时 → Err。
async fn agy_cli_models(
    target_home: &FsPath,
    is_host_default: bool,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    agy_cli_models_with_command(None, target_home, is_host_default).await
}

/// D2.3: same isolated-env `agy models` probe, but argv comes from the TOML
/// `live_command` when present (`None` keeps `agy models`). The
/// `AGENT_PANEL_AGY_MODELS_BIN` override still replaces argv[0].
async fn agy_cli_models_with_command(
    live_command: Option<&str>,
    target_home: &FsPath,
    is_host_default: bool,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let command_line = live_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("agy models");
    let mut parts = command_line.split_whitespace();
    let default_bin = parts.next().unwrap_or("agy");
    let binary = std::env::var(AGY_MODELS_BIN_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_bin.to_string());
    let mut command = tokio::process::Command::new(binary);
    for arg in parts {
        command.arg(arg);
    }
    for (key, value) in build_account_env(target_home, is_host_default) {
        command.env(key, value);
    }
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（10s）"))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    Ok(parse_agy_models_table(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// `POST /profiles/{id}/runtime-settings/refresh-models` — 实时拉模。
/// API 卡：解密 payload 复用探测通道实时拉上游 `/models`，与卡片已配模型合并
/// 去重（保留卡片元数据，补入上游新模型；绝不返回任何密钥）；失败降级返回本地
/// 已知候选并附 warning。官方卡：Codex 读宿主 models_cache.json；Pi/OMP 读宿主
/// models.json + `--list-models`（5s 超时）；Claude/OpenCode/Grok 合并官方内置
/// 列表与宿主配置文件。其他平台绝无任何网络请求。
pub async fn refresh_profile_runtime_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RefreshRuntimeModelsResponse>, ApiError> {
    let json = refresh_profile_runtime_models_inner(&state, &id).await?;
    // I-029: any successful model refresh also refreshes the read-only
    // rotate-capabilities snapshot file (best-effort, never blocks).
    refresh_rotate_snapshot_best_effort(&state);
    Ok(json)
}

fn refresh_rotate_snapshot_best_effort(state: &AppState) {
    if let Err(err) = crate::api::system::write_rotate_capabilities_snapshot(state) {
        tracing::warn!("rotate-capabilities snapshot refresh failed: {err}");
    }
}

// ==================== Stage-049: Pi/OMP 全局运行配置 ====================

/// Stage-049: hard cap for the Pi-family global `enabledModels` list. The
/// editor must surface `已启用模型（X / 10）`; over-limit PUTs are rejected
/// with a "先移除再添加" hint.
pub const MAX_GLOBAL_ENABLED_MODELS: usize = 10;

/// Stage-049: persisted global runtime settings file under `<data_dir>`,
/// keyed by agent id (`"pi"` / `"omp"`), atomically written 0600.
const GLOBAL_PI_FAMILY_RUNTIME_SETTINGS_FILE: &str = "pi-family-runtime-settings.json";

fn global_pi_family_runtime_settings_path(data_dir: &FsPath) -> std::path::PathBuf {
    data_dir.join(GLOBAL_PI_FAMILY_RUNTIME_SETTINGS_FILE)
}

/// Stage-049: read the saved global runtime settings for `agent` (Pi family
/// only). Missing file / bad JSON / missing agent key → `None` (treated as
/// "never saved"). Zero writes.
pub(crate) fn load_global_pi_family_runtime_settings(
    data_dir: &FsPath,
    agent: AgentKind,
) -> Option<ProfileRuntimeSettings> {
    let bytes = std::fs::read(global_pi_family_runtime_settings_path(data_dir)).ok()?;
    let Ok(map) = serde_json::from_slice::<HashMap<String, ProfileRuntimeSettings>>(&bytes) else {
        return None;
    };
    map.get(agent.as_str()).cloned()
}

/// Stage-049: atomically persist the global runtime settings for `agent`
/// (Pi family only; key = `agent.as_str()`). The sibling agent's saved entry
/// is preserved; a pre-existing unparseable file is treated as empty. The
/// file lands 0600 via the shared atomic write channel.
pub(crate) fn save_global_pi_family_runtime_settings(
    data_dir: &FsPath,
    agent: AgentKind,
    settings: &ProfileRuntimeSettings,
) -> anyhow::Result<()> {
    let path = global_pi_family_runtime_settings_path(data_dir);
    let mut map: HashMap<String, ProfileRuntimeSettings> = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    map.insert(agent.as_str().to_string(), settings.clone());
    let bytes = serde_json::to_vec_pretty(&map)?;
    backup::atomic_write_file(&path, &bytes, true)?;
    Ok(())
}

/// I-081: 撤卡级联清理（`pi_detach_profile` / `delete_profile` 共用；调用方
/// 必须已持 agent 切换锁并在 `spawn_blocking` 内执行）：先
/// `remove_pi_provider_in` 清除 `auth.json[pid]` / `models.json.providers[pid]`，
/// 再同步级联 prune 全局运行配置 `<data_dir>/pi-family-runtime-settings.json[agent]`
/// （无已保存配置时零写该文件）与 `<agent_dir>/settings.json`（缺失/无关条目
/// 零写入；049 不变式不变 —— 本函数仅由撤卡路径调用）。快照刷新由调用方在
/// 级联完成后统一 `refresh_rotate_snapshot_best_effort`。
fn prune_pi_family_provider_cascade(
    user_home: &FsPath,
    data_dir: &FsPath,
    agent: AgentKind,
    provider_id: &str,
) -> anyhow::Result<()> {
    let agent_dir = crate::providers::pi::pi_family_dir(user_home, agent);
    crate::providers::pi::remove_pi_provider_in(&agent_dir, provider_id)?;
    // I-084：先记录全局运行配置在 prune 前是否持有该厂商的 subagent_model；
    // prune 后恰好清空，说明生产写路径落盘的裸 `subagents.defaultModel`
    // 归属被撤厂商，settings.json 侧可据此精准清除。
    let mut cleared_subagent_from_global = false;
    if let Some(mut global) = load_global_pi_family_runtime_settings(data_dir, agent) {
        let had_subagent = global.subagent_model.is_some();
        if crate::providers::pi::prune_pi_provider_from_runtime_settings(&mut global, provider_id) {
            save_global_pi_family_runtime_settings(data_dir, agent, &global)?;
        }
        cleared_subagent_from_global = had_subagent && global.subagent_model.is_none();
    }
    crate::providers::pi::prune_pi_provider_from_settings_path_with(
        &agent_dir.join(crate::providers::pi::SETTINGS_FILE_KEY),
        provider_id,
        cleared_subagent_from_global,
    )?;
    Ok(())
}

/// Stage-049: parse the `{agent}` path segment of the global runtime-settings
/// routes — D4（088 S2）起 strictly `pi`; every other agent (including the
/// retired `omp`, known or unknown) is a 400.
fn global_runtime_settings_agent(raw: &str) -> Result<AgentKind, ApiError> {
    let parsed = AgentKind::from_str(raw)
        .map_err(|_| ApiError::bad_request(format!("未知 agent '{raw}'：全局运行配置仅支持 pi")))?;
    guard_omp_config_entry(parsed)?;
    if parsed != AgentKind::Pi {
        return Err(ApiError::bad_request(format!(
            "{parsed} 不支持全局运行配置：仅 pi"
        )));
    }
    Ok(parsed)
}

/// Stage-049: provider ids currently live in the agent dir's `auth.json`
/// (entries whose key shape yields a comparable plaintext key — the same
/// `Some(key)` criterion as the live-status mutex judgment), sorted for
/// deterministic responses.
/// I-164: host OAuth subscription providers (`type == "oauth"` with a
/// non-empty `access`/`refresh`, read-only via
/// [`crate::providers::pi::read_pi_auth_oauth_providers_in`]) merge into the
/// same active set — the API-key mutex reader above is unchanged (it stays
/// the sole source for plaintext `api_key` comparison).
pub(crate) fn pi_family_active_providers(user_home: &FsPath, agent: AgentKind) -> Vec<String> {
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let mut providers: BTreeSet<String> = BTreeSet::new();
    for (pid, key) in crate::providers::pi::read_pi_auth_provider_keys_in(&dir) {
        if key.is_some() {
            providers.insert(pid);
        }
    }
    for pid in crate::providers::pi::read_pi_auth_oauth_providers_in(&dir) {
        providers.insert(pid);
    }
    providers.into_iter().collect()
}

/// I-238: fill the metadata a live card left blank (`name` /
/// `context_window` / `reasoning_levels`) from the matching catalog row,
/// always keeping the card's own id and any non-empty card-side value.
fn merge_runtime_model_option(
    card_opt: &RuntimeModelOption,
    fallback: &RuntimeModelOption,
) -> RuntimeModelOption {
    RuntimeModelOption {
        id: card_opt.id.clone(),
        name: card_opt
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| fallback.name.clone()),
        context_window: card_opt
            .context_window
            .filter(|w| *w > 0)
            .or(fallback.context_window),
        reasoning_levels: card_opt
            .reasoning_levels
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| fallback.reasoning_levels.clone()),
    }
}

/// I-238: per-provider model lists explicitly configured on the currently
/// live Pi-family cards, judged with the exact same
/// [`annotate_pi_live_status_with`] source of truth as the card list
/// (`agent` + `ApiKey` + `pi_live_enabled == Some(true)`). Each card's
/// configured models come from [`runtime_model_options_from_payload`]
/// (`piModelConfigs` plus the card's own `model`) with the legacy
/// `piExtraModels` option merged in as bare ids. Every id is normalized
/// to `<provider_id>/<model_id>` (an already-qualified id is kept as-is)
/// and deduped case-insensitively in card-config order. A provider whose
/// live cards configure zero models is deliberately absent from the map
/// so callers keep the full catalog fallback for it; unreadable cards
/// are skipped, never fatal.
fn pi_live_card_configured_models_by_provider(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    agent: AgentKind,
) -> HashMap<String, Vec<RuntimeModelOption>> {
    let mut out: HashMap<String, Vec<RuntimeModelOption>> = HashMap::new();
    let mut summaries = db.list_profiles(Some(agent)).unwrap_or_default();
    annotate_pi_live_status_with(db, crypto, user_home, &mut summaries);
    for summary in &summaries {
        if summary.agent != agent
            || summary.auth_kind != AuthKind::ApiKey
            || summary.pi_live_enabled != Some(true)
        {
            continue;
        }
        let Some(row) = db.get_profile(&summary.id).ok().flatten() else {
            continue;
        };
        let Ok(payload) = decrypt_row_payload_with(crypto, &row) else {
            continue;
        };
        let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
        let mut options = runtime_model_options_from_payload(agent, &payload);
        if let Some(extra) = payload.provider_options.get("piExtraModels") {
            for part in extra.split([',', ';', '\n', '\r']) {
                let id = part.trim();
                if id.is_empty() {
                    continue;
                }
                let already_present = options.iter().any(|existing| {
                    existing.id.eq_ignore_ascii_case(id)
                        || existing
                            .id
                            .rsplit_once('/')
                            .map_or(existing.id.as_str(), |(_, bare)| bare)
                            .eq_ignore_ascii_case(id)
                });
                if !already_present {
                    options.push(RuntimeModelOption {
                        id: id.to_string(),
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    });
                }
            }
        }
        let mut normalized: Vec<RuntimeModelOption> = Vec::new();
        for mut option in options {
            let id = option.id.trim().to_string();
            if id.is_empty() {
                continue;
            }
            if !id.contains('/') {
                option.id = format!("{pid}/{id}");
            } else {
                option.id = id;
            }
            if normalized
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            normalized.push(option);
        }
        if normalized.is_empty() {
            continue;
        }
        let entry = out.entry(pid).or_default();
        for option in normalized {
            if entry
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            entry.push(option);
        }
    }
    out
}

/// Stage-049: merged candidate catalog for the Pi-family global editor —
/// `models-store.json` + host `models.json` + the engine builtin catalog,
/// strictly filtered to `active_providers` and every id qualified
/// `<provider_id>/<model_id>` (zero un-active vendor models, zero bare ids).
/// The GET path never probes the CLI (fast read path); refresh-models layers
/// provider-tagged CLI rows on top separately.
///
/// I-238: when `card_restricted` carries a non-empty list for a provider,
/// that list is the strict allowlist — only its models are returned (each
/// completed from this provider's metadata pool of store/host/builtin/CLI
/// rows), and no other catalog model is ever appended. Providers without
/// a restriction (no live card, or a live card configuring zero models)
/// keep the original full fallback catalog.
/// I-164: OAuth-only providers (no API card, hence no `card_restricted`
/// entry) therefore automatically walk the full fallback catalog
/// (store + host + builtin + CLI rows) while card-backed providers keep
/// the I-238 strict allowlist — both coexist in one response.
pub(crate) fn pi_family_active_provider_models(
    user_home: &FsPath,
    agent: AgentKind,
    active_providers: &[String],
    card_restricted: &HashMap<String, Vec<RuntimeModelOption>>,
    cli_rows: &[(Option<String>, RuntimeModelOption)],
) -> Vec<RuntimeModelOption> {
    if active_providers.is_empty() {
        return Vec::new();
    }
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let store_rows = pi_models_store_rows_in(&dir);
    let host_rows = pi_host_models_rows_in(&dir);
    let mut out: Vec<RuntimeModelOption> = Vec::new();
    for pid in active_providers {
        // This provider's metadata pool, normalized to `<pid>/<model_id>`
        // and kept in store → host → builtin → CLI order so the first
        // match wins during metadata completion.
        let mut pool: Vec<RuntimeModelOption> = Vec::new();
        for (row_pid, option) in store_rows.iter().chain(host_rows.iter()) {
            if row_pid != pid {
                continue;
            }
            let mut qualified = option.clone();
            if !qualified.id.contains('/') {
                qualified.id = format!("{pid}/{}", qualified.id);
            }
            pool.push(qualified);
        }
        for mut option in pi_builtin_catalog_models(user_home, Some(pid)) {
            if !option.id.contains('/') {
                option.id = format!("{pid}/{}", option.id);
            }
            pool.push(option);
        }
        for (provider, option) in cli_rows {
            if provider.as_deref() != Some(pid.as_str()) {
                continue;
            }
            let mut qualified = option.clone();
            if !qualified.id.contains('/') {
                qualified.id = format!("{pid}/{}", qualified.id);
            }
            pool.push(qualified);
        }

        if let Some(restricted) = card_restricted.get(pid).filter(|list| !list.is_empty()) {
            // I-238 strict mode: iterate only the live card's configured
            // models, completing blank metadata from the pool. Nothing
            // outside the restriction is ever appended for this provider.
            for card_opt in restricted {
                let qualified_id = card_opt.id.clone();
                let bare_id = qualified_id
                    .rsplit_once('/')
                    .map_or(qualified_id.as_str(), |(_, bare)| bare);
                let mut merged = card_opt.clone();
                for candidate in pool.iter().filter(|candidate| {
                    candidate.id.eq_ignore_ascii_case(&qualified_id)
                        || candidate
                            .id
                            .rsplit_once('/')
                            .map_or(candidate.id.as_str(), |(_, bare)| bare)
                            .eq_ignore_ascii_case(bare_id)
                }) {
                    merged = merge_runtime_model_option(&merged, candidate);
                }
                if out
                    .iter()
                    .any(|existing| existing.id.eq_ignore_ascii_case(&merged.id))
                {
                    continue;
                }
                out.push(merged);
            }
            continue;
        }

        // Fallback mode (no restriction): the original full catalog —
        // store/host rows, then the builtin catalog, then CLI rows.
        for qualified in pool {
            if out
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&qualified.id))
            {
                continue;
            }
            out.push(qualified);
        }
    }
    out
}

/// Shared response assembly for the GET and PUT global runtime-settings
/// handlers: saved global config wins; without one, the agent dir's
/// `settings.json` is echoed read-only (its `enabledModels` stays `None` —
/// the enabled list is never auto-populated from disk). `availableModels`
/// only ever contains candidates of currently-active providers.
fn build_global_runtime_settings_response(
    state: &AppState,
    agent: AgentKind,
) -> GlobalRuntimeSettingsResponse {
    let user_home = state.config.user_home.clone();
    let dir = crate::providers::pi::pi_family_dir(&user_home, agent);
    let active_providers = pi_family_active_providers(&user_home, agent);
    let runtime_settings = load_global_pi_family_runtime_settings(&state.config.data_dir, agent)
        .unwrap_or_else(|| {
            crate::providers::pi::read_runtime_settings_from_settings_path(
                &dir.join("settings.json"),
            )
        });
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let available_models = pi_family_active_provider_models(
        &user_home,
        agent,
        &active_providers,
        &card_restricted,
        &[],
    );
    let pi_subagents_installed = (agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_in_agent_dir(&dir).installed);
    GlobalRuntimeSettingsResponse {
        runtime_settings,
        available_models,
        capabilities: runtime_capabilities_for_paths(
            agent,
            None,
            pi_subagents_installed,
            &state.config.data_dir,
            &state.config.user_home,
        ),
        active_providers,
        max_enabled_models: MAX_GLOBAL_ENABLED_MODELS,
    }
}

/// `GET /api/v1/agents/{agent}/global-runtime-settings` (stage-049; `{agent}`
/// only `pi` / `omp`, everything else 400). Pure local read: saved global
/// config (else read-only `settings.json` echo with `enabledModels = None`),
/// active providers from the agent dir's `auth.json`, candidates strictly
/// from active providers, capability matrix shared with the per-profile
/// runtime-settings endpoint. Never probes the CLI.
pub async fn get_global_runtime_settings(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
) -> Result<Json<GlobalRuntimeSettingsResponse>, ApiError> {
    let agent = global_runtime_settings_agent(&agent_raw)?;
    Ok(Json(build_global_runtime_settings_response(&state, agent)))
}

/// `PUT /api/v1/agents/{agent}/global-runtime-settings` (stage-049). Same
/// `ProfileRuntimeSettings` body as the per-profile PUT; `enabledModels`
/// harder cap 10 (over-limit → 400 with a "先移除再添加" hint). Under the
/// agent switch lock: backup `<agent_dir>/settings.json` (activate pattern)
/// → atomically save `<data_dir>/pi-family-runtime-settings.json` → apply the
/// pure-config channel onto `<agent_dir>/settings.json` (auth.json /
/// models.json are never touched) → rotate snapshot refresh → respond with
/// the GET-shaped body.
pub async fn update_global_runtime_settings(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    Json(settings): Json<ProfileRuntimeSettings>,
) -> Result<Json<GlobalRuntimeSettingsResponse>, ApiError> {
    let agent = global_runtime_settings_agent(&agent_raw)?;
    let enabled_count = settings
        .enabled_models
        .as_ref()
        .map_or(0, |models| models.len());
    if enabled_count > MAX_GLOBAL_ENABLED_MODELS {
        return Err(ApiError::bad_request(format!(
            "全局启用模型最多 {} 个（当前 {enabled_count}），请先移除再添加",
            MAX_GLOBAL_ENABLED_MODELS
        )));
    }

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _guard = switch_lock.lock().await;

    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    let dir = crate::providers::pi::pi_family_dir(&user_home, agent);

    // D3 (C158): probe the extension before validation so `pi-subagents`
    // settings are gated by the real install state on both the capability
    // matrix and the apply context.
    let pi_subagents_installed =
        crate::providers::pi::detect_pi_subagents_in_agent_dir(&dir).installed;
    let capabilities = runtime_capabilities_for_paths(
        agent,
        None,
        Some(pi_subagents_installed),
        &data_dir,
        &user_home,
    );
    let active_providers = pi_family_active_providers(&user_home, agent);
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let available_models = pi_family_active_provider_models(
        &user_home,
        agent,
        &active_providers,
        &card_restricted,
        &[],
    );

    // P12 / C158: a non-empty global enabled list stays the authority, but the
    // configured default model must be present in it. Empty `[]` / absent
    // `null` keep the I-071 clearing behavior (never insert the default).
    let mut settings = settings;
    if let Some(list) = settings.enabled_models.as_mut() {
        if !list.is_empty() {
            let default_model = settings
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_string);
            if let Some(default_model) = default_model {
                if !list
                    .iter()
                    .any(|model| model.id.eq_ignore_ascii_case(&default_model))
                {
                    if list.len() >= MAX_GLOBAL_ENABLED_MODELS {
                        return Err(ApiError::bad_request(format!(
                            "全局启用模型已达上限 {}（当前 {}），请先移除再添加",
                            MAX_GLOBAL_ENABLED_MODELS,
                            list.len()
                        )));
                    }
                    let metadata = available_models.iter().find(|option| {
                        option.id.eq_ignore_ascii_case(&default_model)
                            || option
                                .id
                                .rsplit_once('/')
                                .map(|(_, bare)| bare.eq_ignore_ascii_case(&default_model))
                                .unwrap_or(false)
                    });
                    let mut appended = metadata.cloned().unwrap_or_default();
                    appended.id = default_model;
                    list.push(appended);
                }
            }
        }
    }
    validate_runtime_settings(agent, &capabilities, &settings)?;

    // Backup the agent dir's settings.json (create_backup skips missing
    // files, so a never-configured dir yields an empty placeholder record).
    let settings_path = dir.join("settings.json");
    let backup_target = settings_path.clone();
    let backup_record =
        tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
            let targets = vec![backup_target];
            backup::create_backup(
                &data_dir,
                agent,
                "global-runtime-settings",
                &targets,
                &user_home,
            )
        })
        .await
        .map_err(|e| {
            ApiError::internal(format!("global runtime-settings backup task failed: {e}"))
        })??;
    state.db.insert_backup(&backup_record)?;

    save_global_pi_family_runtime_settings(&state.config.data_dir, agent, &settings)?;

    // Pure-config disk write: only `<agent_dir>/settings.json`; auth.json /
    // models.json are never read or written here.
    let mut model_windows: HashMap<String, u64> = HashMap::new();
    for option in available_models
        .iter()
        .chain(settings.enabled_models.iter().flatten())
    {
        if let Some(window) = option.context_window.filter(|w| *w > 0) {
            model_windows.insert(option.id.clone(), window);
            if let Some((_, bare)) = option.id.split_once('/') {
                model_windows.insert(bare.to_string(), window);
            }
        }
    }
    let ctx = RuntimeApplyContext {
        is_third_party_api: false,
        provider_id: None,
        model_windows,
        pi_subagents_installed: Some(pi_subagents_installed),
        ..Default::default()
    };
    // I-071: the global save owns the shared `enabledModels` key — an absent
    // list (`null`) must clear stale disk state exactly like an explicit
    // `[]`, so normalize before the pure-config apply. The persisted
    // panel-side copy above keeps the original payload verbatim.
    let mut apply_settings = settings.clone();
    if apply_settings.enabled_models.is_none() {
        apply_settings.enabled_models = Some(Vec::new());
    }
    tokio::task::spawn_blocking(move || {
        crate::providers::pi::apply_runtime_settings_to_settings_path(
            &settings_path,
            &apply_settings,
            &ctx,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("global runtime-settings apply task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("global runtime-settings apply failed: {e}")))?;

    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(build_global_runtime_settings_response(&state, agent)))
}

/// Stage-049: best-effort `<agent> --list-models` probe for the global
/// refresh path. Test builds never spawn the host binary (same hermetic
/// convention as `pi_cli_list_models_sync`).
async fn pi_family_cli_rows_for_refresh(
    agent: AgentKind,
    user_home: &FsPath,
) -> (Vec<PiCliModelRow>, Option<String>) {
    if cfg!(test) {
        return (Vec::new(), None);
    }
    let cmd_label = if agent == AgentKind::Omp {
        "omp models --json".to_string()
    } else {
        format!("{} --list-models", agent.default_binary())
    };
    match pi_cli_list_models(agent, user_home).await {
        Ok(rows) => (rows, None),
        Err(err) => (
            Vec::new(),
            Some(format!(
                "`{cmd_label}` 探测失败: {err}，已返回本地目录中的模型",
            )),
        ),
    }
}

/// `POST /api/v1/agents/{agent}/global-runtime-settings/refresh-models`
/// (stage-049). Merged candidates strictly from the currently-active
/// providers: `models-store.json` + host `models.json` + builtin catalog +
/// `<agent> --list-models` rows (provider-tagged rows filtered to
/// `provider ∈ activeProviders`), every id qualified
/// `<provider_id>/<model_id>` — zero un-active vendor models. Response shape
/// follows `refresh_profile_runtime_models` (`models` / `source` /
/// `warning`); upstream probe failures degrade to local sources with a
/// warning, never a 500.
pub async fn refresh_global_runtime_models(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
) -> Result<Json<RefreshRuntimeModelsResponse>, ApiError> {
    let agent = global_runtime_settings_agent(&agent_raw)?;
    let user_home = state.config.user_home.clone();
    let active_providers = pi_family_active_providers(&user_home, agent);
    if active_providers.is_empty() {
        return Ok(Json(RefreshRuntimeModelsResponse {
            models: Vec::new(),
            source: "pi-family-global".to_string(),
            warning: Some(
                "当前无已接入厂商（auth.json 无生效 API Key），请先接入厂商卡再刷新".to_string(),
            ),
            is_fallback: Some(true),
            cached_at: None,
        }));
    }
    let (cli_rows, cli_warning) = pi_family_cli_rows_for_refresh(agent, &user_home).await;
    let mut warning = cli_warning;

    // I-238: CLI rows join the same per-provider metadata pool inside
    // `pi_family_active_provider_models`; there is deliberately no
    // unconditional append loop afterwards, or unconfigured CLI models
    // would leak back into a card-restricted provider.
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let active = active_providers.clone();
    let models = tokio::task::spawn_blocking(move || {
        pi_family_active_provider_models(
            &user_home,
            agent,
            &active,
            &card_restricted,
            &cli_rows,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("global model scan task failed: {e}")))?;
    if models.is_empty() && warning.is_none() {
        warning = Some("宿主机未发现任何可用模型".to_string());
    }
    let is_fallback = Some(warning.is_some());
    Ok(Json(RefreshRuntimeModelsResponse {
        models,
        source: "pi-family-global".to_string(),
        warning,
        is_fallback,
        cached_at: None,
    }))
}

async fn refresh_profile_runtime_models_inner(
    state: &AppState,
    id: &str,
) -> Result<Json<RefreshRuntimeModelsResponse>, ApiError> {
    let row = state
        .db
        .get_profile(id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，模型刷新入口拒止。
    guard_omp_config_entry(agent)?;

    if row.summary.auth_kind == AuthKind::ApiKey {
        let payload = decrypt_row_payload(state, &row)?;
        let mut options = runtime_model_options_from_payload(agent, &payload);
        // I-064: single-provider Pi native builtin API cards refresh from the
        // local authoritative chain only — zero upstream HTTP (a 403 upstream
        // can never surface), zero cross-vendor mixing.
        if agent == AgentKind::Pi {
            let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
            if crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&pid.as_str()) {
                let home = state.config.user_home.clone();
                let chain_pid = pid.clone();
                let chain = tokio::task::spawn_blocking(move || {
                    pi_native_builtin_chain_models(&home, &chain_pid)
                })
                .await
                .map_err(|e| ApiError::internal(format!("local chain task failed: {e}")))?;
                merge_runtime_model_options(&mut options, chain);
                if !options.is_empty() {
                    state
                        .db
                        .set_profile_cached_models(&row.summary.id, Some(&options))?;
                }
                let is_fallback = Some(options.is_empty());
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: options,
                    source: "pi-local-chain".to_string(),
                    warning: None,
                    is_fallback,
                    cached_at: None,
                }));
            }
        }
        let base_url = payload
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                default_base_url_for_agent(agent, &payload.provider_options).to_string()
            });
        let candidates =
            build_models_probe_candidates(agent, &base_url, &payload.provider_options, None);
        let client = build_probe_http_client(Duration::from_secs(10))?;
        for (endpoint_url, probe_kind) in candidates {
            let request = attach_probe_headers(
                client.get(&endpoint_url),
                probe_kind,
                payload.api_key.as_deref(),
                &payload.provider_options,
            );
            let Ok(resp) = request.send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let body_bytes = read_probe_body_limited(resp).await?;
            let (_models, details) = extract_all_models_with_details(&body_bytes, true);
            if details.is_empty() {
                continue;
            }
            merge_runtime_model_options(&mut options, runtime_options_from_details(&details));
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            if !options.is_empty() {
                state
                    .db
                    .set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            return Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "upstream".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }));
        }
        return Ok(Json(RefreshRuntimeModelsResponse {
            models: options,
            source: "local".to_string(),
            warning: Some(
                "上游 /models 拉取失败（网络/鉴权/无列表），已返回卡片当前已配置的模型".to_string(),
            ),
            is_fallback: Some(true),
            cached_at: None,
        }));
    }

    // D2.3: official/snapshot cards dispatch by the TOML `[models]` live
    // source + parser declaration instead of a hard-coded per-agent match.
    let (live_source, live_command, live_parser) =
        match load_agent_config_for_paths(agent, &state.config.data_dir, &state.config.user_home) {
            Some(config) => config.models.effective(Some(row.summary.auth_kind)),
            None => ("none".to_string(), None, "none".to_string()),
        };

    match (live_source.as_str(), live_parser.as_str()) {
        ("cli_cache", "codex-model-catalog") => {
            // Card account-dir cache first, then host `~/.codex`.
            let cached = codex_models_from_cache_for_row(
                &state.crypto,
                &row,
                &state.config.user_home,
            );
            if cached.is_empty() {
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: official_runtime_model_options_for_paths(
                        agent,
                        &state.config.data_dir,
                        &state.config.user_home,
                    ),
                    source: "builtin".to_string(),
                    warning: Some(
                        "models_cache.json 不存在或为空（卡片账号目录与宿主 ~/.codex 均未命中），已回落官方内置模型列表"
                            .to_string(),
                    ),
                    is_fallback: Some(true),
                    cached_at: None,
                }));
            }
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            state.db.set_profile_cached_models(&row.summary.id, Some(&cached))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models: cached,
                source: "codex-models-cache".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }))
        }
        ("cli_cache", "claude-catalog-cache") => {
            // 077 I-108：Claude 官方 OAuth 卡优先读本地真源模型目录
            // （零拷贝副号账号目录优先、宿主回落；零网络）。非空则持久化
            // `cached_models_json` 并返回 source="claude-model-catalog"；
            // 为空保持原 official+host 兑底（无缓存机器 100% 兼容）。
            let cached =
                claude_models_from_cache_for_row(&state.crypto, &row, &state.config.user_home);
            if !cached.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&cached))?;
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: cached,
                    source: "claude-model-catalog".to_string(),
                    warning: None,
                    is_fallback: Some(false),
                    cached_at: None,
                }));
            }
            let home = state.config.user_home.clone();
            let host_models =
                tokio::task::spawn_blocking(move || host_config_models(&home, agent))
                    .await
                    .map_err(|e| ApiError::internal(format!("host model scan task failed: {e}")))?;
            let mut options = official_runtime_model_options_for_paths(
                agent,
                &state.config.data_dir,
                &state.config.user_home,
            );
            merge_runtime_model_options(&mut options, host_models);
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "official+host".to_string(),
                warning: None,
                is_fallback: Some(true),
                cached_at: None,
            }))
        }
        ("cli_cache", "kimi-config-toml") => {
            // I-047：Kimi Code 官方/快照卡零网络读 `config.toml`（宿主 live
            // 目录优先，未命中回落卡片快照里的 config.toml）；非空结果
            // 持久化到 `cached_models_json`。
            let payload = decrypt_row_payload(state, &row)?;
            let live_cfg = crate::providers::kimi::KimiProvider::resolve_live_dir(
                &state.config.user_home,
            )
            .join(crate::providers::kimi::CONFIG_FILE_KEY);
            let host_toml =
                tokio::task::spawn_blocking(move || std::fs::read_to_string(live_cfg).ok())
                    .await
                    .map_err(|e| {
                        ApiError::internal(format!("host config read task failed: {e}"))
                    })?;
            let snapshot_toml = payload
                .files
                .get(crate::providers::kimi::CONFIG_FILE_KEY)
                .cloned();
            let mut models: Vec<RuntimeModelOption> = Vec::new();
            for toml_str in [host_toml, snapshot_toml].into_iter().flatten() {
                models = kimi_models_from_config_toml(&toml_str)
                    .into_iter()
                    .map(|cfg| cfg.option)
                    .collect();
                if !models.is_empty() {
                    break;
                }
            }
            if models.is_empty() {
                // 回落上次刷新的持久化缓存（若有）。
                if let Ok(Some(persisted)) = state.db.get_profile_cached_models(&row.summary.id) {
                    if !persisted.is_empty() {
                        return Ok(Json(RefreshRuntimeModelsResponse {
                            models: persisted,
                            source: "cached".to_string(),
                            warning: Some(
                                "config.toml 无 [models] 段，已回落上次刷新的持久化模型缓存"
                                    .to_string(),
                            ),
                            is_fallback: Some(true),
                            cached_at: None,
                        }));
                    }
                }
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: Vec::new(),
                    source: "kimi-config-toml".to_string(),
                    warning: Some("config.toml 无 [models] 段或不可读".to_string()),
                    is_fallback: Some(true),
                    cached_at: None,
                }));
            }
            state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models,
                source: "kimi-config-toml".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }))
        }
        ("command", "agy-models-text") => {
            // 035 S2 / I-135：在该账号隔离 env 下执行原版 `agy models`（零 `-p`，
            // 10s 超时）；成功时同时更新内存缓存、DB cached_models_json、磁盘共享缓存
            // `<data_dir>/agy-models-cache.json` 与 rotate-capabilities 快照。
            // 失败时优先保留已有磁盘/DB/内存缓存（绝不用过时内置表覆盖），仅在
            // 零缓存存在时才回落 TOML `[models.fallback]`。
            let payload = decrypt_row_payload(state, &row)?;
            let (target_home, is_host_default) = resolve_account_home(
                &payload,
                &state.config.user_home,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let command_label = live_command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .unwrap_or("agy models")
                .to_string();
            match agy_cli_models_with_command(
                live_command.as_deref(),
                &target_home,
                is_host_default,
            )
            .await
            {
                Ok(models) if !models.is_empty() => {
                    agy_models_cache_write(&row.summary.id, &models);
                    state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
                    let cached_at = agy_disk_cache_write(&state.config.data_dir, &models).ok();
                    refresh_rotate_snapshot_best_effort(state);
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models,
                        source: "agy-cli-models".to_string(),
                        warning: None,
                        is_fallback: Some(false),
                        cached_at,
                    }))
                }
                probe_res => {
                    let err_detail = match probe_res {
                        Ok(_) => format!("`{command_label}` 未解析到任何模型行"),
                        Err(err) => format!("`{command_label}` 探测失败: {err}"),
                    };
                    let persisted = row
                        .summary
                        .cached_models
                        .clone()
                        .filter(|m| !m.is_empty())
                        .or_else(|| {
                            state
                                .db
                                .get_profile_cached_models(&row.summary.id)
                                .ok()
                                .flatten()
                                .filter(|m| !m.is_empty())
                        });
                    let (models, is_fallback, cached_at, _is_stale) =
                        resolve_agy_models_with_meta(
                            Some(&state.config.data_dir),
                            &row.summary,
                            persisted,
                        );
                    if !is_fallback {
                        // C179 / R1-2: `agy models` failed or returned empty and fell
                        // back to the local disk cache with a warning -> mark `is_fallback = true`
                        // so the UI keeps the merge path instead of wiping candidates as live.
                        Ok(Json(RefreshRuntimeModelsResponse {
                            models,
                            source: "agy-disk-cache".to_string(),
                            warning: Some(format!("{err_detail}，已保留本地缓存模型列表")),
                            is_fallback: Some(true),
                            cached_at,
                        }))
                    } else {
                        Ok(Json(RefreshRuntimeModelsResponse {
                            models,
                            source: "builtin".to_string(),
                            warning: Some(format!(
                                "{err_detail}，已回落内置精选模型列表（兜底列表，可能过时）"
                            )),
                            is_fallback: Some(true),
                            cached_at: None,
                        }))
                    }
                }
            }
        }
        ("command", "opencode-models") => {
            let home = state.config.user_home.clone();
            match opencode_cli_models(live_command.as_deref(), &home).await {
                Ok(mut models) if !models.is_empty() => {
                    // STAGE-089 S1 / AT2: live `opencode models` success still
                    // must NOT merge local `opencode.json` host_model entries;
                    // only fill missing per-model variants from local declarations
                    // (never add/delete/rename live rows). Only failure/empty
                    // degrades to local config + TOML fallback.
                    let enrich_home = home.clone();
                    let models = tokio::task::spawn_blocking(move || {
                        enrich_opencode_live_models_with_host_variants(
                            &enrich_home,
                            &mut models,
                        );
                        models
                    })
                    .await
                    .map_err(|e| {
                        ApiError::internal(format!("opencode variant enrich task failed: {e}"))
                    })?;
                    state
                        .db
                        .set_profile_cached_models(&row.summary.id, Some(&models))?;
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models,
                        source: "opencode-models".to_string(),
                        warning: None,
                        is_fallback: Some(false),
                        cached_at: None,
                    }))
                }
                probe_res => {
                    let err_detail = match probe_res {
                        Ok(_) => "`opencode models` 未解析到任何模型行".to_string(),
                        Err(err) => format!("`opencode models` 探测失败: {err}"),
                    };
                    let host_home = home.clone();
                    let host_models =
                        tokio::task::spawn_blocking(move || host_config_models(&host_home, agent))
                            .await
                            .map_err(|e| {
                                ApiError::internal(format!("host model scan task failed: {e}"))
                            })?;
                    let mut options = official_runtime_model_options_for_paths(
                        agent,
                        &state.config.data_dir,
                        &state.config.user_home,
                    );
                    merge_runtime_model_options(&mut options, host_models);
                    if !options.is_empty() {
                        state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
                    }
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models: options,
                        source: "official+host".to_string(),
                        warning: Some(format!(
                            "{err_detail}，已回落官方内置与宿主配置模型列表（兜底列表，可能过时）"
                        )),
                        is_fallback: Some(true),
                        cached_at: None,
                    }))
                }
            }
        }
        ("command", "pi-provider-models") => {
            let home = state.config.user_home.clone();
            let is_pi = agent == AgentKind::Pi;
            let mut cli_rows: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
            let mut warning: Option<String> = None;
            let cmd_label = if agent == AgentKind::Omp {
                "omp models --json".to_string()
            } else {
                format!("{} --list-models", agent.default_binary())
            };
            match pi_cli_list_models(agent, &home).await {
                Ok(rows) => cli_rows = rows,
                Err(err) => {
                    warning = Some(format!(
                        "`{cmd_label}` 探测失败: {err}，已返回宿主 models.json 中的模型",
                    ));
                }
            }
            // I-064 / I-116: snapshot/official Pi cards merge models-store.json +
            // host models.json + CLI rows; OMP merges models.json + `omp models --json`
            // (preserving provider qualification when multiple API providers are present).
            let options = if is_pi {
                let home_for_rows = home.clone();
                tokio::task::spawn_blocking(move || {
                    pi_snapshot_merged_models(&home_for_rows, cli_rows)
                })
                .await
                .map_err(|e| ApiError::internal(format!("host model scan task failed: {e}")))?
            } else {
                let home_for_rows = home.clone();
                let mut base =
                    tokio::task::spawn_blocking(move || pi_host_file_models(&home_for_rows, agent))
                        .await
                        .map_err(|e| {
                            ApiError::internal(format!("host model scan task failed: {e}"))
                        })?;
                let mut distinct_providers: Vec<&str> = Vec::new();
                for (pid, _) in &cli_rows {
                    if let Some(p) = pid.as_deref() {
                        if !distinct_providers.iter().any(|d| d.eq_ignore_ascii_case(p)) {
                            distinct_providers.push(p);
                        }
                    }
                }
                let qualify = distinct_providers.len() > 1;
                let cli_opts: Vec<RuntimeModelOption> = cli_rows
                    .into_iter()
                    .map(|(pid, mut o)| {
                        if qualify {
                            if let Some(p) = pid.as_deref() {
                                if !o.id.contains('/') {
                                    o.id = format!("{p}/{}", o.id);
                                }
                            }
                        }
                        o
                    })
                    .collect();
                merge_runtime_model_options(&mut base, cli_opts);
                base
            };
            if options.is_empty() && warning.is_none() {
                warning = Some("宿主机未发现任何可用模型".to_string());
            }
            let is_fallback = Some(warning.is_some() || options.is_empty());
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "host".to_string(),
                warning,
                is_fallback,
                cached_at: None,
            }))
        }
        ("none", _) | ("api", _) => {
            // No live source (Grok / Zcode / unknown): pure TOML fallback.
            Ok(Json(RefreshRuntimeModelsResponse {
                models: official_runtime_model_options_for_paths(
                    agent,
                    &state.config.data_dir,
                    &state.config.user_home,
                ),
                source: "builtin".to_string(),
                warning: None,
                is_fallback: Some(true),
                cached_at: None,
            }))
        }
        _ => Ok(Json(RefreshRuntimeModelsResponse {
            models: official_runtime_model_options_for_paths(
                agent,
                &state.config.data_dir,
                &state.config.user_home,
            ),
            source: "builtin".to_string(),
            warning: Some(format!(
                "{agent} 的 [models] 声明 {live_source}/{live_parser} 无匹配实现，已回落 TOML 兜底列表"
            )),
            is_fallback: Some(true),
            cached_at: None,
        })),
    }
}

pub fn decrypt_row_payload(state: &AppState, row: &ProfileRow) -> Result<SecretPayload, ApiError> {
    decrypt_row_payload_with(&state.crypto, row)
}

/// Crypto-only decryption (no `AppState` needed) shared by
/// `decrypt_row_payload` and the I-051 model resolution chain.
fn decrypt_row_payload_with(
    crypto: &CryptoService,
    row: &ProfileRow,
) -> Result<SecretPayload, ApiError> {
    let encoded = std::str::from_utf8(&row.encrypted_payload)
        .map_err(|e| ApiError::internal(format!("corrupted encrypted payload utf8: {e}")))?;
    crypto
        .decrypt_json::<SecretPayload>(encoded)
        .map_err(|e| ApiError::internal(format!("failed to decrypt profile payload: {e}")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointProbeKind {
    Gemini,
    Anthropic,
    OpenAi,
}

pub fn classify_endpoint_probe(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
) -> EndpointProbeKind {
    let lower = base_url.trim().to_ascii_lowercase();
    let pi_protocol = provider_options
        .get("piApiProtocol")
        .map(|s| s.trim())
        .unwrap_or("");
    let kimi_type = provider_options
        .get("kimiProviderType")
        .map(|s| s.trim())
        .unwrap_or("");

    if agent == AgentKind::Gemini
        || agent == AgentKind::Antigravity
        || pi_protocol == "google-generative-ai"
    {
        EndpointProbeKind::Gemini
    } else if agent == AgentKind::Claude
        || lower.contains("/anthropic")
        || lower.contains("api.kimi.com/coding")
        || pi_protocol == "anthropic-messages"
        || kimi_type == "anthropic"
    {
        EndpointProbeKind::Anthropic
    } else {
        EndpointProbeKind::OpenAi
    }
}

pub fn build_endpoint_probe_url(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();

    match classify_endpoint_probe(agent, trimmed, provider_options) {
        EndpointProbeKind::Gemini => {
            if lower.ends_with("/v1beta") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1beta/models")
            }
        }
        EndpointProbeKind::Anthropic => {
            if lower.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
        EndpointProbeKind::OpenAi => {
            if lower.contains("/v1") || lower.contains("/v4") || lower.contains("/paas") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
    }
}

fn default_base_url_for_agent(
    agent: AgentKind,
    provider_options: &HashMap<String, String>,
) -> &'static str {
    match agent {
        AgentKind::Claude => "https://api.anthropic.com",
        AgentKind::Codex => "https://api.openai.com/v1",
        AgentKind::Gemini | AgentKind::Antigravity => "https://generativelanguage.googleapis.com",
        AgentKind::Zcode => crate::providers::zcode::DEFAULT_BASE_URL,
        AgentKind::Grok => "https://api.x.ai/v1",
        AgentKind::Copilot => "https://api.githubcopilot.com",
        AgentKind::Kimi => "https://api.moonshot.cn/v1",
        AgentKind::Pi | AgentKind::Omp => {
            match provider_options.get("piApiProtocol").map(|s| s.trim()) {
                Some("anthropic-messages") => "https://api.anthropic.com",
                Some("google-generative-ai") => "https://generativelanguage.googleapis.com",
                _ => "https://api.openai.com/v1",
            }
        }
        AgentKind::Devin => "https://api.devin.ai/v1",
        AgentKind::Muse => "https://api.openai.com/v1",
        AgentKind::Opencode => "https://opencode.ai/zen/v1",
    }
}

fn validate_probe_base_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("Base URL 不能为空"));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ApiError::bad_request("Base URL 不能包含空白或控制字符"));
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|_| ApiError::bad_request("Base URL 格式无效"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request(
            "Base URL 仅支持 http:// 或 https:// 协议",
        ));
    }
    if parsed.host_str().is_none() {
        return Err(ApiError::bad_request("Base URL 缺少主机地址"));
    }
    Ok(trimmed.to_string())
}

/// Known vendor-specific suffixes that hide a plain OpenAI-compatible `/models`
/// listing one level above. Longer, more specific suffixes must come first.
const KNOWN_COMPAT_SUFFIXES: &[&str] = &[
    "/api/coding/paas/v4",
    "/api/plan/v3",
    "/api/coding/v3",
    "/api/compatible",
    "/zen/go/v1",
    "/zen/v1",
    "/api/claudecode",
    "/api/anthropic",
    "/apps/anthropic",
    "/api/coding",
    "/api/plan",
    "/zen/go",
    "/zen",
    "/claudecode",
    "/anthropic",
    "/step_plan",
    "/coding",
    "/claude",
];

pub fn build_models_probe_candidates(
    agent: AgentKind,
    base_url: &str,
    provider_options: &HashMap<String, String>,
    models_url_override: Option<&str>,
) -> Vec<(String, EndpointProbeKind)> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let lower = trimmed.to_ascii_lowercase();
    let primary_kind = classify_endpoint_probe(agent, trimmed, provider_options);
    let primary_url = build_endpoint_probe_url(agent, trimmed, provider_options);

    let mut out: Vec<(String, EndpointProbeKind)> = Vec::new();
    let mut push_unique = |url: String, kind: EndpointProbeKind| {
        if !out.iter().any(|(u, _)| u == &url) {
            out.push((url, kind));
        }
    };
    // An explicit models URL override (e.g. DeepSeek Anthropic endpoint's
    // `https://api.deepseek.com/models`) always gets the first probe slot.
    if let Some(ov) = models_url_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
    {
        push_unique(ov.to_string(), EndpointProbeKind::OpenAi);
    }
    push_unique(primary_url, primary_kind);

    for suffix in KNOWN_COMPAT_SUFFIXES {
        if lower.ends_with(suffix) {
            let stripped = trimmed[..trimmed.len() - suffix.len()].trim_end_matches('/');
            if !stripped.is_empty() {
                if *suffix == "/api/coding/paas/v4" {
                    push_unique(
                        format!("{stripped}/api/paas/v4/models"),
                        EndpointProbeKind::OpenAi,
                    );
                }
                push_unique(format!("{stripped}/v1/models"), EndpointProbeKind::OpenAi);
                push_unique(format!("{stripped}/models"), EndpointProbeKind::OpenAi);
            }
            break;
        }
    }

    if !lower.ends_with("/v1") && !lower.contains("/v1beta") {
        push_unique(format!("{trimmed}/v1/models"), EndpointProbeKind::OpenAi);
    }
    push_unique(format!("{trimmed}/models"), EndpointProbeKind::OpenAi);

    out
}

fn parse_u64_field(item: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        item.get(*key).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
    })
}

fn extract_input_modalities(item: &Value) -> Option<Vec<String>> {
    let arr = item
        .get("architecture")
        .and_then(|a| a.get("input_modalities"))
        .or_else(|| item.get("input_modalities"))
        .or_else(|| item.get("modalities").and_then(|m| m.get("input")))
        .and_then(Value::as_array)?;
    let mut out: Vec<String> = Vec::new();
    for v in arr {
        let s = v.as_str().map(str::trim).unwrap_or("").to_ascii_lowercase();
        // Keep only modalities the panel models ("text" / "image"), normalized.
        if (s == "text" || s == "image") && !out.iter().any(|m| m == &s) {
            out.push(s);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn extract_reasoning_flag(item: &Value) -> Option<bool> {
    if let Some(b) = item.get("reasoning").and_then(Value::as_bool) {
        return Some(b);
    }
    if let Some(b) = item
        .get("capabilities")
        .and_then(|c| c.get("reasoning"))
        .and_then(Value::as_bool)
    {
        return Some(b);
    }
    // Structured reasoning-level listing (e.g. zhipu Codex `/api/v1/models`):
    // presence of the array itself decides — non-empty means reasoning-capable.
    if let Some(levels) = item
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
    {
        return Some(!levels.is_empty());
    }
    item.get("supported_parameters")
        .and_then(Value::as_array)
        .map(|params| {
            params.iter().any(|p| {
                p.as_str().map(str::trim).is_some_and(|s| {
                    s.eq_ignore_ascii_case("reasoning")
                        || s.eq_ignore_ascii_case("include_reasoning")
                })
            })
        })
}

/// Normalized supported reasoning effort levels from an upstream model entry
/// (e.g. zhipu Codex `/api/v1/models`). Elements may be objects carrying an
/// `effort` string (`{"effort": "low", "description": "..."}`) or plain
/// strings (`"low"`); values are trimmed, lowercased and de-duplicated in
/// order. Returns `None` when the key is absent (an empty array yields
/// `Some(vec![])` so callers can distinguish "none supported" from unknown).
fn extract_reasoning_levels(item: &Value) -> Option<Vec<String>> {
    let arr = item
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)?;
    let mut out: Vec<String> = Vec::new();
    for level in arr {
        let raw = level
            .get("effort")
            .and_then(Value::as_str)
            .or_else(|| level.as_str());
        let normalized = raw.map(str::trim).unwrap_or("").to_ascii_lowercase();
        if !normalized.is_empty() && !out.iter().any(|existing| existing == &normalized) {
            out.push(normalized);
        }
    }
    Some(out)
}

/// Default reasoning effort level from an upstream model entry, trimmed,
/// lowercased; `None` when absent or blank.
fn extract_default_reasoning_level(item: &Value) -> Option<String> {
    item.get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Parse an upstream `/models` listing into ordered model ids plus per-model
/// metadata. `models` and `model_details` are index-aligned.
pub fn extract_all_models_with_details(
    body: &[u8],
    strip_models_prefix: bool,
) -> (Vec<String>, Vec<FetchedModelDetail>) {
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return (Vec::new(), Vec::new());
    };
    let arr = val
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.as_array());
    let Some(items) = arr else {
        return (Vec::new(), Vec::new());
    };
    let mut models = Vec::new();
    let mut details = Vec::new();
    for item in items {
        let raw_id = if let Some(s) = item.as_str() {
            Some(s)
        } else {
            item.get("id")
                .or_else(|| item.get("slug"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
        };
        if let Some(id_raw) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
            let id = if strip_models_prefix {
                id_raw.strip_prefix("models/").unwrap_or(id_raw).trim()
            } else {
                id_raw
            };
            if id.is_empty() || models.iter().any(|existing| existing == id) {
                continue;
            }
            let name = item
                .get("display_name")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            models.push(id.to_string());
            details.push(FetchedModelDetail {
                id: id.to_string(),
                name,
                reasoning: extract_reasoning_flag(item),
                input: extract_input_modalities(item),
                context_window: parse_u64_field(
                    item,
                    &[
                        "context_length",
                        "context_window",
                        "max_context_length",
                        "input_token_limit",
                    ],
                ),
                max_tokens: parse_u64_field(
                    item,
                    &[
                        "max_output_tokens",
                        "max_tokens",
                        "max_completion_tokens",
                        "output_token_limit",
                    ],
                ),
                reasoning_levels: extract_reasoning_levels(item),
                default_reasoning_level: extract_default_reasoning_level(item),
            });
            if models.len() >= 500 {
                break;
            }
        }
    }
    (models, details)
}

pub fn extract_all_models(body: &[u8], strip_models_prefix: bool) -> Vec<String> {
    extract_all_models_with_details(body, strip_models_prefix).0
}

fn redact_secret(text: &str, api_key: Option<&str>) -> String {
    let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return text.to_string();
    };
    text.replace(key, "***")
}

struct ResolvedProbeInput {
    api_key: Option<String>,
    provider_options: HashMap<String, String>,
    validated_base: String,
}

/// `(scheme, host, port)` origin triple for probe URL comparisons; the port
/// falls back to the scheme's known default so `https://h` and
/// `https://h:443` compare equal.
fn probe_url_origin(raw: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = url::Url::parse(raw).ok()?;
    Some((
        parsed.scheme().to_ascii_lowercase(),
        parsed.host_str()?.to_ascii_lowercase(),
        parsed.port_or_known_default(),
    ))
}

fn same_probe_origin(a: &str, b: &str) -> bool {
    match (probe_url_origin(a), probe_url_origin(b)) {
        (Some(oa), Some(ob)) => oa == ob,
        _ => false,
    }
}

/// B5-04 same-origin guard for probes that reuse a stored profile key: the
/// probe targets must share an origin with the profile's stored `base_url`
/// or the platform's official default endpoint. Supplying a fresh key in
/// the request bypasses the guard entirely.
fn guard_reused_key_probe_origin(
    reused_stored_key: bool,
    targets: &[&str],
    allowed: &[String],
) -> Result<(), ApiError> {
    if !reused_stored_key {
        return Ok(());
    }
    for target in targets {
        if !allowed.iter().any(|a| same_probe_origin(target, a)) {
            return Err(ApiError::bad_request(
                "复用已保存 API Key 时，探测目标 base_url/models_url_override 必须与该卡已存 base_url 或平台官方默认端点同源（scheme+host+port），已拒绝跨源探测",
            ));
        }
    }
    Ok(())
}

/// Hard cap for probe response bodies (B5-04): streaming readers abort as
/// soon as the accumulated body would exceed 4 MiB.
const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn push_probe_body_chunk(buf: &mut Vec<u8>, chunk: &[u8]) -> Result<(), ApiError> {
    if buf.len() + chunk.len() > MAX_PROBE_RESPONSE_BYTES {
        return Err(ApiError::bad_request(format!(
            "探测响应体超过 4 MiB 上限（{MAX_PROBE_RESPONSE_BYTES} bytes），已中止读取"
        )));
    }
    buf.extend_from_slice(chunk);
    Ok(())
}

async fn read_probe_body_limited(mut resp: reqwest::Response) -> Result<Vec<u8>, ApiError> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ApiError::internal(format!("读取探测响应失败: {e}")))?
    {
        push_probe_body_chunk(&mut buf, &chunk)?;
    }
    Ok(buf)
}

/// Dedicated probe client (B5-04): redirects are followed only within the
/// original request's origin (scheme+host+port); cross-host redirects stop
/// instead of leaking the probe key to a third party.
fn build_probe_http_client(timeout: Duration) -> Result<reqwest::Client, ApiError> {
    fn origin_of(u: &url::Url) -> (String, String, Option<u16>) {
        (
            u.scheme().to_ascii_lowercase(),
            u.host_str().unwrap_or_default().to_ascii_lowercase(),
            u.port_or_known_default(),
        )
    }
    reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.stop();
            }
            match attempt.previous().first() {
                None => attempt.follow(),
                Some(first) => {
                    if origin_of(attempt.url()) == origin_of(first) {
                        attempt.follow()
                    } else {
                        attempt.stop()
                    }
                }
            }
        }))
        .build()
        .map_err(|e| ApiError::internal(format!("failed to build HTTP client: {e}")))
}

fn resolve_probe_input(
    state: &AppState,
    req: &TestEndpointRequest,
) -> Result<ResolvedProbeInput, ApiError> {
    let profile_payload = match req
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(pid) => {
            let row = state
                .db
                .get_profile(pid)?
                .ok_or_else(|| ApiError::not_found(format!("profile {pid} not found")))?;
            Some(decrypt_row_payload(state, &row)?)
        }
        None => None,
    };

    let resolved_api_key = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            profile_payload
                .as_ref()
                .and_then(|p| p.api_key.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    if let Some(ref k) = resolved_api_key {
        if k.chars().any(char::is_control) || HeaderValue::from_str(k).is_err() {
            return Err(ApiError::bad_request("API Key 包含非法控制字符"));
        }
    }

    let provider_options = if req.provider_options.is_empty() {
        profile_payload
            .as_ref()
            .map(|p| p.provider_options.clone())
            .unwrap_or_default()
    } else {
        req.provider_options.clone()
    };

    let raw_base_url = req
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            profile_payload
                .as_ref()
                .and_then(|p| p.base_url.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| default_base_url_for_agent(req.agent, &provider_options));

    let validated_base = validate_probe_base_url(raw_base_url)?;

    // B5-04: when the resolved key is the profile's stored key (the request
    // carried no fresh key), both probe targets must stay on an origin the
    // stored key belongs to — its saved base_url or the official default.
    let request_key_provided = req
        .api_key
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let reused_stored_key = !request_key_provided
        && profile_payload
            .as_ref()
            .and_then(|p| p.api_key.as_deref())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
    if reused_stored_key {
        let models_override = req
            .models_url_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(ov) = models_override {
            validate_probe_base_url(ov)?;
        }
        let mut allowed: Vec<String> = vec![
            default_base_url_for_agent(req.agent, &provider_options).to_string(),
        ];
        if let Some(stored) = profile_payload
            .as_ref()
            .and_then(|p| p.base_url.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            allowed.push(stored.to_string());
        }
        let mut targets: Vec<&str> = vec![validated_base.as_str()];
        if let Some(ov) = models_override {
            targets.push(ov);
        }
        guard_reused_key_probe_origin(true, &targets, &allowed)?;
    }

    Ok(ResolvedProbeInput {
        api_key: resolved_api_key,
        provider_options,
        validated_base,
    })
}

fn attach_probe_headers(
    mut request: reqwest::RequestBuilder,
    probe_kind: EndpointProbeKind,
    api_key: Option<&str>,
    provider_options: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    request = request.header(reqwest::header::ACCEPT, "application/json");
    match probe_kind {
        EndpointProbeKind::Gemini => {
            if let Some(key) = api_key {
                request = request.header("x-goog-api-key", key);
            }
        }
        EndpointProbeKind::Anthropic => {
            request = request.header("anthropic-version", "2023-06-01");
            if let Some(key) = api_key {
                let auth_token_first = provider_options
                    .get("claudeAuthMode")
                    .is_some_and(|m| m.trim().eq_ignore_ascii_case("auth_token"));
                if auth_token_first {
                    request = request
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"))
                        .header("x-api-key", key);
                } else {
                    request = request
                        .header("x-api-key", key)
                        .header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
                }
            }
        }
        EndpointProbeKind::OpenAi => {
            if let Some(key) = api_key {
                request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
            }
        }
    }
    request
}

pub async fn fetch_models(
    State(state): State<AppState>,
    Json(req): Json<TestEndpointRequest>,
) -> Result<Json<FetchModelsResponse>, ApiError> {
    let resolved = resolve_probe_input(&state, &req)?;
    let models_override = req
        .models_url_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(ov) = models_override {
        validate_probe_base_url(ov)?;
    }
    let candidates = build_models_probe_candidates(
        req.agent,
        &resolved.validated_base,
        &resolved.provider_options,
        models_override,
    );

    let client = build_probe_http_client(Duration::from_secs(10))?;

    let started = Instant::now();
    let mut last_status: Option<u16> = None;
    let mut last_url = candidates
        .first()
        .map(|(u, _)| redact_secret(u, resolved.api_key.as_deref()))
        .unwrap_or_else(|| resolved.validated_base.clone());
    let mut last_msg = "未能从端点获取模型列表".to_string();

    for (endpoint_url, probe_kind) in candidates {
        let safe_url = redact_secret(&endpoint_url, resolved.api_key.as_deref());
        let request = attach_probe_headers(
            client.get(&endpoint_url),
            probe_kind,
            resolved.api_key.as_deref(),
            &resolved.provider_options,
        );
        match request.send().await {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let body_bytes = read_probe_body_limited(resp).await?;
                let latency_ms = started.elapsed().as_millis() as u64;
                if (200..300).contains(&code) {
                    let (models, model_details) =
                        extract_all_models_with_details(&body_bytes, true);
                    if !models.is_empty() {
                        return Ok(Json(FetchModelsResponse {
                            ok: true,
                            status_code: Some(code),
                            latency_ms,
                            endpoint_url: safe_url,
                            message: format!(
                                "已获取 {} 个可用模型（{latency_ms}ms）",
                                models.len()
                            ),
                            models,
                            model_details,
                        }));
                    }
                    last_status = Some(code);
                    last_url = safe_url;
                    last_msg = format!("端点返回 HTTP {code}，但响应中未解析到模型列表");
                    continue;
                }
                if code == 401 || code == 403 {
                    return Ok(Json(FetchModelsResponse {
                        ok: false,
                        status_code: Some(code),
                        latency_ms,
                        endpoint_url: safe_url,
                        message: "鉴权被拒绝（HTTP 401/403），请检查 API Key 或鉴权方式"
                            .to_string(),
                        models: Vec::new(),
                        model_details: Vec::new(),
                    }));
                }
                last_status = Some(code);
                last_url = safe_url;
                last_msg = if code == 404 || code == 405 {
                    format!("端点未暴露 /models 列表接口（HTTP {code}），可继续手动输入模型 ID")
                } else {
                    format!("端点返回 HTTP {code}，未能拉取模型列表")
                };
            }
            Err(e) => {
                let raw_msg = if e.is_timeout() {
                    "拉取模型列表超时（10s），请检查网络或代理设置".to_string()
                } else {
                    format!("连接端点失败: {e}")
                };
                last_url = safe_url;
                last_msg = redact_secret(&raw_msg, resolved.api_key.as_deref());
            }
        }
    }

    Ok(Json(FetchModelsResponse {
        ok: false,
        status_code: last_status,
        latency_ms: started.elapsed().as_millis() as u64,
        endpoint_url: last_url,
        message: last_msg,
        models: Vec::new(),
        model_details: Vec::new(),
    }))
}

pub async fn test_endpoint(
    State(state): State<AppState>,
    Json(req): Json<TestEndpointRequest>,
) -> Result<Json<TestEndpointResponse>, ApiError> {
    let resolved = resolve_probe_input(&state, &req)?;
    let endpoint_url = build_endpoint_probe_url(
        req.agent,
        &resolved.validated_base,
        &resolved.provider_options,
    );
    let probe_kind = classify_endpoint_probe(
        req.agent,
        &resolved.validated_base,
        &resolved.provider_options,
    );

    let client = build_probe_http_client(Duration::from_secs(8))?;

    let request = attach_probe_headers(
        client.get(&endpoint_url),
        probe_kind,
        resolved.api_key.as_deref(),
        &resolved.provider_options,
    );

    let started = Instant::now();
    let safe_endpoint_url = redact_secret(&endpoint_url, resolved.api_key.as_deref());

    let resp = match request.send().await {
        Ok(r) => r,
        Err(e) => {
            let latency_ms = started.elapsed().as_millis() as u64;
            let raw_msg = if e.is_timeout() {
                "连接端点超时（8s），请检查网络或代理设置".to_string()
            } else {
                format!("连接端点失败: {e}")
            };
            return Ok(Json(TestEndpointResponse {
                ok: false,
                status_code: None,
                latency_ms,
                endpoint_url: safe_endpoint_url,
                message: redact_secret(&raw_msg, resolved.api_key.as_deref()),
                models_sample: Vec::new(),
                models: Vec::new(),
            }));
        }
    };

    let status = resp.status();
    let code = status.as_u16();
    let body_bytes = read_probe_body_limited(resp).await?;
    let latency_ms = started.elapsed().as_millis() as u64;

    let response = if status.is_success() {
        let models = extract_all_models(&body_bytes, true);
        let models_sample: Vec<String> = extract_all_models(&body_bytes, false)
            .into_iter()
            .take(8)
            .collect();
        let message = if models.is_empty() {
            format!("端点连通正常（HTTP {code}，{latency_ms}ms）")
        } else {
            format!(
                "端点连通正常（HTTP {code}，{latency_ms}ms，发现 {} 个模型）",
                models.len()
            )
        };
        TestEndpointResponse {
            ok: true,
            status_code: Some(code),
            latency_ms,
            endpoint_url: safe_endpoint_url,
            message,
            models_sample,
            models,
        }
    } else if code == 401 || code == 403 {
        TestEndpointResponse {
            ok: false,
            status_code: Some(code),
            latency_ms,
            endpoint_url: safe_endpoint_url,
            message: "端点可达但鉴权被拒绝（HTTP 401/403），请检查 API Key 或鉴权模式".to_string(),
            models_sample: Vec::new(),
            models: Vec::new(),
        }
    } else if code == 404 || code == 405 {
        TestEndpointResponse {
            ok: false,
            status_code: Some(code),
            latency_ms,
            endpoint_url: safe_endpoint_url,
            message: format!(
                "服务可达但未暴露 /models 列表端点（HTTP {code}），若为专有编码端点仍可正常使用"
            ),
            models_sample: Vec::new(),
            models: Vec::new(),
        }
    } else {
        TestEndpointResponse {
            ok: false,
            status_code: Some(code),
            latency_ms,
            endpoint_url: safe_endpoint_url,
            message: format!("端点返回异常状态码 HTTP {code}（耗时 {latency_ms}ms）"),
            models_sample: Vec::new(),
            models: Vec::new(),
        }
    };

    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// I-041 专项单测：未安装 agent 激活拦截——传入 installed=false 走全链路断言
    /// 400 文案，并断言 user_home 下该 agent 的配置目录不被创建（零目录写入）。
    #[test]
    fn activate_install_guard_rejects_uninstalled_agent_without_creating_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let user_home = tmp.path().to_path_buf();

        // 未安装 + 生产开关开启 ⇒ 400 拦截。
        let err = ensure_agent_installed_for_activate(AgentKind::Claude, false, true)
            .expect_err("uninstalled agent activation must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            err.message,
            "本机未安装 claude（claude），仅支持保存预设，安装后即可设为默认生效"
        );
        // 零目录创建：拦截路径不得在 user_home 下创建该 agent 的配置目录（也不得写入任何文件）。
        assert!(
            !user_home.join(".claude").exists(),
            "guard must not create the agent config dir under user_home"
        );
        assert_eq!(
            std::fs::read_dir(&user_home).unwrap().count(),
            0,
            "guard must not touch user_home at all"
        );

        // 开关关闭（cargo test 构建默认）或已安装 ⇒ 放行，且同样零副作用。
        assert!(ensure_agent_installed_for_activate(AgentKind::Claude, false, false).is_ok());
        assert!(ensure_agent_installed_for_activate(AgentKind::Claude, true, true).is_ok());
        assert_eq!(std::fs::read_dir(&user_home).unwrap().count(), 0);
    }

    #[test]
    fn update_profile_extra_env_patch_is_three_state_and_clear_api_key_drops_secret() {
        let mut payload = SecretPayload {
            api_key: Some("sk-old".into()),
            extra_env: HashMap::from([
                ("KEEP".to_string(), "v1".to_string()),
                ("DROP".to_string(), "x".to_string()),
                ("OVER".to_string(), "old".to_string()),
            ]),
            ..Default::default()
        };
        let patch: BTreeMap<String, Option<String>> = [
            ("ADD", Some("n".to_string())),
            ("OVER", Some("new".to_string())),
            ("DROP", None),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        apply_extra_env_patch(&mut payload.extra_env, &patch);
        assert_eq!(payload.extra_env.get("KEEP").map(String::as_str), Some("v1"));
        assert_eq!(payload.extra_env.get("OVER").map(String::as_str), Some("new"));
        assert_eq!(payload.extra_env.get("ADD").map(String::as_str), Some("n"));
        assert!(!payload.extra_env.contains_key("DROP"));
        assert_eq!(payload.extra_env.len(), 3);

        let mut hint = Some("sk-***ld".to_string());
        apply_clear_api_key(&mut payload, &mut hint, Some(true));
        assert_eq!(payload.api_key, None);
        assert_eq!(hint, None);

        payload.api_key = Some("sk-keep".into());
        hint = Some("hint".into());
        apply_clear_api_key(&mut payload, &mut hint, Some(false));
        assert_eq!(payload.api_key.as_deref(), Some("sk-keep"));
        apply_clear_api_key(&mut payload, &mut hint, None);
        assert_eq!(payload.api_key.as_deref(), Some("sk-keep"));
        assert_eq!(hint.as_deref(), Some("hint"));
    }

    #[test]
    fn probe_origin_and_body_limit_helpers_enforce_b5_04_bounds() {
        // Origin comparison is scheme+host+port with default-port folding.
        assert!(same_probe_origin(
            "https://Example.COM:443/v1",
            "https://example.com/v2"
        ));
        assert!(!same_probe_origin(
            "https://example.com/v1",
            "https://example.com:8443/v1"
        ));
        assert!(!same_probe_origin(
            "http://example.com/v1",
            "https://example.com/v1"
        ));
        assert!(!same_probe_origin("https://a.example.com", "https://b.example.com"));
        assert!(!same_probe_origin("not a url", "https://example.com"));

        // The dedicated probe client builds (custom same-origin redirect policy).
        assert!(build_probe_http_client(Duration::from_secs(1)).is_ok());

        // Body limit: exactly 4 MiB fits, one more byte aborts and the buffer
        // keeps its pre-overflow contents.
        let mut buf = Vec::new();
        push_probe_body_chunk(&mut buf, &vec![0u8; MAX_PROBE_RESPONSE_BYTES]).unwrap();
        assert_eq!(buf.len(), MAX_PROBE_RESPONSE_BYTES);
        let err = push_probe_body_chunk(&mut buf, &[1u8]).unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("4 MiB"));
        assert_eq!(buf.len(), MAX_PROBE_RESPONSE_BYTES);

        let mut empty = Vec::new();
        assert!(push_probe_body_chunk(&mut empty, &vec![0u8; MAX_PROBE_RESPONSE_BYTES + 1]).is_err());
        assert!(empty.is_empty());
    }

    #[test]
    fn resolve_probe_input_reused_stored_key_rejects_cross_origin_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let payload = SecretPayload {
            api_key: Some("sk-stored".into()),
            base_url: Some("https://stored.example.com/v1".into()),
            ..Default::default()
        };
        d3_insert_profile(
            &state,
            "probe-card",
            AgentKind::Claude,
            AuthKind::ApiKey,
            &payload,
        );
        let mk_req = |base: Option<&str>, key: Option<&str>, ov: Option<&str>| {
            TestEndpointRequest {
                agent: AgentKind::Claude,
                base_url: base.map(str::to_string),
                api_key: key.map(str::to_string),
                profile_id: Some("probe-card".into()),
                provider_options: HashMap::new(),
                models_url_override: ov.map(str::to_string),
            }
        };

        // Cross-origin base_url with the reused stored key -> 400.
        let err = match resolve_probe_input(
            &state,
            &mk_req(Some("https://evil.example.com/v1"), None, None),
        ) {
            Ok(_) => panic!("cross-origin base must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // Cross-origin models override with the reused stored key -> 400.
        let err = match resolve_probe_input(
            &state,
            &mk_req(
                Some("https://stored.example.com/v1"),
                None,
                Some("https://evil.example.com/models"),
            ),
        ) {
            Ok(_) => panic!("cross-origin models override must be rejected"),
            Err(e) => e,
        };
        assert_eq!(err.status, StatusCode::BAD_REQUEST);

        // Same-origin (stored base) and official-default probes pass.
        assert!(
            resolve_probe_input(
                &state,
                &mk_req(Some("https://stored.example.com/v2"), None, None),
            )
            .is_ok()
        );
        assert!(
            resolve_probe_input(
                &state,
                &mk_req(Some("https://api.anthropic.com/v1"), None, None),
            )
            .is_ok()
        );
        // No explicit base at all resolves to the stored base (same-origin by
        // construction).
        assert!(resolve_probe_input(&state, &mk_req(None, None, None)).is_ok());

        // A fresh key in the request bypasses the guard entirely.
        assert!(
            resolve_probe_input(
                &state,
                &mk_req(
                    Some("https://evil.example.com/v1"),
                    Some("sk-fresh"),
                    Some("https://evil.example.com/models"),
                ),
            )
            .is_ok()
        );
    }

    #[test]
    fn account_api_backup_targets_and_restore_base_dir_stay_inside_account_api() {
        // B5-02 wiring: the shared-api activation backup for account-api must
        // record `restore_base_dir == <data_dir>/accounts/<agent>/account-api`
        // so restore lands back in the controlled account-api dir.
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let api_dir = data_dir.join("accounts/claude/account-api");
        std::fs::create_dir_all(&api_dir).unwrap();
        std::fs::write(api_dir.join("settings.json"), b"{}").unwrap();

        let targets = shared_api_replica_backup_targets(&AgentKind::Claude, &api_dir);
        assert!(
            targets.iter().all(|t| t.starts_with(&api_dir)),
            "backup targets must live inside account-api: {targets:?}"
        );
        let record = crate::backup::create_backup(
            &data_dir,
            AgentKind::Claude,
            "activate:test",
            &targets,
            &api_dir,
        )
        .unwrap();
        assert_eq!(
            record.restore_base_dir.as_deref(),
            Some(api_dir.display().to_string().as_str())
        );
        assert!(record.files.contains(&"settings.json".to_string()));
    }

    #[test]
    fn build_endpoint_probe_url_handles_all_protocols_and_suffixes() {
        let empty = HashMap::new();

        // Claude / Anthropic
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Claude, "https://api.anthropic.com/", &empty),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Claude, "https://relay.test/v1", &empty),
            "https://relay.test/v1/models"
        );
        assert_eq!(
            build_endpoint_probe_url(
                AgentKind::Claude,
                "https://api.deepseek.com/anthropic",
                &empty
            ),
            "https://api.deepseek.com/anthropic/v1/models"
        );
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Kimi, "https://api.kimi.com/coding", &empty),
            "https://api.kimi.com/coding/v1/models"
        );

        // Gemini / Antigravity
        assert_eq!(
            build_endpoint_probe_url(
                AgentKind::Gemini,
                "https://generativelanguage.googleapis.com",
                &empty
            ),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        assert_eq!(
            build_endpoint_probe_url(
                AgentKind::Antigravity,
                "https://generativelanguage.googleapis.com/v1beta",
                &empty
            ),
            "https://generativelanguage.googleapis.com/v1beta/models"
        );
        let pi_gem = HashMap::from([("piApiProtocol".into(), "google-generative-ai".into())]);
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Pi, "http://127.0.0.1:9000", &pi_gem),
            "http://127.0.0.1:9000/v1beta/models"
        );

        // OpenAI compatible
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Codex, "https://api.openai.com/v1", &empty),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Codex, "http://127.0.0.1:8080", &empty),
            "http://127.0.0.1:8080/v1/models"
        );
        assert_eq!(
            build_endpoint_probe_url(
                AgentKind::Zcode,
                "https://open.bigmodel.cn/api/paas/v4",
                &empty
            ),
            "https://open.bigmodel.cn/api/paas/v4/models"
        );
        let pi_ant = HashMap::from([("piApiProtocol".into(), "anthropic-messages".into())]);
        assert_eq!(
            build_endpoint_probe_url(AgentKind::Omp, "https://my-relay.test", &pi_ant),
            "https://my-relay.test/v1/models"
        );
    }

    #[test]
    fn sanitize_provider_options_drops_empty_and_sensitive_keys() {
        let input = HashMap::from([
            ("claudeAuthMode".into(), " auth_token ".into()),
            ("emptyVal".into(), "   ".into()),
            ("".into(), "val".into()),
            ("mySecret".into(), "leak".into()),
            ("userPassword".into(), "123456".into()),
            ("apiKey".into(), "sk-123".into()),
            ("presetId".into(), "deepseek".into()),
        ]);
        let sanitized = sanitize_provider_options(input);
        assert_eq!(sanitized.len(), 2);
        assert_eq!(
            sanitized.get("claudeAuthMode").map(String::as_str),
            Some("auth_token")
        );
        assert_eq!(
            sanitized.get("presetId").map(String::as_str),
            Some("deepseek")
        );
    }

    #[test]
    fn build_models_probe_candidates_strips_compat_suffixes_and_parses_all_shapes() {
        let empty = HashMap::new();
        let glm_cands: Vec<String> = build_models_probe_candidates(
            AgentKind::Pi,
            "https://open.bigmodel.cn/api/coding/paas/v4",
            &empty,
            None,
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(
            glm_cands[0],
            "https://open.bigmodel.cn/api/coding/paas/v4/models"
        );
        assert!(glm_cands
            .iter()
            .any(|u| u == "https://open.bigmodel.cn/api/paas/v4/models"));

        let ds_cands: Vec<String> = build_models_probe_candidates(
            AgentKind::Claude,
            "https://api.deepseek.com/anthropic",
            &empty,
            None,
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(ds_cands[0], "https://api.deepseek.com/anthropic/v1/models");
        assert!(ds_cands
            .iter()
            .any(|u| u == "https://api.deepseek.com/v1/models"));

        let openai_models = extract_all_models(
            br#"{"data":[{"id":"glm-4.7"},{"id":"glm-4.5-air"},{"id":"glm-4.7"}]}"#,
            true,
        );
        assert_eq!(openai_models, vec!["glm-4.7", "glm-4.5-air"]);

        let gemini_models = extract_all_models(
            br#"{"models":[{"name":"models/gemini-2.5-pro"},{"name":"models/gemini-2.5-flash"}]}"#,
            true,
        );
        assert_eq!(gemini_models, vec!["gemini-2.5-pro", "gemini-2.5-flash"]);
    }

    #[test]
    fn official_auth_only_agents_api_key_creation_rejected_but_official_auth_allowed() {
        for agent in [
            AgentKind::Zcode,
            AgentKind::Devin,
            AgentKind::Antigravity,
            AgentKind::Gemini,
        ] {
            let err = validate_auth_kind_for_agent(agent, AuthKind::ApiKey).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST);
            assert!(
                err.message.contains("仅支持官方鉴权/快照登录"),
                "unexpected message: {}",
                err.message
            );
            assert!(err.message.contains(agent.as_str()));
            // Official auth paths (live snapshot / OAuth) stay allowed.
            assert!(validate_auth_kind_for_agent(agent, AuthKind::LiveSnapshot).is_ok());
            assert!(validate_auth_kind_for_agent(agent, AuthKind::OAuth).is_ok());
        }
        // Positive control: API-preset-capable agents keep ApiKey creation.
        assert!(validate_auth_kind_for_agent(AgentKind::Claude, AuthKind::ApiKey).is_ok());
        // Stage-049: opencode 收口为官方鉴权 — ApiKey 注入必须被拒（400）。
        assert!(validate_auth_kind_for_agent(AgentKind::Opencode, AuthKind::ApiKey).is_err());
    }

    #[test]
    fn extract_all_models_with_details_parses_multi_format_metadata() {
        let body = br#"{
            "data": [
                {
                    "id": "ctx-alias",
                    "context_length": 131072,
                    "max_output_tokens": 16384,
                    "reasoning": true,
                    "architecture": {"input_modalities": ["text", "image", "audio"]},
                    "display_name": "Ctx Alias"
                },
                {
                    "id": "string-fields",
                    "context_window": "262144",
                    "max_completion_tokens": 32768,
                    "capabilities": {"reasoning": false},
                    "input_modalities": ["text", "text"]
                },
                {
                    "id": "param-listed",
                    "max_context_length": 4096,
                    "output_token_limit": 1024,
                    "supported_parameters": ["tools", "include_reasoning"],
                    "modalities": {"input": ["image"]}
                },
                {
                    "id": "input-limit-alias",
                    "input_token_limit": 8192,
                    "supported_parameters": ["tools"],
                    "name": "Plain Named"
                },
                "bare-string-model"
            ]
        }"#;
        let (models, details) = extract_all_models_with_details(body, true);
        assert_eq!(
            models,
            vec![
                "ctx-alias",
                "string-fields",
                "param-listed",
                "input-limit-alias",
                "bare-string-model"
            ]
        );
        assert_eq!(details.len(), models.len());

        assert_eq!(details[0].context_window, Some(131072));
        assert_eq!(details[0].max_tokens, Some(16384));
        assert_eq!(details[0].reasoning, Some(true));
        assert_eq!(
            details[0].input.as_deref(),
            Some(["text".to_string(), "image".to_string()].as_slice())
        );
        assert_eq!(details[0].name.as_deref(), Some("Ctx Alias"));

        assert_eq!(details[1].context_window, Some(262144));
        assert_eq!(details[1].max_tokens, Some(32768));
        assert_eq!(details[1].reasoning, Some(false));
        assert_eq!(
            details[1].input.as_deref(),
            Some(["text".to_string()].as_slice())
        );
        assert_eq!(details[1].name, None);

        assert_eq!(details[2].context_window, Some(4096));
        assert_eq!(details[2].max_tokens, Some(1024));
        assert_eq!(details[2].reasoning, Some(true));
        assert_eq!(
            details[2].input.as_deref(),
            Some(["image".to_string()].as_slice())
        );

        assert_eq!(details[3].context_window, Some(8192));
        assert_eq!(details[3].max_tokens, None);
        assert_eq!(details[3].reasoning, Some(false));
        assert_eq!(details[3].name.as_deref(), Some("Plain Named"));

        assert_eq!(details[4].id, "bare-string-model");
        assert_eq!(details[4].name, None);
        assert_eq!(details[4].reasoning, None);
        assert_eq!(details[4].input, None);
        assert_eq!(details[4].context_window, None);
        assert_eq!(details[4].max_tokens, None);

        // Backward-compatible ids-only helper stays index-aligned with details.
        assert_eq!(extract_all_models(body, true), models);
    }

    #[test]
    fn extract_all_models_with_details_parses_zhipu_codex_models_payload() {
        // Real-shape sample of the zhipu Codex `/api/v1/models` listing: top-level
        // `models[]` entries keyed by `slug` (no `id`), with display_name,
        // context_window, input_modalities and supported_reasoning_levels metadata.
        let body = br#"{
            "models": [
                {
                    "slug": "glm-5",
                    "display_name": "GLM-5",
                    "context_window": 200000,
                    "input_modalities": ["text", "image"],
                    "supported_reasoning_levels": ["low", "medium", "high", "xhigh"]
                },
                {
                    "slug": "glm-5-air",
                    "display_name": "GLM-5-Air",
                    "context_window": 128000,
                    "input_modalities": ["text"],
                    "supported_reasoning_levels": []
                },
                {
                    "id": "glm-5-flash",
                    "slug": "glm-5-flash-alias",
                    "display_name": "GLM-5-Flash",
                    "supported_reasoning_levels": ["medium"]
                }
            ]
        }"#;
        let (models, details) = extract_all_models_with_details(body, false);
        assert_eq!(models, vec!["glm-5", "glm-5-air", "glm-5-flash"]);
        assert_eq!(details.len(), models.len());

        assert_eq!(details[0].id, "glm-5");
        assert_eq!(details[0].name.as_deref(), Some("GLM-5"));
        assert_eq!(details[0].context_window, Some(200000));
        assert_eq!(details[0].reasoning, Some(true));
        assert_eq!(
            details[0].input.as_deref(),
            Some(["text".to_string(), "image".to_string()].as_slice())
        );

        assert_eq!(details[1].id, "glm-5-air");
        assert_eq!(details[1].name.as_deref(), Some("GLM-5-Air"));
        assert_eq!(details[1].context_window, Some(128000));
        assert_eq!(details[1].reasoning, Some(false));
        assert_eq!(
            details[1].input.as_deref(),
            Some(["text".to_string()].as_slice())
        );

        // `id` wins over `slug` when both keys exist.
        assert_eq!(details[2].id, "glm-5-flash");
        assert_eq!(details[2].name.as_deref(), Some("GLM-5-Flash"));
        assert_eq!(details[2].context_window, None);
        assert_eq!(details[2].reasoning, Some(true));
        assert_eq!(details[2].input, None);

        // Backward-compatible ids-only helper stays index-aligned with details.
        assert_eq!(extract_all_models(body, false), models);
    }

    #[test]
    fn extract_all_models_with_details_parses_zhipu_reasoning_level_objects() {
        // Real-shape zhipu Codex `/api/v1/models` entry: reasoning levels are
        // effort objects (`{"effort": ..., "description": ...}`) plus a
        // top-level default; also covers the empty-array and absent-key cases.
        let body = br#"{
            "models": [
                {
                    "id": "glm-5-turbo",
                    "supported_reasoning_levels": [
                        {"effort": "low", "description": "Fast, low latency"},
                        {"effort": "high", "description": "Deep reasoning"}
                    ],
                    "default_reasoning_level": "max"
                },
                {
                    "id": "glm-5-lite",
                    "supported_reasoning_levels": []
                },
                {
                    "id": "glm-5-string-levels",
                    "supported_reasoning_levels": [" Low ", "high", "LOW", "Medium"]
                }
            ]
        }"#;
        let (models, details) = extract_all_models_with_details(body, false);
        assert_eq!(
            models,
            vec!["glm-5-turbo", "glm-5-lite", "glm-5-string-levels"]
        );
        assert_eq!(details.len(), models.len());

        // Effort objects: `effort` strings extracted in order.
        assert_eq!(
            details[0].reasoning_levels.as_deref(),
            Some(["low".to_string(), "high".to_string()].as_slice())
        );
        assert_eq!(details[0].default_reasoning_level.as_deref(), Some("max"));

        // Empty array stays Some(vec![]) — "none supported", not unknown.
        assert_eq!(details[1].reasoning_levels.as_deref(), Some([].as_slice()));
        assert_eq!(details[1].default_reasoning_level, None);

        // Plain string elements are normalized (trim + lowercase + dedupe).
        assert_eq!(
            details[2].reasoning_levels.as_deref(),
            Some(["low".to_string(), "high".to_string(), "medium".to_string()].as_slice())
        );

        // Absent key on upstream entries stays None (unknown, not empty).
        let no_key = serde_json::json!({"id": "plain"});
        assert_eq!(extract_reasoning_levels(&no_key), None);
        assert_eq!(extract_default_reasoning_level(&no_key), None);
    }

    #[test]
    fn models_url_override_and_new_compat_suffix_probe_paths() {
        let empty = HashMap::new();

        // Explicit override wins the first probe slot.
        let with_override: Vec<String> = build_models_probe_candidates(
            AgentKind::Claude,
            "https://api.deepseek.com/anthropic",
            &empty,
            Some("https://api.deepseek.com/models"),
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(with_override[0], "https://api.deepseek.com/models");
        assert!(with_override
            .iter()
            .any(|u| u == "https://api.deepseek.com/anthropic/v1/models"));

        // Blank override is ignored and the primary probe stays first.
        let blank_override: Vec<String> = build_models_probe_candidates(
            AgentKind::Claude,
            "https://api.deepseek.com/anthropic",
            &empty,
            Some("   "),
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(
            blank_override[0],
            "https://api.deepseek.com/anthropic/v1/models"
        );

        // Volcengine Agent Plan v3 (new suffix): stripped + trimmed fallbacks.
        let volces: Vec<String> = build_models_probe_candidates(
            AgentKind::Codex,
            "https://ark.example.test/api/plan/v3",
            &empty,
            None,
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert!(volces
            .iter()
            .any(|u| u == "https://ark.example.test/api/plan/v3/models"));
        assert!(volces
            .iter()
            .any(|u| u == "https://ark.example.test/v1/models"));
        assert!(volces
            .iter()
            .any(|u| u == "https://ark.example.test/models"));

        // OpenCode Go endpoint ends with /v1 -> direct /models probe first.
        let zen_go: Vec<String> = build_models_probe_candidates(
            AgentKind::Codex,
            "https://opencode.example.test/zen/go/v1",
            &empty,
            None,
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(zen_go[0], "https://opencode.example.test/zen/go/v1/models");
        assert!(zen_go
            .iter()
            .any(|u| u == "https://opencode.example.test/v1/models"));
        assert!(zen_go
            .iter()
            .any(|u| u == "https://opencode.example.test/models"));

        // Bare /zen suffix probes the /zen/v1/models endpoint first.
        let zen: Vec<String> = build_models_probe_candidates(
            AgentKind::Pi,
            "https://opencode.example.test/zen",
            &empty,
            None,
        )
        .into_iter()
        .map(|(u, _)| u)
        .collect();
        assert_eq!(zen[0], "https://opencode.example.test/zen/v1/models");
        assert!(zen
            .iter()
            .any(|u| u == "https://opencode.example.test/models"));
    }

    #[test]
    fn sanitize_provider_options_allows_new_model_capability_keys() {
        let keys = [
            "piModelConfigs",
            "opencodeModelConfigs",
            "kimiModelConfigs",
            "copilotModelConfigs",
            "piNativeBuiltin",
            "piDisplayName",
            "opencodeNpm",
            "opencodeSetCacheKey",
            "copilotProviderId",
            "copilotProviderType",
            "copilotWireApi",
            "claudeMaxContextTokens",
            "claudeAutoCompactWindow",
        ];
        let input: HashMap<String, String> = keys
            .iter()
            .map(|k| (k.to_string(), "value".to_string()))
            .collect();
        let sanitized = sanitize_provider_options(input);
        for key in keys {
            assert_eq!(
                sanitized.get(key).map(String::as_str),
                Some("value"),
                "key {key} was unexpectedly filtered"
            );
        }
    }

    // ===== 027 S2：单源双向同步映射函数单测 =====

    #[test]
    fn extract_runtime_settings_codex_reads_shared_form_fields() {
        let payload = SecretPayload {
            model: Some(" gpt-5.1-codex ".into()),
            provider_options: HashMap::from([
                ("codexReasoningEffort".to_string(), " high ".to_string()),
                (
                    "codexModelConfigs".to_string(),
                    r#"[{"id":"gpt-5.1-codex","defaultReasoningLevel":"XHigh"},{"slug":"gpt-5","default_reasoning_level":"low"},{"id":"no-level"},{"id":"bad-level","defaultReasoningLevel":"bogus"}]"#.to_string(),
                ),
                ("codexSubagentModel".to_string(), "gpt-5.1-codex-mini".to_string()),
                ("codexSubagentReasoningEffort".to_string(), "medium".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &payload);
        assert_eq!(rt.default_model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(rt.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(rt.subagent_model.as_deref(), Some("gpt-5.1-codex-mini"));
        assert_eq!(rt.subagent_thinking_level.as_deref(), Some("medium"));
        assert_eq!(
            rt.model_thinking_levels
                .get("gpt-5.1-codex")
                .map(String::as_str),
            Some("xhigh")
        );
        assert_eq!(
            rt.model_thinking_levels.get("gpt-5").map(String::as_str),
            Some("low")
        );
        assert!(!rt.model_thinking_levels.contains_key("no-level"));
        assert!(!rt.model_thinking_levels.contains_key("bad-level"));
        // Codex 表单不管辖的字段保持默认。
        assert_eq!(rt.auto_compact_trigger_tokens, None);
        assert_eq!(rt.auto_compact_enabled, None);
        assert!(rt.model_compact_overrides.is_empty());

        // Clear 开关（两种拼写、两种大小写风格）清空子代理槽位。
        let cleared = SecretPayload {
            model: Some("gpt-5.1-codex".into()),
            provider_options: HashMap::from([
                ("codexSubagentModelClear".to_string(), "TRUE".to_string()),
                (
                    "codexSubagentReasoningEffort".to_string(),
                    "low".to_string(),
                ),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &cleared);
        assert_eq!(rt.subagent_model, None);
        assert_eq!(rt.subagent_thinking_level, None);

        let generic_cleared = SecretPayload {
            provider_options: HashMap::from([
                ("subagentModelClear".to_string(), "true".to_string()),
                (
                    "codexSubagentReasoningEffortClear".to_string(),
                    "true".to_string(),
                ),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &generic_cleared);
        assert_eq!(rt.subagent_model, None);
        assert_eq!(rt.subagent_thinking_level, None);
    }

    #[test]
    fn extract_runtime_settings_claude_pi_opencode_grok_shared_fields() {
        // Claude：通用别名子代理模型 + 合法 Compact 窗口。
        let claude = SecretPayload {
            model: Some("claude-sonnet-4-5".into()),
            provider_options: HashMap::from([
                ("subagentModel".to_string(), "claude-haiku-4-5".to_string()),
                ("claudeAutoCompactWindow".to_string(), "600000".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Claude, &claude);
        assert_eq!(rt.default_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(rt.subagent_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(rt.auto_compact_trigger_tokens, Some(600_000));
        assert_eq!(rt.default_thinking_level, None);

        // 低于 100000 下限的窗口被丢弃。
        let low_window = SecretPayload {
            provider_options: HashMap::from([(
                "claudeAutoCompactWindow".to_string(),
                "50000".to_string(),
            )]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Claude, &low_window);
        assert_eq!(rt.auto_compact_trigger_tokens, None);

        // Pi / OMP / OpenCode / Grok：双键同现时的优先序各不相同；
        // 仅精确 "true" 生效清空。
        for (agent, prefixed, expected) in [
            (AgentKind::Pi, "piSubagentModel", "generic-model"),
            (AgentKind::Omp, "piSubagentModel", "generic-model"),
            (
                AgentKind::Opencode,
                "opencodeSubagentModel",
                "explore-model",
            ),
            (AgentKind::Grok, "grokSubagentModel", "explore-model"),
        ] {
            let payload = SecretPayload {
                provider_options: HashMap::from([
                    (prefixed.to_string(), "explore-model".to_string()),
                    ("subagentModel".to_string(), "generic-model".to_string()),
                ]),
                ..Default::default()
            };
            let rt = extract_runtime_settings_from_payload(agent, &payload);
            // 030·Y6：Pi/OMP 标准键 `subagentModel` 优先于旧别名
            // `piSubagentModel`（与 overlay 写入序及前端 `subagentFieldFor`
            // 一致）；OpenCode/Grok 仍前缀键优先。
            assert_eq!(rt.subagent_model.as_deref(), Some(expected), "{agent}");

            let cleared = SecretPayload {
                provider_options: HashMap::from([
                    ("subagentModelClear".to_string(), "true".to_string()),
                    (prefixed.to_string(), "stale".to_string()),
                ]),
                ..Default::default()
            };
            let rt = extract_runtime_settings_from_payload(agent, &cleared);
            assert_eq!(rt.subagent_model, None, "{agent}");

            // 非 "true"（如 "True"）不清空——与 provider 语义一致。
            let truthy = SecretPayload {
                provider_options: HashMap::from([
                    ("subagentModelClear".to_string(), "True".to_string()),
                    (prefixed.to_string(), "kept".to_string()),
                ]),
                ..Default::default()
            };
            let rt = extract_runtime_settings_from_payload(agent, &truthy);
            assert_eq!(rt.subagent_model.as_deref(), Some("kept"), "{agent}");
        }
    }

    #[test]
    fn merge_api_payload_preserves_non_form_fields_and_claude_window_without_key() {
        let existing = ProfileRuntimeSettings {
            default_model: Some("old-model".into()),
            default_thinking_level: Some("low".into()),
            model_thinking_levels: HashMap::from([("gpt-5".to_string(), "high".to_string())]),
            subagent_model: Some("old-sub".into()),
            subagent_thinking_level: Some("low".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_keep_recent_tokens: Some(20_000),
            model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 200_000)]),
            ..Default::default()
        };

        // Codex：表单管辖字段被覆盖；Compact / keep-recent / per-model compact 保留。
        let codex_payload = SecretPayload {
            model: Some("gpt-5.1-codex".into()),
            provider_options: HashMap::from([
                ("codexReasoningEffort".to_string(), "high".to_string()),
                (
                    "codexSubagentModel".to_string(),
                    "gpt-5.1-codex-mini".to_string(),
                ),
                (
                    "codexSubagentReasoningEffort".to_string(),
                    "medium".to_string(),
                ),
                (
                    "codexModelConfigs".to_string(),
                    r#"[{"id":"gpt-5","defaultReasoningLevel":"low"}]"#.to_string(),
                ),
            ]),
            ..Default::default()
        };
        let merged = merge_api_payload_into_runtime_settings(
            AgentKind::Codex,
            &codex_payload,
            Some(existing.clone()),
        );
        assert_eq!(merged.default_model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(merged.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(merged.subagent_model.as_deref(), Some("gpt-5.1-codex-mini"));
        assert_eq!(merged.subagent_thinking_level.as_deref(), Some("medium"));
        assert_eq!(
            merged
                .model_thinking_levels
                .get("gpt-5")
                .map(String::as_str),
            Some("low")
        );
        assert_eq!(merged.auto_compact_enabled, Some(true));
        assert_eq!(merged.auto_compact_trigger_tokens, Some(600_000));
        assert_eq!(merged.auto_compact_keep_recent_tokens, Some(20_000));
        assert_eq!(
            merged.model_compact_overrides.get("glm-5.4"),
            Some(&200_000)
        );

        // Claude：无 claudeAutoCompactWindow 键时保留 existing 的 Compact 窗口。
        let claude_payload = SecretPayload {
            model: Some("claude-sonnet-4-5".into()),
            provider_options: HashMap::from([(
                "claudeSubagentModel".to_string(),
                "claude-haiku-4-5".to_string(),
            )]),
            ..Default::default()
        };
        let merged = merge_api_payload_into_runtime_settings(
            AgentKind::Claude,
            &claude_payload,
            Some(existing.clone()),
        );
        assert_eq!(merged.default_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(merged.subagent_model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(merged.auto_compact_trigger_tokens, Some(600_000));
        assert_eq!(merged.auto_compact_enabled, Some(true));
        assert_eq!(
            merged.model_compact_overrides.get("glm-5.4"),
            Some(&200_000)
        );

        // Claude：携带 claudeAutoCompactWindow 时同步（非法值 -> None）。
        let with_window = SecretPayload {
            provider_options: HashMap::from([(
                "claudeAutoCompactWindow".to_string(),
                "50000".to_string(),
            )]),
            ..Default::default()
        };
        let merged = merge_api_payload_into_runtime_settings(
            AgentKind::Claude,
            &with_window,
            Some(existing),
        );
        assert_eq!(merged.auto_compact_trigger_tokens, None);
    }

    #[test]
    fn overlay_view_projects_codex_configs_claude_window_and_none_clears() {
        // Codex：Some 投影 + codexModelConfigs 逐条目 defaultReasoningLevel 同步。
        let rt = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1-codex".into()),
            default_thinking_level: Some("xhigh".into()),
            model_thinking_levels: HashMap::from([
                ("gpt-5.1-codex".to_string(), "high".to_string()),
                ("gpt-5".to_string(), "medium".to_string()),
            ]),
            subagent_model: Some("gpt-5.1-codex-mini".into()),
            subagent_thinking_level: Some("medium".into()),
            ..Default::default()
        };
        let mut model = Some("stale-model".into());
        let mut opts = HashMap::from([
            ("codexSubagentModelClear".to_string(), "true".to_string()),
            ("codexReasoningEffort".to_string(), "low".to_string()),
            (
                "codexModelConfigs".to_string(),
                r#"[{"id":"gpt-5.1-codex","defaultReasoningLevel":"low","keep":"me"},{"slug":"gpt-5","default_reasoning_level":"stale"},{"id":"other"}]"#.to_string(),
            ),
        ]);
        apply_runtime_settings_overlay_to_api_view(AgentKind::Codex, &rt, &mut model, &mut opts);
        assert_eq!(model.as_deref(), Some("gpt-5.1-codex"));
        assert_eq!(
            opts.get("codexSubagentModel").map(String::as_str),
            Some("gpt-5.1-codex-mini")
        );
        assert!(!opts.contains_key("codexSubagentModelClear"));
        assert!(!opts.contains_key("subagentModel"));
        assert_eq!(
            opts.get("codexReasoningEffort").map(String::as_str),
            Some("xhigh")
        );
        assert_eq!(
            opts.get("codexSubagentReasoningEffort").map(String::as_str),
            Some("medium")
        );
        let configs: Value = serde_json::from_str(opts.get("codexModelConfigs").unwrap()).unwrap();
        assert_eq!(configs[0]["id"], "gpt-5.1-codex");
        assert_eq!(configs[0]["defaultReasoningLevel"], "high");
        assert_eq!(configs[0]["keep"], "me");
        assert_eq!(configs[1]["slug"], "gpt-5");
        assert_eq!(configs[1]["defaultReasoningLevel"], "medium");
        assert!(configs[2].get("defaultReasoningLevel").is_none());

        // Codex：None 投影清空视图键；非 Codex 键不受影响。
        let cleared = ProfileRuntimeSettings::default();
        let mut model = Some("m".into());
        let mut opts = HashMap::from([
            ("codexSubagentModel".to_string(), "sub".to_string()),
            (
                "codexSubagentReasoningEffort".to_string(),
                "low".to_string(),
            ),
            ("codexReasoningEffort".to_string(), "low".to_string()),
            ("claudeAutoCompactWindow".to_string(), "600000".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(
            AgentKind::Codex,
            &cleared,
            &mut model,
            &mut opts,
        );
        assert_eq!(model, None);
        assert!(!opts.contains_key("codexSubagentModel"));
        assert!(!opts.contains_key("codexSubagentReasoningEffort"));
        assert!(!opts.contains_key("codexReasoningEffort"));
        assert_eq!(
            opts.get("claudeAutoCompactWindow").map(String::as_str),
            Some("600000")
        );

        // Claude：窗口 Some 写字符串、None 删键。
        let claude_rt = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4-5".into()),
            subagent_model: Some("claude-haiku-4-5".into()),
            auto_compact_trigger_tokens: Some(600_000),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::new();
        apply_runtime_settings_overlay_to_api_view(
            AgentKind::Claude,
            &claude_rt,
            &mut model,
            &mut opts,
        );
        assert_eq!(model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            opts.get("claudeSubagentModel").map(String::as_str),
            Some("claude-haiku-4-5")
        );
        assert_eq!(
            opts.get("claudeAutoCompactWindow").map(String::as_str),
            Some("600000")
        );

        let cleared_claude = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: None,
            ..Default::default()
        };
        let mut model = Some("keep-empty".into());
        let mut opts =
            HashMap::from([("claudeAutoCompactWindow".to_string(), "600000".to_string())]);
        apply_runtime_settings_overlay_to_api_view(
            AgentKind::Claude,
            &cleared_claude,
            &mut model,
            &mut opts,
        );
        assert_eq!(model, None);
        assert!(!opts.contains_key("claudeAutoCompactWindow"));
        assert!(!opts.contains_key("claudeSubagentModel"));
    }

    #[test]
    fn overlay_pi_omp_projects_frontend_subagent_key_without_alias_drift() {
        // Stage-029 S1：Pi/OMP 投影键与 ProfileFormModal `subagentFieldFor`
        // 一致（subagentModel）；Some 分支清理旧别名 piSubagentModel 时绝不
        // 能把刚写入的 subagentModel remove 掉。
        for agent in [AgentKind::Pi, AgentKind::Omp] {
            let rt = ProfileRuntimeSettings {
                default_model: Some("pi-default".into()),
                subagent_model: Some("pi-sub-new".into()),
                ..Default::default()
            };
            let mut model = None;
            let mut opts = HashMap::from([
                ("piSubagentModel".to_string(), "stale-alias".to_string()),
                ("subagentModelClear".to_string(), "true".to_string()),
            ]);
            apply_runtime_settings_overlay_to_api_view(agent, &rt, &mut model, &mut opts);
            assert_eq!(model.as_deref(), Some("pi-default"), "{agent}");
            assert_eq!(
                opts.get("subagentModel").map(String::as_str),
                Some("pi-sub-new"),
                "{agent}"
            );
            assert!(!opts.contains_key("piSubagentModel"), "{agent}");
            assert!(!opts.contains_key("subagentModelClear"), "{agent}");

            // None 分支：通用键与旧别名一并移除。
            let mut model = Some("pi-default".into());
            let mut opts = HashMap::from([
                ("subagentModel".to_string(), "stale".to_string()),
                ("piSubagentModel".to_string(), "stale-alias".to_string()),
            ]);
            apply_runtime_settings_overlay_to_api_view(
                agent,
                &ProfileRuntimeSettings::default(),
                &mut model,
                &mut opts,
            );
            assert_eq!(model, None, "{agent}");
            assert!(!opts.contains_key("subagentModel"), "{agent}");
            assert!(!opts.contains_key("piSubagentModel"), "{agent}");
        }

        // 非 Pi/OMP（OpenCode 代表）：Some 分支清理通用 subagentModel 别名，
        // 平台键精确命中。
        let rt = ProfileRuntimeSettings {
            default_model: Some("oc-default".into()),
            subagent_model: Some("oc-sub".into()),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::from([
            ("subagentModel".to_string(), "generic-stale".to_string()),
            ("subagentModelClear".to_string(), "true".to_string()),
            ("piSubagentModel".to_string(), "stale-alias".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(AgentKind::Opencode, &rt, &mut model, &mut opts);
        assert_eq!(model.as_deref(), Some("oc-default"));
        assert_eq!(
            opts.get("opencodeSubagentModel").map(String::as_str),
            Some("oc-sub")
        );
        assert!(!opts.contains_key("subagentModel"));
        assert!(!opts.contains_key("subagentModelClear"));
    }

    #[test]
    fn codex_models_cache_and_host_config_parsers_work() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-5.1-codex-max","display_name":"GPT-5.1 Codex Max","context_window":400000,"supported_reasoning_levels":["low","medium","high","xhigh"]},
                {"id":"gpt-5.1","display_name":"GPT-5.1","supported_reasoning_levels":[{"effort":"medium","description":"balanced"}]},
                {"slug":"dup","context_window":1},
                {"slug":"dup","context_window":2},
                {"display_name":"no-id"}
            ]}"#,
        )
        .unwrap();
        let models = codex_models_from_cache(home);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gpt-5.1-codex-max");
        assert_eq!(models[0].name.as_deref(), Some("GPT-5.1 Codex Max"));
        assert_eq!(models[0].context_window, Some(400_000));
        assert_eq!(
            models[0].reasoning_levels.as_deref(),
            Some(
                [
                    "low".to_string(),
                    "medium".to_string(),
                    "high".to_string(),
                    "xhigh".to_string()
                ]
                .as_slice()
            )
        );
        assert_eq!(models[1].id, "gpt-5.1");
        assert_eq!(
            models[1].reasoning_levels.as_deref(),
            Some(["medium".to_string()].as_slice())
        );
        assert_eq!(models[2].context_window, Some(1));

        // 缺失文件 -> 空（调用方回落官方内置列表）。
        assert!(codex_models_from_cache(tmp.path().join("nope").as_path()).is_empty());

        // Pi 宿主 models.json 解析。
        std::fs::create_dir_all(home.join(".pi/agent")).unwrap();
        std::fs::write(
            home.join(".pi/agent/models.json"),
            r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.3","name":"GLM","contextWindow":200000}]}}}"#,
        )
        .unwrap();
        let pi_models = pi_host_file_models(home, AgentKind::Pi);
        assert_eq!(pi_models.len(), 1);
        assert_eq!(pi_models[0].id, "glm-5.3");
        assert_eq!(pi_models[0].context_window, Some(200_000));
        assert!(pi_host_file_models(home, AgentKind::Omp).is_empty());

        // CLI 表格解析（模型 ID 在首列；跳过表头/分隔线/纯数字行）。
        let table = "Model                Context\nglm-5.3              200000\nclaude-opus-4-5      -\n---\n123456\n";
        let parsed = parse_cli_model_table(table);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "glm-5.3");
        assert_eq!(parsed[0].context_window, Some(200_000));
        assert_eq!(parsed[1].id, "claude-opus-4-5");
        assert_eq!(parsed[1].context_window, None);

        // 宿主配置文件：Claude settings.json / OpenCode opencode.json / Grok config.toml。
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::write(
            home.join(".claude/settings.json"),
            r#"{"model":"claude-opus-4-5","modelSettings":{"glm-5.4":{"autoCompactWindow":200000}}}"#,
        )
        .unwrap();
        let claude_models = host_config_models(home, AgentKind::Claude);
        assert_eq!(claude_models.len(), 2);
        assert_eq!(claude_models[0].id, "claude-opus-4-5");
        assert_eq!(claude_models[1].id, "glm-5.4");

        std::fs::create_dir_all(home.join(".config/opencode")).unwrap();
        std::fs::write(
            home.join(".config/opencode/opencode.json"),
            r#"{"model":"zhipu/glm-4.6","provider":{"zhipu":{"models":{"glm-4.6":{},"glm-5":{}}}}}"#,
        )
        .unwrap();
        let oc_models = host_config_models(home, AgentKind::Opencode);
        assert_eq!(oc_models.len(), 2);
        assert_eq!(oc_models[0].id, "glm-4.6");
        assert_eq!(oc_models[1].id, "glm-5");

        std::fs::create_dir_all(home.join(".grok")).unwrap();
        std::fs::write(
            home.join(".grok/config.toml"),
            "model = \"grok-4.7\"\n\n[subagents.models]\nexplore = \"grok-4\"\n",
        )
        .unwrap();
        let grok_models = host_config_models(home, AgentKind::Grok);
        assert_eq!(grok_models.len(), 2);
        assert_eq!(grok_models[0].id, "grok-4.7");
        assert_eq!(grok_models[1].id, "grok-4");
    }

    #[test]
    fn enabled_models_extract_and_overlay_follow_stage028_rules() {
        // 提取：Pi = configs 顺序 + 回落默认模型；Claude/Grok 绝不提取。
        let pi_payload = SecretPayload {
            model: Some("pi-default".into()),
            provider_options: HashMap::from([(
                "piModelConfigs".to_string(),
                r#"[{"id":"pi-keep","name":"Keep"},{"id":"pi-extra"}]"#.to_string(),
            )]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Pi, &pi_payload);
        let ids: Vec<&str> = rt
            .enabled_models
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, vec!["pi-keep", "pi-extra", "pi-default"]);
        let claude_payload = SecretPayload {
            provider_options: HashMap::from([(
                "claudeSonnetModel".to_string(),
                "sonnet-a".to_string(),
            )]),
            ..Default::default()
        };
        assert!(
            extract_runtime_settings_from_payload(AgentKind::Claude, &claude_payload)
                .enabled_models
                .is_none()
        );
        let grok_payload = SecretPayload {
            model: Some("grok-4".into()),
            ..Default::default()
        };
        assert!(
            extract_runtime_settings_from_payload(AgentKind::Grok, &grok_payload)
                .enabled_models
                .is_none()
        );

        // 合并：表单增删模型后运行配置立即同步；Claude 保持 existing。
        let existing = ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "stale".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let merged = merge_api_payload_into_runtime_settings(
            AgentKind::Opencode,
            &SecretPayload {
                provider_options: HashMap::from([(
                    "opencodeModelConfigs".to_string(),
                    r#"[{"id":"oc-keep"}]"#.to_string(),
                )]),
                ..Default::default()
            },
            Some(existing.clone()),
        );
        let merged_ids: Vec<&str> = merged
            .enabled_models
            .as_ref()
            .unwrap()
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(merged_ids, vec!["oc-keep"]);
        let claude_merged = merge_api_payload_into_runtime_settings(
            AgentKind::Claude,
            &SecretPayload::default(),
            Some(existing),
        );
        assert_eq!(
            claude_merged.enabled_models.as_ref().unwrap()[0].id,
            "stale"
        );

        // 投影：OpenCode 保留原完整对象、新增补标准对象、已删移除。
        let rt = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "oc-new".into(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "oc-keep".into(),
                    name: Some("Renamed".into()),
                    context_window: Some(300_000),
                    reasoning_levels: None,
                },
            ]),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::from([(
            "opencodeModelConfigs".to_string(),
            r#"[{"id":"oc-keep","name":"Old","extra":"x"},{"id":"oc-gone"}]"#.to_string(),
        )]);
        apply_runtime_settings_overlay_to_api_view(AgentKind::Opencode, &rt, &mut model, &mut opts);
        let configs: Value =
            serde_json::from_str(opts.get("opencodeModelConfigs").unwrap()).unwrap();
        assert_eq!(
            configs,
            json!([
                {"id": "oc-new"},
                {"id": "oc-keep", "name": "Old", "extra": "x"}
            ])
        );

        // 投影：Claude 结构性零触碰 —— 即使快照有 enabledModels（不可能持久化，
        // 但纯函数必须自我防护），4 个映射槽位与其它 Claude 键原样保留，
        // 也绝不新建任何 *ModelConfigs 数组键。
        let claude_rt = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: Some(600_000),
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-4.7".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::from([
            ("claudeHaikuModel".to_string(), "haiku-a".to_string()),
            ("claudeSonnetModel".to_string(), "sonnet-a".to_string()),
            ("claudeOpusModel".to_string(), "opus-a".to_string()),
            ("claudeFableModel".to_string(), "fable-a".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(
            AgentKind::Claude,
            &claude_rt,
            &mut model,
            &mut opts,
        );
        assert_eq!(
            opts.get("claudeHaikuModel").map(String::as_str),
            Some("haiku-a")
        );
        assert_eq!(
            opts.get("claudeSonnetModel").map(String::as_str),
            Some("sonnet-a")
        );
        assert_eq!(
            opts.get("claudeOpusModel").map(String::as_str),
            Some("opus-a")
        );
        assert_eq!(
            opts.get("claudeFableModel").map(String::as_str),
            Some("fable-a")
        );
        assert_eq!(
            opts.get("claudeAutoCompactWindow").map(String::as_str),
            Some("600000")
        );
        assert!(!opts.contains_key("piModelConfigs"));
        assert!(!opts.contains_key("codexModelConfigs"));
        assert!(!opts.contains_key("opencodeModelConfigs"));
    }

    /// C015 裁决 A：27 行真实 `agy models` 输出（tab 分隔，逐字取自契约切片，
    /// 一字不改）—— 基座聚合单测唯一输入。零真实 agy 进程 / 零网络。
    const AGY_MODELS_27_LINES: &str = r#"gemini-4-neon-high	Gemini 4 Neon (High)
gemini-4-neon-xhigh	Gemini 4 Neon (XHigh)
gemini-4-neon-medium	Gemini 4 Neon (Medium)
gemini-4-neon-low	Gemini 4 Neon (Low)
gemini-4-carbon-medium	Gemini 4 Carbon (Medium)
gemini-4-carbon-high	Gemini 4 Carbon (High)
gemini-4-carbon-low	Gemini 4 Carbon (Low)
gemini-4-argon-medium	Gemini 4 Argon (Medium)
gemini-4-argon-high	Gemini 4 Argon (High)
gemini-4-argon-low	Gemini 4 Argon (Low)
gemini-4-hydrogen-high	Gemini 4 Hydrogen (High)
gemini-4-hydrogen-xhigh	Gemini 4 Hydrogen (XHigh)
gemini-4-hydrogen-medium	Gemini 4 Hydrogen (Medium)
gemini-4-hydrogen-low	Gemini 4 Hydrogen (Low)
gemini-pro-orchestrator-neon	Orchestrator (Neon)
gemini-pro-orchestrator	Orchestrator (Carbon)
gemini-pro-orchestrator-argon	Orchestrator (Argon)
gemini-3.8-flash-high	Gemini 3.8 Flash (High)
gemini-3.8-flash-medium	Gemini 3.8 Flash (Medium)
gemini-3.8-flash-low	Gemini 3.8 Flash (Low)
claude-opus-5-5-low	Claude Opus 5.5 (Low)
claude-opus-5-5-medium	Claude Opus 5.5 (Medium)
claude-opus-5-5-high	Claude Opus 5.5 (High)
claude-sonnet-5-5-low	Claude Sonnet 5.5 (Low)
claude-sonnet-5-5-medium	Claude Sonnet 5.5 (Medium)
claude-sonnet-5-5-high	Claude Sonnet 5.5 (High)
gpt-oss-120b-medium	GPT-OSS 120B (Medium)"#;

    /// C015 裁决 A / S8a I-204 期望表逐条断言：27 行样本 → 恰好 9 条基座
    /// （3 个 Orchestrator 变体在面板侧合成为单条规范项），顺序 = 首次出现，
    /// `id`/`name`/`reasoning_levels` 全部精确；档位按
    /// low→medium→high→xhigh→max 阶梯序；`gpt-oss-120b` 仅 `["medium"]`；
    /// Orchestrator 为显式 `Some([])`（非 `None`，前端据此显「无可用档位」）。
    #[test]
    fn parse_agy_models_table_aggregates_27_line_sample_into_11_bases() {
        let options = parse_agy_models_table(AGY_MODELS_27_LINES);
        assert_eq!(options.len(), 9, "exactly 9 bases: {options:?}");
        // 期望表 #1：gemini-4-neon，4 档阶梯序。
        assert_eq!(
            options[0],
            RuntimeModelOption {
                id: "gemini-4-neon".into(),
                name: Some("Gemini 4 Neon".into()),
                context_window: None,
                reasoning_levels: Some(vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into()
                ]),
            }
        );
        // 期望表 #2：gemini-4-carbon，3 档。
        assert_eq!(
            options[1],
            RuntimeModelOption {
                id: "gemini-4-carbon".into(),
                name: Some("Gemini 4 Carbon".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #3：gemini-4-argon，3 档。
        assert_eq!(
            options[2],
            RuntimeModelOption {
                id: "gemini-4-argon".into(),
                name: Some("Gemini 4 Argon".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #4：gemini-4-hydrogen，4 档。
        assert_eq!(
            options[3],
            RuntimeModelOption {
                id: "gemini-4-hydrogen".into(),
                name: Some("Gemini 4 Hydrogen".into()),
                context_window: None,
                reasoning_levels: Some(vec![
                    "low".into(),
                    "medium".into(),
                    "high".into(),
                    "xhigh".into()
                ]),
            }
        );
        // 期望表 #5：3 个 Orchestrator 变体（Neon/Carbon/Argon）合成单条规范项，
        // 落在首个变体原位置；显式 Some([]) 非 None。
        assert_eq!(
            options[4],
            RuntimeModelOption {
                id: "gemini-pro-orchestrator".into(),
                name: Some("Orchestrator".into()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            }
        );
        // 期望表 #6：gemini-3.8-flash，3 档。
        assert_eq!(
            options[5],
            RuntimeModelOption {
                id: "gemini-3.8-flash".into(),
                name: Some("Gemini 3.8 Flash".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #7：claude-opus-5-5，3 档。
        assert_eq!(
            options[6],
            RuntimeModelOption {
                id: "claude-opus-5-5".into(),
                name: Some("Claude Opus 5.5".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #8：claude-sonnet-5-5，3 档。
        assert_eq!(
            options[7],
            RuntimeModelOption {
                id: "claude-sonnet-5-5".into(),
                name: Some("Claude Sonnet 5.5".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #9：gpt-oss-120b，仅 ["medium"]。
        assert_eq!(
            options[8],
            RuntimeModelOption {
                id: "gpt-oss-120b".into(),
                name: Some("GPT-OSS 120B".into()),
                context_window: None,
                reasoning_levels: Some(vec!["medium".into()]),
            }
        );
    }

    /// 跳空行 / `Fetching available models` / 无 `\t` 行；同名基座（忽略大小
    /// 写）归并后补齐缺失 name；`-{effort}` 忽略大小写尾缀剥离；档位终序按
    /// 阶梯 low→medium→high→xhigh→max。
    #[test]
    fn parse_agy_models_table_skips_noise_and_merges_case_insensitively() {
        let stdout = "Fetching available models...\n\nno tab line here\n\
                      gemini-x-high\tGemini X (High)\n\
                      GEMINI-X\t\n\
                      gemini-x-medium\tGemini X (Medium)\n";
        let options = parse_agy_models_table(stdout);
        assert_eq!(options.len(), 1, "merged into one base: {options:?}");
        assert_eq!(options[0].id, "gemini-x");
        assert_eq!(options[0].name.as_deref(), Some("Gemini X"));
        assert_eq!(
            options[0].reasoning_levels.as_deref(),
            Some(["medium".to_string(), "high".to_string()].as_slice())
        );
    }

    /// 088 S8 / D2.3（红线 8）/ S8a I-204：Antigravity 内置兑底由
    /// `config/agents/agy.toml` `[models.fallback]` 声明（8 条、按 order），
    /// 面板侧把 3 个 Orchestrator 变体合成为单条规范项（8 → 6 条）。
    #[test]
    fn official_runtime_model_options_antigravity_curated_eight_bases() {
        let options = official_runtime_model_options(AgentKind::Antigravity);
        assert_eq!(options.len(), 6, "exactly 6 bases after orchestrator collapse: {options:?}");
        let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-pro-orchestrator",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
            ]
        );
        assert_eq!(options[0].name.as_deref(), Some("Gemini 4 Neon"));
        assert_eq!(
            options[0].reasoning_levels.as_deref(),
            Some(
                ["low", "medium", "high", "xhigh"]
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
        // 3 个 Orchestrator 变体合并为单条规范项，显式 Some([])，绝不回落 None。
        assert_eq!(options[3].name.as_deref(), Some("Orchestrator"));
        assert_eq!(options[3].reasoning_levels.as_deref(), Some([].as_slice()));
        assert_eq!(options[5].name.as_deref(), Some("Claude Sonnet 5.5"));
        assert_eq!(
            options[5].reasoning_levels.as_deref(),
            Some(
                ["low", "medium", "high"]
                    .iter()
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
        // 接缝自证：全部显式 Some（有档位阶梯或显式空）。
        assert!(options.iter().all(|o| o.reasoning_levels.is_some()));
    }

    /// S8a / I-204：历史已落盘的 Orchestrator 变体（旧 id 或展示名）在
    /// 读取/校验端全部归一为规范 id，判为有效、不误报过时、不被静默清空。
    #[test]
    fn agy_orchestrator_variants_stay_valid_for_stale_and_cache_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let profile_id = "agy-orch-compat-i204";
        let fresh_models = vec![RuntimeModelOption {
            id: "gemini-pro-orchestrator".to_string(),
            name: Some("Orchestrator".to_string()),
            context_window: None,
            reasoning_levels: Some(Vec::new()),
        }];
        agy_models_cache_write(profile_id, &fresh_models);

        assert_eq!(
            canonicalize_agy_model_id("gemini-pro-orchestrator-neon"),
            "gemini-pro-orchestrator"
        );
        assert_eq!(
            canonicalize_agy_model_id("gemini-pro-orchestrator-argon"),
            "gemini-pro-orchestrator"
        );
        assert_eq!(
            canonicalize_agy_model_id("Orchestrator (Neon)"),
            "gemini-pro-orchestrator"
        );

        for raw in [
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
            "gemini-pro-orchestrator-argon",
            "Orchestrator",
            "Orchestrator (Neon)",
            "Orchestrator (Carbon)",
            "Orchestrator (Argon)",
            "GEMINI-PRO-ORCHESTRATOR-NEON",
        ] {
            let (warning, suggested) = detect_stale_agy_model(Some(raw), &fresh_models, false);
            assert!(warning.is_none(), "{raw} must not be stale: {warning:?}");
            assert!(suggested.is_empty());
            assert!(
                is_agy_model_valid_in_cache(Some(&data_dir), profile_id, None, raw),
                "{raw} must stay valid in cache"
            );
        }

        // 非 Orchestrator 的过时模型仍照常报警/判无效（零回归）。
        assert!(
            detect_stale_agy_model(Some("gemini-2.5-pro"), &fresh_models, false)
                .0
                .is_some()
        );
        assert!(!is_agy_model_valid_in_cache(
            Some(&data_dir),
            profile_id,
            None,
            "gemini-2.5-pro"
        ));
    }

    /// S8a / I-204：升级前落盘的旧磁盘缓存 / DB 持久化缓存返回时自动归一，
    /// 面板列表不再残留 3 个 Orchestrator 变体。
    #[test]
    fn resolve_agy_models_with_meta_collapses_legacy_orchestrator_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let legacy = vec![
            RuntimeModelOption {
                id: "gemini-4-neon".to_string(),
                name: Some("Gemini 4 Neon".to_string()),
                context_window: None,
                reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-neon".to_string(),
                name: Some("Orchestrator (Neon)".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator".to_string(),
                name: Some("Orchestrator (Carbon)".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-argon".to_string(),
                name: Some("Orchestrator (Argon)".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
            RuntimeModelOption {
                id: "claude-opus-5-5".to_string(),
                name: Some("Claude Opus 5.5".to_string()),
                context_window: None,
                reasoning_levels: Some(vec!["low".to_string()]),
            },
        ];
        agy_disk_cache_write(&data_dir, &legacy).unwrap();
        let disk_summary = d3_summary(
            "agy-orch-disk-i204",
            AgentKind::Antigravity,
            AuthKind::OAuth,
        );
        let (models, is_fallback, cached_at, _) =
            resolve_agy_models_with_meta(Some(&data_dir), &disk_summary, None);
        assert!(!is_fallback);
        assert!(cached_at.is_some());
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "gemini-4-neon",
                "gemini-pro-orchestrator",
                "claude-opus-5-5"
            ]
        );
        assert_eq!(models[1].name.as_deref(), Some("Orchestrator"));
        assert_eq!(models[1].reasoning_levels.as_deref(), Some([].as_slice()));

        // DB 持久化缓存（`cached_models_json`）通道同样归一。
        std::fs::remove_file(agy_disk_cache_path(&data_dir)).unwrap();
        let persisted_summary = d3_summary(
            "agy-orch-persisted-i204",
            AgentKind::Antigravity,
            AuthKind::OAuth,
        );
        let (models, is_fallback, cached_at, _) = resolve_agy_models_with_meta(
            Some(&data_dir),
            &persisted_summary,
            Some(legacy),
        );
        assert!(!is_fallback);
        assert!(cached_at.is_none());
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "gemini-4-neon",
                "gemini-pro-orchestrator",
                "claude-opus-5-5"
            ]
        );
    }

    /// S8a / I-204：保存 `default_model = "gemini-pro-orchestrator"` 后，
    /// `settings.json.model` 必须是 `agy` 实际认的展示名 `Orchestrator (Carbon)`
    /// —— 旧缓存残留的 `Orchestrator` / `Orchestrator (Neon/Argon)` 绝不覆盖。
    #[test]
    fn agy_orchestrator_write_uses_actual_agy_display_name() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let profile_id = "agy-orch-write-i204";
        let target_home = tmp.path().join("agy-orch-account");
        std::fs::create_dir_all(&target_home).unwrap();
        let legacy_cache = vec![
            RuntimeModelOption {
                id: "gemini-4-neon".to_string(),
                name: Some("Gemini 4 Neon".to_string()),
                context_window: None,
                reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-neon".to_string(),
                name: Some("Orchestrator (Neon)".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator".to_string(),
                name: Some("Orchestrator".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-argon".to_string(),
                name: Some("Orchestrator (Argon)".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            },
        ];
        agy_models_cache_write(profile_id, &legacy_cache);

        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            target_home.display().to_string(),
        );
        d3_insert_profile(
            &state,
            profile_id,
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &payload,
        );

        let labels = build_agy_model_labels(
            &state.config.data_dir,
            &state.config.user_home,
            Some(profile_id),
            None,
        );
        assert_eq!(
            labels.get(&crate::providers::agy_label_lookup_key(
                "gemini-pro-orchestrator",
                None
            )),
            Some(&"Orchestrator (Carbon)".to_string()),
            "write path must keep the agy-accepted Orchestrator display name"
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
                Json(ProfileRuntimeSettings {
                    default_model: Some("gemini-pro-orchestrator".into()),
                    ..Default::default()
                }),
            ))
            .unwrap_or_else(|e| {
                panic!("valid agy orchestrator rejected: {} ({})", e.message, e.status)
            });

        let settings_path = target_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        let val: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(val["model"], "Orchestrator (Carbon)");
    }

    /// S8a / I-204：从 `settings.json` 读回历史 Orchestrator 变体展示名时，
    /// GET 响应在 profiles.rs 侧归一为规范 id，前端下拉稳定选中 Orchestrator。
    #[test]
    fn get_profile_runtime_settings_normalizes_legacy_orchestrator_echo() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let profile_id = "agy-orch-echo-i204";
        let target_home = tmp.path().join("agy-orch-echo-home");
        let settings_path = target_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, r#"{"model":"Orchestrator (Neon)"}"#).unwrap();

        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            target_home.display().to_string(),
        );
        d3_insert_profile(
            &state,
            profile_id,
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &payload,
        );

        let resp = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(get_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
            ))
            .unwrap_or_else(|e| panic!("agy echo GET failed: {} ({})", e.message, e.status))
            .0;
        assert_eq!(
            resp.runtime_settings.default_model.as_deref(),
            Some("gemini-pro-orchestrator")
        );
        assert!(resp.stale_model_warning.is_none());
        let ids: Vec<&str> = resp
            .available_models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(ids.contains(&"gemini-pro-orchestrator"));
        assert!(!ids.iter().any(|id| id.starts_with("gemini-pro-orchestrator-")));
    }

    /// 039 S1 缓存接缝：注入 profile_id 直写直读（零网络、零真实 `agy`
    /// 进程）；`get_profile_runtime_settings` 对 Antigravity 官方卡优先命中
    /// 缓存（返回注入列表而非内置兑底），未命中卡回落内置 6 条精选。
    #[test]
    fn agy_models_cache_hit_feeds_get_profile_runtime_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let make_state = || AppState {
            config: crate::config::AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(tmp.path().join("home")),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(tmp.path().join("home")),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db: db.clone(),
            crypto: crypto.clone(),
        };
        let hit_id = "agy-cache-hit-039".to_string();
        let miss_id = "agy-cache-miss-039".to_string();
        for id in [&hit_id, &miss_id] {
            db.insert_profile(&ProfileRow {
                summary: ProfileSummary {
                    id: id.clone(),
                    agent: AgentKind::Antigravity,
                    name: format!("agy card {id}"),
                    auth_kind: AuthKind::OAuth,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: false,
                    created_at: "2026-11-27T00:00:00Z".to_string(),
                    updated_at: "2026-11-27T00:00:00Z".to_string(),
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
                encrypted_payload: Vec::new(),
            })
            .unwrap();
        }
        // 注入 profile_id 直写缓存（模拟 refresh-models 非空写入）。
        let cached = vec![RuntimeModelOption {
            id: "cache-only-neon".to_string(),
            name: Some("Cache Only Neon".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
        }];
        agy_models_cache_write(&hit_id, &cached);
        assert_eq!(agy_models_cache_read(&hit_id), cached);
        assert!(agy_models_cache_read("agy-never-written-039").is_empty());

        let hit = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(get_profile_runtime_settings(
                State(make_state()),
                Path(hit_id),
            ))
            .unwrap_or_else(|e| panic!("hit handler failed: {} ({})", e.message, e.status));
        // 命中卡：零网络返回注入缓存列表（非内置兑底）。
        assert_eq!(hit.0.available_models, cached);
        let miss = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(get_profile_runtime_settings(
                State(make_state()),
                Path(miss_id),
            ))
            .unwrap_or_else(|e| panic!("miss handler failed: {} ({})", e.message, e.status));
        // 未命中卡：回落内置 8 条精选基座。
        assert_eq!(
            miss.0.available_models,
            official_runtime_model_options(AgentKind::Antigravity)
        );
    }

    /// I-051：ApiKey 卡共享链优先级 —— enabled_models → cached_models →
    /// 解密 payload 提取 → summary.model 单元素兑底；硬红线：绝不回落
    /// `official_runtime_model_options`（无任何来源时保持空列表）。
    #[test]
    fn resolve_profile_available_models_api_key_priority_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let user_home = tmp.path().join("home");
        let make_row = |id: &str, model: Option<&str>| ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Claude,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: model.map(str::to_string),
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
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
            encrypted_payload: Vec::new(),
        };

        let resolve = |row: &ProfileRow| {
            resolve_profile_available_models_with(&db, &crypto, &user_home, row)
                .unwrap_or_else(|e| panic!("resolve failed: {} ({})", e.message, e.status))
        };

        // ① enabled_models 非空 → 直接采用（payload 即使为空也不解密）。
        let mut row = make_row("api-enabled", Some("glm-5.4"));
        row.summary.runtime_settings = Some(ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-5.4".into(),
                name: Some("GLM 5.4".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
            }]),
            ..Default::default()
        });
        let models = resolve(&row);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "glm-5.4");
        assert_eq!(models[0].name.as_deref(), Some("GLM 5.4"));

        // ② enabled 缺席 → cached_models 非空 → 采用持久化缓存。
        let mut row = make_row("api-cached", Some("glm-5.4"));
        row.summary.cached_models = Some(vec![RuntimeModelOption {
            id: "glm-5.3".into(),
            name: None,
            context_window: None,
            reasoning_levels: Some(vec!["low".into()]),
        }]);
        let models = resolve(&row);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["glm-5.3"]
        );

        // ③ 两者皆空 → 解密 payload 提取（Claude 槽位）。
        let mut row = make_row("api-payload", None);
        let mut provider_options = HashMap::new();
        provider_options.insert("claudeSonnetModel".to_string(), "glm-5.2".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-api-chain-1".into()),
            provider_options,
            ..Default::default()
        };
        row.encrypted_payload = crypto.encrypt_json(&payload).unwrap().into_bytes();
        let models = resolve(&row);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["glm-5.2"]
        );

        // ④ 提取仍空 → summary.model 单元素兑底。
        let mut row = make_row("api-model-fallback", Some("glm-5.1"));
        row.encrypted_payload = crypto
            .encrypt_json(&SecretPayload::default())
            .unwrap()
            .into_bytes();
        let models = resolve(&row);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "glm-5.1");
        assert_eq!(models[0].name, None);
        assert_eq!(models[0].reasoning_levels, None);

        // ⑤ 硬红线：无任何来源时保持空列表，绝不跌落官方精选。
        let mut row = make_row("api-empty", None);
        row.encrypted_payload = crypto
            .encrypt_json(&SecretPayload::default())
            .unwrap()
            .into_bytes();
        let models = resolve(&row);
        assert!(models.is_empty());
    }

    /// I-051：Kimi 官方卡共享链 —— 宿主 config.toml 优先 → cached_models →
    /// 解密快照 files["config.toml"]（零网络、零官方兑底）。
    #[test]
    fn resolve_profile_available_models_kimi_official_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let user_home = tmp.path().join("home");
        let make_row = || ProfileRow {
            summary: ProfileSummary {
                id: "kimi-chain".to_string(),
                agent: AgentKind::Kimi,
                name: "kimi chain card".to_string(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00Z".to_string(),
                updated_at: "2026-01-01T00:00:00Z".to_string(),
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
            encrypted_payload: Vec::new(),
        };

        // ① 宿主 config.toml 优先。
        let kimi_dir = user_home.join(".kimi-code");
        std::fs::create_dir_all(&kimi_dir).unwrap();
        std::fs::write(
            kimi_dir.join("config.toml"),
            "[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\"]\n",
        )
        .unwrap();
        let row = make_row();
        let resolve = |row: &ProfileRow| {
            resolve_profile_available_models_with(&db, &crypto, &user_home, row)
                .unwrap_or_else(|e| panic!("resolve failed: {} ({})", e.message, e.status))
        };
        let models = resolve(&row);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "kimi-code/k3");
        assert_eq!(models[0].name.as_deref(), Some("K3"));
        assert_eq!(
            models[0].reasoning_levels.as_deref(),
            Some(["low".to_string(), "high".to_string()].as_slice())
        );

        // ② 宿主 config 缺席 → cached_models 持久化缓存。
        std::fs::remove_file(kimi_dir.join("config.toml")).unwrap();
        let mut row = make_row();
        row.summary.cached_models = Some(vec![RuntimeModelOption {
            id: "kimi-cached-1".into(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        }]);
        let models = resolve(&row);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["kimi-cached-1"]
        );

        // ③ 缓存也空 → 解密快照 files["config.toml"]。
        row.summary.cached_models = None;
        let mut files = HashMap::new();
        files.insert(
            crate::providers::kimi::CONFIG_FILE_KEY.to_string(),
            "[models.\"kimi-code/snap\"]\nmodel = \"snap\"\n".to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };
        row.encrypted_payload = crypto.encrypt_json(&payload).unwrap().into_bytes();
        let models = resolve(&row);
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["kimi-code/snap"]
        );
    }

    // ==================== I-064：Pi 多厂商共存与本地权威链 ====================

    use std::fs;

    #[cfg(unix)]
    fn write_fake_pi_script(dir: &FsPath, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn pi_cli_list_models_sync_drains_large_output_without_deadlock() {
        let tmp = tempfile::tempdir().unwrap();
        // >200 KiB of stderr junk would fill the pipe buffer and deadlock a
        // non-draining reader; the probe must still return the model rows.
        let script = write_fake_pi_script(
            tmp.path(),
            "pi-fake",
            "#!/bin/sh\n\
             printf 'provider  model  context  max-out  thinking  images\\n'\n\
             i=0\n\
             while [ $i -lt 4000 ]; do printf 'junk-line-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' >&2; i=$((i+1)); done\n\
             printf 'zai-coding-cn  glm-5.4  1M  -  no  no\\n'\n",
        );
        let rows = run_pi_cli_list_models_with_timeout(
            script.to_str().unwrap(),
            Duration::from_secs(10),
        );
        assert!(
            rows.iter()
                .any(|(p, o)| p.as_deref() == Some("zai-coding-cn") && o.id == "glm-5.4"),
            "rows: {rows:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pi_cli_list_models_sync_timeout_kills_child() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("pi.pid");
        let script = write_fake_pi_script(
            tmp.path(),
            "pi-sleep",
            &format!(
                "#!/bin/sh\necho $$ > {}\nexec sleep 30\n",
                pid_file.display()
            ),
        );
        let started = Instant::now();
        let rows =
            run_pi_cli_list_models_with_timeout(script.to_str().unwrap(), Duration::from_millis(800));
        assert!(rows.is_empty(), "timeout must yield no rows: {rows:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "probe must return promptly after the deadline, took {:?}",
            started.elapsed()
        );
        // The child was kill()ed + wait()ed: its pid must be gone from /proc.
        let pid_text = std::fs::read_to_string(&pid_file).unwrap();
        let pid: u32 = pid_text.trim().parse().unwrap();
        let mut gone = false;
        for _ in 0..20 {
            if !FsPath::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(gone, "timed-out pi child {pid} must not survive as an orphan");
    }

    /// `parse_pi_cli_model_rows`：6 列表头 `provider model context max-out
    /// thinking images`（告警行先行）、缩写单位（1M / 1.0M / 262.1K / 131.1K /
    /// 384K / 纯数字 / `-`）与旧单列表向下兼容。
    #[test]
    fn parse_pi_cli_model_rows_six_column_and_legacy_shapes() {
        // ① 6 列表：表头前有告警行；缩写与纯数字混合。
        let six_col = "WARN: something ignorable\n\
            provider  model          context  max-out  thinking  images\n\
            ---------------------------------------------\n\
            zai-coding-cn  glm-5.3-flash  1M       131.1K   yes       yes\n\
            opencode-go    glm-5.3-flash  1.0M     262.1K   no        yes\n\
            kimi-coding    kimi-k3        384K     128K     yes       no\n\
            deepseek       deepseek-chat  200000   8192     no        no\n\
            zai-coding-cn  glm-5.4        1M       -        no        no\n\
            zai-coding-cn  glm-5.3-flash  256M     -        no        no\n";
        let rows = parse_pi_cli_model_rows(six_col);
        // 告警行不产出行；重复 (provider, model) 去重。
        assert_eq!(rows.len(), 5, "rows: {rows:?}");
        let zai_flash = rows
            .iter()
            .find(|(p, o)| p.as_deref() == Some("zai-coding-cn") && o.id == "glm-5.3-flash")
            .unwrap();
        assert_eq!(zai_flash.1.context_window, Some(1_000_000));
        let ocg_flash = rows
            .iter()
            .find(|(p, o)| p.as_deref() == Some("opencode-go") && o.id == "glm-5.3-flash")
            .unwrap();
        assert_eq!(ocg_flash.1.context_window, Some(1_000_000));
        let kimi = rows
            .iter()
            .find(|(p, _)| p.as_deref() == Some("kimi-coding"))
            .unwrap();
        assert_eq!(kimi.1.context_window, Some(384_000));
        let ds = rows
            .iter()
            .find(|(p, _)| p.as_deref() == Some("deepseek"))
            .unwrap();
        assert_eq!(ds.1.context_window, Some(200_000));
        // thinking=yes 不合成 reasoning_levels（本地目录链补齐）。
        assert!(rows.iter().all(|(_, o)| o.reasoning_levels.is_none()));
        // 262.1K → 262100；131.1K → 131100；128K → 128000。
        assert_eq!(parse_pi_window_token("262.1K"), Some(262_100));
        assert_eq!(parse_pi_window_token("131.1K"), Some(131_100));
        assert_eq!(parse_pi_window_token("128K"), Some(128_000));
        assert_eq!(parse_pi_window_token("-"), None);
        assert_eq!(parse_pi_window_token("garbage"), None);

        // 薄封装：同输入产出裸 id 列表（顺序保留）。
        let bare = parse_cli_model_table(six_col);
        assert_eq!(bare.len(), 5);
        assert_eq!(bare[0].id, "glm-5.3-flash");

        // ② 旧单列表（无 provider 表头）：首列 model，首个纯数字列为窗口。
        let legacy = "Model                Context\nglm-5.3              200000\nclaude-opus-4-5      -\n---\n123456\n";
        let legacy_rows = parse_pi_cli_model_table_rows_for_test(legacy);
        assert_eq!(legacy_rows.len(), 2);
        assert!(legacy_rows[0].0.is_none(), "legacy rows carry no provider");
        assert_eq!(legacy_rows[0].1.id, "glm-5.3");
        assert_eq!(legacy_rows[0].1.context_window, Some(200_000));
        assert_eq!(legacy_rows[1].1.id, "claude-opus-4-5");
        assert_eq!(legacy_rows[1].1.context_window, None);
    }

    /// 测试辅助：直接调用 [`parse_pi_cli_model_rows`]（同函数，为可读性别名）。
    fn parse_pi_cli_model_table_rows_for_test(stdout: &str) -> Vec<PiCliModelRow> {
        parse_pi_cli_model_rows(stdout)
    }

    /// `pi_models_store_models`：顶层 provider 映射、`provider_filter` 精确
    /// 等值过滤、`thinkingLevelMap` 非 null 键按 `off,minimal,low,medium,
    /// high,xhigh,max` 阶梯排序、空映射 → None；坏/缺文件 → 空。
    #[test]
    fn pi_models_store_models_filters_by_provider_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        // 缺文件。
        assert!(pi_models_store_models(home, Some("zai-coding-cn")).is_empty());
        assert!(pi_models_store_models(home, None).is_empty());

        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "zai-coding-cn": {
                "checkedAt": 1, "etag": "e", "lastModified": 1,
                "models": [
                  {"id":"glm-5.3-flash","name":"GLM 5.3 Flash","contextWindow":1000000,
                   "thinkingLevelMap":{"high":"high","off":null,"low":"low","medium":null,"xhigh":null,"max":"max","minimal":null}},
                  {"id":"glm-no-map","name":"No Map","contextWindow":128000},
                  {"id":"glm-empty-map","thinkingLevelMap":{}},
                  {"id":"glm-5.3-flash","name":"dup"}
                ]
              },
              "opencode-go": {
                "checkedAt": 2, "etag": "e2", "lastModified": 2,
                "models": [{"id":"glm-5.3-flash","name":"OCG GLM Flash","contextWindow":1048576}]
              }
            }"#,
        )
        .unwrap();

        // 精确过滤：zai-coding-cn 绝不混入 opencode-go 的同名模型。
        let zai = pi_models_store_models(home, Some("zai-coding-cn"));
        assert_eq!(zai.len(), 3, "dup id 去重: {zai:?}");
        assert_eq!(zai[0].id, "glm-5.3-flash");
        assert_eq!(zai[0].name.as_deref(), Some("GLM 5.3 Flash"));
        assert_eq!(zai[0].context_window, Some(1_000_000));
        assert_eq!(
            zai[0].reasoning_levels.as_deref(),
            Some(
                ["low", "high", "max"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>()
                    .as_slice()
            )
        );
        assert_eq!(zai[1].id, "glm-no-map");
        assert_eq!(zai[1].reasoning_levels, None);
        // 空映射 → None。
        assert_eq!(zai[2].id, "glm-empty-map");
        assert_eq!(zai[2].reasoning_levels, None);

        let ocg = pi_models_store_models(home, Some("opencode-go"));
        assert_eq!(ocg.len(), 1);
        assert_eq!(ocg[0].name.as_deref(), Some("OCG GLM Flash"));

        let all = pi_models_store_models(home, None);
        assert_eq!(all.len(), 4);
        // kimi-coding 无节点 → 空。
        assert!(pi_models_store_models(home, Some("kimi-coding")).is_empty());

        // 坏 JSON → 空。
        fs::write(agent_dir.join("models-store.json"), "{{bad").unwrap();
        assert!(pi_models_store_models(home, None).is_empty());
    }

    /// `pi_builtin_catalog_models`：取语义化版本最高的 release 目录（无法
    /// 比较时 mtime 最新），解析 `{ "<api>": { "chat:<id>": <model> } }`
    /// 形状；缺失/坏 JSON → 空。
    #[test]
    fn pi_builtin_catalog_models_reads_newest_release_data_file() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert!(pi_builtin_catalog_models(home, Some("kimi-coding")).is_empty());

        let releases = home
            .join(".pi")
            .join("agent")
            .join("install")
            .join("releases");
        let mk_release = |ver: &str, data: &str| {
            let dir = releases.join(ver);
            let data_dir = dir
                .join("node_modules")
                .join("@earendil-works")
                .join("pi-ai")
                .join("dist")
                .join("providers")
                .join("data");
            fs::create_dir_all(&data_dir).unwrap();
            fs::write(data_dir.join("kimi-coding.json"), data).unwrap();
        };
        mk_release(
            "1.5.0",
            r#"{"openai-completions": {"chat:kimi-old": {"id":"kimi-old","name":"Kimi Old","contextWindow":131072}}}"#,
        );
        mk_release(
            "1.9.0",
            r#"{
              "openai-completions": {"chat:kimi-k3": {"id":"kimi-k3","name":"Kimi K3","contextWindow":262144,
                "thinkingLevelMap":{"off":null,"low":"low","high":"high"}}},
              "anthropic-messages": {"chat:kimi-k3-anthropic": {"id":"kimi-k3-anthropic"}}
            }"#,
        );

        let models = pi_builtin_catalog_models(home, Some("kimi-coding"));
        // 取最高版本 1.9.0（绝不混入 1.5.0 的 kimi-old）；多 api 段合并去重
        // （serde_json Map 键为字典序：anthropic-messages 先于 openai-completions）。
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["kimi-k3-anthropic", "kimi-k3"], "ids: {ids:?}");
        let k3 = models.iter().find(|m| m.id == "kimi-k3").unwrap();
        assert_eq!(k3.name.as_deref(), Some("Kimi K3"));
        assert_eq!(k3.context_window, Some(262_144));
        assert_eq!(
            k3.reasoning_levels.as_deref(),
            Some(["low".to_string(), "high".to_string()].as_slice())
        );

        // 非 semver 目录（无法比较）→ mtime 最新者；此处仅验证不 panic 且为空
        // 数据文件返回空列表。
        assert!(pi_builtin_catalog_models(home, Some("zai-coding-cn")).is_empty());
        assert!(parse_pi_release_version("1.9.0").is_some());
        assert!(parse_pi_release_version("v2.10.3").is_some());
        assert!(parse_pi_release_version("1.9.0-beta.1").is_none());
    }

    /// I-164: `auth.json` 同时含 API 卡供应商与 OAuth 供应商时，
    /// `pi_family_active_providers` / `build_global_runtime_settings_response`
    /// 的 `active_providers` 两者并存；API 卡供应商仍走 I-238 严格白名单
    /// （仅卡内 2 个模型，宿主目录里的额外模型绝不漏出），无 API 卡的 OAuth
    /// 供应商自动走全量 fallback 目录（store + host + CLI 行）。
    #[test]
    fn i164_oauth_provider_merges_with_api_card_restricted_models_in_global_response() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let user_home = state.config.user_home.clone();
        let agent_dir = crate::providers::pi::pi_family_dir(&user_home, AgentKind::Pi);
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            r#"{"opencode-go":{"type":"api_key","key":"sk-ocg-i164"},"openai-codex":{"type":"oauth","access":"acc-i164"}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"opencode-go":{"models":[{"id":"ocg-extra","name":"OCG Extra"},{"id":"ocg-a","name":"OCG A"}]},"openai-codex":{"models":[{"id":"gpt-5-codex","name":"GPT-5 Codex"}]}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models-store.json"),
            r#"{"openai-codex":{"models":[{"id":"gpt-store","name":"Store Codex"}]}}"#,
        )
        .unwrap();

        // 生效 API 卡：opencode-go 仅限 2 个模型（密钥与 auth.json 一致）。
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), "opencode-go".to_string());
        provider_options.insert(
            "piModelConfigs".to_string(),
            r#"[{"id":"ocg-a","name":"OCG A"},{"id":"ocg-b","name":"OCG B"}]"#.to_string(),
        );
        let payload = SecretPayload {
            api_key: Some("sk-ocg-i164".to_string()),
            model: Some("ocg-a".to_string()),
            provider_options,
            ..Default::default()
        };
        d3_insert_profile(&state, "pi-ocg-i164", AgentKind::Pi, AuthKind::ApiKey, &payload);

        let active = pi_family_active_providers(&user_home, AgentKind::Pi);
        assert_eq!(
            active,
            vec!["openai-codex".to_string(), "opencode-go".to_string()],
            "API 与 OAuth 供应商并存且去重排序"
        );

        let response = build_global_runtime_settings_response(&state, AgentKind::Pi);
        assert_eq!(response.active_providers, active);
        let ids: Vec<&str> = response
            .available_models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert!(ids.contains(&"opencode-go/ocg-a"), "ids: {ids:?}");
        assert!(ids.contains(&"opencode-go/ocg-b"), "ids: {ids:?}");
        assert!(
            !ids.contains(&"opencode-go/ocg-extra"),
            "I-238 严格白名单：卡外目录模型绝不漏出，ids: {ids:?}"
        );
        assert_eq!(
            ids.iter()
                .filter(|id| id.starts_with("opencode-go/"))
                .count(),
            2,
            "opencode-go 严格仅出卡片 2 个模型，ids: {ids:?}"
        );
        assert!(ids.contains(&"openai-codex/gpt-5-codex"), "ids: {ids:?}");
        assert!(ids.contains(&"openai-codex/gpt-store"), "ids: {ids:?}");
        assert!(
            !serde_json::to_string(&response.available_models)
                .unwrap()
                .contains("acc-i164"),
            "OAuth token 绝不进入模型响应"
        );

        // 直调 `pi_family_active_provider_models`：CLI 行进 OAuth 全量池，
        // 但仍不得漏进 I-238 受限供应商。
        let card_restricted: HashMap<String, Vec<RuntimeModelOption>> = HashMap::from([(
            "opencode-go".to_string(),
            vec![
                RuntimeModelOption {
                    id: "opencode-go/ocg-a".to_string(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
                RuntimeModelOption {
                    id: "opencode-go/ocg-b".to_string(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
            ],
        )]);
        let cli_rows = vec![
            (
                Some("openai-codex".to_string()),
                RuntimeModelOption {
                    id: "gpt-cli".to_string(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
            ),
            (
                Some("opencode-go".to_string()),
                RuntimeModelOption {
                    id: "ocg-cli-extra".to_string(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
            ),
        ];
        let direct = pi_family_active_provider_models(
            &user_home,
            AgentKind::Pi,
            &active,
            &card_restricted,
            &cli_rows,
        );
        let direct_ids: Vec<&str> = direct.iter().map(|m| m.id.as_str()).collect();
        assert!(
            direct_ids.contains(&"openai-codex/gpt-cli"),
            "OAuth 供应商走 CLI fallback，ids: {direct_ids:?}"
        );
        assert!(
            !direct_ids.contains(&"opencode-go/ocg-cli-extra"),
            "受限供应商绝不混入 CLI 目录模型，ids: {direct_ids:?}"
        );
    }

    /// `pi_snapshot_merged_models`：三源合并（models-store + models.json +
    /// CLI 行）；单厂商 → 裸 id；多厂商 → 全部带 `<provider>/<model>` 前缀；
    /// 最终 id 去重。
    #[test]
    fn pi_snapshot_merged_models_qualifies_ids_when_multi_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "zai-coding-cn": {"models":[{"id":"glm-5.3-flash","name":"GLM Flash","contextWindow":1000000}]},
              "opencode-go": {"models":[{"id":"glm-5.3-flash","name":"OCG Flash","contextWindow":1048576}]}
            }"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"deepseek":{"models":[{"id":"deepseek-chat","contextWindow":64000}]}}}"#,
        )
        .unwrap();
        let cli_rows = vec![(
            Some("kimi-coding".to_string()),
            RuntimeModelOption {
                id: "kimi-k3".into(),
                name: None,
                context_window: Some(262_100),
                reasoning_levels: None,
            },
        )];

        let merged = pi_snapshot_merged_models(home, cli_rows);
        let ids: Vec<&str> = merged.iter().map(|m| m.id.as_str()).collect();
        // 多厂商 → 严格带各自 provider 前缀；同名模型互不吞并
        // （serde_json Map 键为字典序：opencode-go 先于 zai-coding-cn）。
        assert_eq!(
            ids,
            vec![
                "opencode-go/glm-5.3-flash",
                "zai-coding-cn/glm-5.3-flash",
                "deepseek/deepseek-chat",
                "kimi-coding/kimi-k3",
            ],
            "ids: {ids:?}"
        );
        let zai_flash = merged
            .iter()
            .find(|m| m.id == "zai-coding-cn/glm-5.3-flash")
            .unwrap();
        assert_eq!(zai_flash.name.as_deref(), Some("GLM Flash"));

        // 单厂商 → 裸 id。
        let tmp2 = tempfile::tempdir().unwrap();
        let home2 = tmp2.path();
        let agent_dir2 = home2.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir2).unwrap();
        fs::write(
            agent_dir2.join("models-store.json"),
            r#"{"zai-coding-cn":{"models":[{"id":"glm-5.3-flash"}]}}"#,
        )
        .unwrap();
        let merged2 = pi_snapshot_merged_models(home2, Vec::new());
        assert_eq!(merged2.len(), 1);
        assert_eq!(merged2[0].id, "glm-5.3-flash", "单厂商保持裸 id");
    }

    /// 本地权威链：models-store[pid] 非空即止；models-store 缺失时回落
    /// builtin data/<pid>.json；绝不混入其他厂商。
    #[test]
    fn pi_native_builtin_chain_models_prefers_store_then_catalog() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "kimi-coding": {"models":[{"id":"kimi-k3","contextWindow":262144}]},
              "opencode-go": {"models":[{"id":"ocg-only","contextWindow":1}]}
            }"#,
        )
        .unwrap();
        // store 命中即止：只含 kimi-coding 自己的模型。
        let chain = pi_native_builtin_chain_models(home, "kimi-coding");
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].id, "kimi-k3");

        // store 未命中该厂商 → 回落 builtin 目录。
        let releases = home
            .join(".pi")
            .join("agent")
            .join("install")
            .join("releases");
        let data_dir = releases
            .join("1.6.0")
            .join("node_modules")
            .join("@earendil-works")
            .join("pi-ai")
            .join("dist")
            .join("providers")
            .join("data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            data_dir.join("zai-coding-cn.json"),
            r#"{"openai-completions":{"chat:glm-5.3-flash":{"id":"glm-5.3-flash","name":"GLM Flash","contextWindow":1000000}}}"#,
        )
        .unwrap();
        let chain2 = pi_native_builtin_chain_models(home, "zai-coding-cn");
        assert_eq!(chain2.len(), 1);
        assert_eq!(chain2[0].id, "glm-5.3-flash");
        assert_eq!(chain2[0].context_window, Some(1_000_000));

        // 无任何来源（opencode-go 只在 store，有）——用一个两处都无的厂商：
        let chain3 = pi_native_builtin_chain_models(home, "moonshotai");
        assert!(chain3.is_empty());
    }

    /// 同 Provider 互斥不变式（C026）：同 `provider_id` 两张卡至多一张
    /// `pi_live_enabled == true`（`is_active_default` 优先 → `updated_at` 最新
    /// → id 字典序）；不同 `provider_id`（zai-coding-cn / kimi-coding /
    /// deepseek / opencode-go）可全部同时 live；非 Pi / 非 API 卡两字段保持
    /// None。
    #[test]
    fn annotate_pi_live_status_same_provider_mutex_and_coexist() {
        let tmp = tempfile::tempdir().unwrap();
        let user_home = tmp.path().join("home");
        let agent_dir = user_home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{
              "zai-coding-cn": {"type":"api_key","key":"sk-zai-live"},
              "kimi-coding": {"type":"api_key","key":"sk-kimi-live"},
              "deepseek": {"type":"api_key","key":"sk-ds-live"},
              "opencode-go": {"type":"api_key","key":"sk-ocg-live"}
            }"#,
        )
        .unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();

        let make_card = |id: &str, pid: &str, key: &str, active: bool, updated_at: &str| {
            let mut provider_options = HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            let payload = SecretPayload {
                api_key: Some(key.to_string()),
                provider_options,
                ..Default::default()
            };
            ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Pi,
                    name: format!("{id} card"),
                    auth_kind: AuthKind::ApiKey,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: active,
                    created_at: "2026-01-01T00:00:00+00:00".to_string(),
                    updated_at: updated_at.to_string(),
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
                encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
            }
        };

        // 场景 A：四家不同 provider，密钥全部命中磁盘 → 全部同时 live。
        let rows = vec![
            make_card(
                "c-zai",
                "zai-coding-cn",
                "sk-zai-live",
                false,
                "2026-01-01T01:00:00+00:00",
            ),
            make_card(
                "c-kimi",
                "kimi-coding",
                "sk-kimi-live",
                false,
                "2026-01-01T02:00:00+00:00",
            ),
            make_card(
                "c-ds",
                "deepseek",
                "sk-ds-live",
                false,
                "2026-01-01T03:00:00+00:00",
            ),
            make_card(
                "c-ocg",
                "opencode-go",
                "sk-ocg-live",
                false,
                "2026-01-01T04:00:00+00:00",
            ),
        ];
        for row in &rows {
            db.insert_profile(row).unwrap();
        }
        let mut four: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
        annotate_pi_live_status_with(&db, &crypto, &user_home, &mut four);
        for card in &four {
            assert_eq!(card.pi_live_enabled, Some(true), "{}", card.id);
        }
        assert_eq!(four[0].pi_provider_id.as_deref(), Some("zai-coding-cn"));

        // 场景 B：同 provider（zai-coding-cn）两张不同 Key 卡，磁盘上是
        // 另一张的密钥 → 只有密钥匹配且最新的那张 live，另一张 false。
        let rows = vec![
            make_card(
                "dup-old",
                "zai-coding-cn",
                "sk-zai-stale",
                true,
                "2026-01-01T01:00:00+00:00",
            ),
            make_card(
                "dup-new",
                "zai-coding-cn",
                "sk-zai-live",
                false,
                "2026-01-01T05:00:00+00:00",
            ),
        ];
        for row in &rows {
            db.insert_profile(row).unwrap();
        }
        let mut dup: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
        annotate_pi_live_status_with(&db, &crypto, &user_home, &mut dup);
        assert_eq!(dup[0].pi_live_enabled, Some(false), "密钥不匹配必 false");
        assert_eq!(dup[1].pi_live_enabled, Some(true));

        // 场景 C：同 provider 且密钥完全相同的重复卡 → 至多一张 live；
        // is_active_default 优先；无 active 时 updated_at 最新者胜。
        let rows = vec![
            make_card(
                "dup-a",
                "zai-coding-cn",
                "sk-zai-live",
                false,
                "2026-01-01T01:00:00+00:00",
            ),
            make_card(
                "dup-b",
                "zai-coding-cn",
                "sk-zai-live",
                true,
                "2026-01-01T00:30:00+00:00",
            ),
        ];
        for row in &rows {
            db.insert_profile(row).unwrap();
        }
        let mut same_key: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
        annotate_pi_live_status_with(&db, &crypto, &user_home, &mut same_key);
        // dup-b 是 active 默认卡 → 即使更旧也是唯一胜者。
        assert_eq!(same_key[0].pi_live_enabled, Some(false));
        assert_eq!(same_key[1].pi_live_enabled, Some(true));

        // 场景 C2：无 active → updated_at 最新的 dup-a 胜。
        let rows = vec![
            make_card(
                "dup-a2",
                "zai-coding-cn",
                "sk-zai-live",
                false,
                "2026-01-01T09:00:00+00:00",
            ),
            make_card(
                "dup-b2",
                "zai-coding-cn",
                "sk-zai-live",
                false,
                "2026-01-01T08:00:00+00:00",
            ),
        ];
        for row in &rows {
            db.insert_profile(row).unwrap();
        }
        let mut same_key2: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
        annotate_pi_live_status_with(&db, &crypto, &user_home, &mut same_key2);
        assert_eq!(same_key2[0].pi_live_enabled, Some(true));
        assert_eq!(same_key2[1].pi_live_enabled, Some(false));

        // 场景 D：非 Pi 卡 / Pi 非 API 卡 → 两字段保持 None。
        let payload_claude = SecretPayload {
            api_key: Some("sk-zai-live".into()),
            ..Default::default()
        };
        let claude_row = ProfileRow {
            summary: ProfileSummary {
                id: "claude-1".into(),
                agent: AgentKind::Claude,
                name: "claude card".into(),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: Vec::new(),
                notes: None,
                is_active_default: false,
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
                updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
            encrypted_payload: crypto.encrypt_json(&payload_claude).unwrap().into_bytes(),
        };
        let pi_snapshot_row = {
            let payload = SecretPayload::default();
            ProfileRow {
                summary: ProfileSummary {
                    id: "pi-snap".into(),
                    agent: AgentKind::Pi,
                    name: "pi snapshot".into(),
                    auth_kind: AuthKind::LiveSnapshot,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: false,
                    created_at: "2026-01-01T00:00:00+00:00".to_string(),
                    updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
                encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
            }
        };
        db.insert_profile(&claude_row).unwrap();
        db.insert_profile(&pi_snapshot_row).unwrap();
        let mut mixed = db.list_profiles(None).unwrap();
        annotate_pi_live_status_with(&db, &crypto, &user_home, &mut mixed);
        let claude = mixed.iter().find(|p| p.id == "claude-1").unwrap();
        assert_eq!(claude.pi_provider_id, None);
        assert_eq!(claude.pi_live_enabled, None);
        let snap = mixed.iter().find(|p| p.id == "pi-snap").unwrap();
        assert_eq!(snap.pi_provider_id, None);
        assert_eq!(snap.pi_live_enabled, None);

        // 场景 E：auth.json 缺失（空 home）→ Pi API 卡 pi_provider_id 照常
        // 解析、pi_live_enabled 全 false。
        let empty_home = tmp.path().join("empty-home");
        let rows = vec![make_card(
            "c-x",
            "zai-coding-cn",
            "sk-zai-live",
            false,
            "2026-01-01T01:00:00+00:00",
        )];
        for row in &rows {
            db.insert_profile(row).unwrap();
        }
        let mut no_disk: Vec<ProfileSummary> = rows.into_iter().map(|r| r.summary).collect();
        annotate_pi_live_status_with(&db, &crypto, &empty_home, &mut no_disk);
        assert_eq!(no_disk[0].pi_provider_id.as_deref(), Some("zai-coding-cn"));
        assert_eq!(no_disk[0].pi_live_enabled, Some(false));
    }

    /// 单供应商 Pi 原生内置 API 卡共享链：本地权威链优先于 payload 提取，
    /// 且零官方兑底；非原生内置（zhipu 自定义）卡不受影响。
    #[test]
    fn resolve_profile_available_models_pi_native_builtin_local_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let user_home = tmp.path().join("home");
        let agent_dir = user_home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{"kimi-coding":{"models":[{"id":"kimi-k3","name":"Kimi K3","contextWindow":262144}]}}"#,
        )
        .unwrap();

        let make_row = |id: &str, pid: &str, configs: &str| {
            let mut provider_options = HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            provider_options.insert("piModelConfigs".to_string(), configs.to_string());
            let payload = SecretPayload {
                api_key: Some("sk-chain-1".into()),
                provider_options,
                ..Default::default()
            };
            ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Pi,
                    name: format!("{id} card"),
                    auth_kind: AuthKind::ApiKey,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: false,
                    created_at: "2026-01-01T00:00:00+00:00".to_string(),
                    updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
                encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
            }
        };

        // 原生内置卡：models-store[pid] 权威链优先，piModelConfigs 兜底不再
        // 生效，绝不混入他厂。
        let native = make_row("pi-native", "kimi-coding", r#"[{"id":"payload-only"}]"#);
        let models = resolve_profile_available_models_with(&db, &crypto, &user_home, &native)
            .unwrap_or_else(|e| panic!("resolve failed: {}", e.message));
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "kimi-k3");
        assert_eq!(models[0].name.as_deref(), Some("Kimi K3"));
        assert_eq!(models[0].context_window, Some(262_144));

        // 非原生内置（zhipu 自定义）：仍走 payload 提取。
        let custom = make_row("pi-custom", "zhipu", r#"[{"id":"payload-glm"}]"#);
        let models = resolve_profile_available_models_with(&db, &crypto, &user_home, &custom)
            .unwrap_or_else(|e| panic!("resolve failed: {}", e.message));
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["payload-glm"]
        );
    }
    // ==================== Stage-049: Pi/OMP 全局运行配置单测 ====================

    /// 全局存储 `<data_dir>/pi-family-runtime-settings.json`：round-trip、
    /// pi/omp 键互不覆盖、未保存/坏 JSON → None、0600 权限落盘。
    #[test]
    fn global_pi_family_runtime_settings_round_trip_and_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();

        // 未保存 → None；坏 JSON → None（视为空）。
        assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Pi).is_none());
        fs::write(data.join("pi-family-runtime-settings.json"), "not json {{{").unwrap();
        assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Pi).is_none());

        let pi_settings = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            enabled_models: Some(vec![RuntimeModelOption {
                id: "zai-coding-cn/glm-5.4".into(),
                name: Some("GLM 5.4".into()),
                context_window: Some(1_048_576),
                reasoning_levels: None,
            }]),
            ..Default::default()
        };
        save_global_pi_family_runtime_settings(&data, AgentKind::Pi, &pi_settings).unwrap();
        let omp_settings = ProfileRuntimeSettings {
            default_model: Some("kimi-coding/kimi-k3".into()),
            ..Default::default()
        };
        save_global_pi_family_runtime_settings(&data, AgentKind::Omp, &omp_settings).unwrap();

        // 各自键独立读写，互不覆盖。
        assert_eq!(
            load_global_pi_family_runtime_settings(&data, AgentKind::Pi),
            Some(pi_settings)
        );
        assert_eq!(
            load_global_pi_family_runtime_settings(&data, AgentKind::Omp),
            Some(omp_settings.clone())
        );
        // 非 pi/omp 家族 agent 恒 None。
        assert!(load_global_pi_family_runtime_settings(&data, AgentKind::Claude).is_none());

        // 覆盖保存只影响对应键。
        let pi_v2 = ProfileRuntimeSettings {
            default_model: Some("deepseek/deepseek-chat".into()),
            ..Default::default()
        };
        save_global_pi_family_runtime_settings(&data, AgentKind::Pi, &pi_v2).unwrap();
        assert_eq!(
            load_global_pi_family_runtime_settings(&data, AgentKind::Pi),
            Some(pi_v2)
        );
        assert_eq!(
            load_global_pi_family_runtime_settings(&data, AgentKind::Omp),
            Some(omp_settings)
        );

        // 原子写 0600（unix）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(data.join("pi-family-runtime-settings.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "全局配置文件必须 0600 私有权限");
        }
    }

    /// `{agent}` 路径段校验：D4（088 S2）起仅 pi 放行；omp 与其余已知
    /// agent / 未知串一律 400。
    #[test]
    fn global_runtime_settings_agent_rejects_non_family_agents() {
        assert!(matches!(
            global_runtime_settings_agent("pi"),
            Ok(AgentKind::Pi)
        ));
        for bad in [
            "omp",
            "claude",
            "codex",
            "opencode",
            "zcode",
            "kimi",
            "antigravity",
            "nonsense",
        ] {
            let err = global_runtime_settings_agent(bad).unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "agent={bad}");
        }
        // D4（088 S2）：omp 的拒绝文案必须明确说明退出配置体系。
        let omp_err = global_runtime_settings_agent("omp").unwrap_err();
        assert!(omp_err.message.contains("omp 已退出配置体系"));
    }

    /// D4（088 S2）/ AT8：omp 运行时能力矩阵全 false（`supported == false`
    /// 且所有能力位 / 档位列表均为空）。Pi 保持原能力矩阵零退化。
    #[test]
    fn runtime_capabilities_omp_is_fully_unsupported() {
        let caps = runtime_capabilities(AgentKind::Omp);
        assert!(!caps.supported, "omp capabilities.supported must be false");
        assert!(!caps.supports_default_model);
        assert!(!caps.supports_global_thinking);
        assert!(!caps.supports_per_model_thinking);
        assert!(caps.thinking_levels.is_empty());
        assert!(caps.per_model_thinking_levels.is_empty());
        assert!(!caps.supports_subagent_model);
        assert!(!caps.supports_subagent_thinking);
        assert!(caps.subagent_thinking_levels.is_empty());
        assert!(!caps.supports_auto_compact_toggle);
        assert!(!caps.supports_auto_compact_trigger);
        assert!(!caps.supports_per_model_compact);
        assert!(!caps.supports_keep_recent_tokens);
        assert_eq!(caps.min_compact_tokens, None);

        // 零退化：Pi 仍为完整能力矩阵。
        let pi = runtime_capabilities(AgentKind::Pi);
        assert!(pi.supported);
        assert!(pi.supports_default_model);
        assert!(!pi.thinking_levels.is_empty());
    }

    /// I-071 (AT1 ②, C037 R1): the global PUT persists `enabledModels` into
    /// `<home>/.pi/agent/settings.json` (fresh dir, handler called directly),
    /// and clearing the list — once via `[]`, once via `null`
    /// (`enabled_models: None`, normalized to `Some(Vec::new())` before the
    /// pure-config apply) — removes the disk key both times. The panel-side
    /// store keeps the original payload verbatim (`null` stays `None`).
    #[test]
    fn global_runtime_settings_put_persists_and_clears_enabled_models() {
        let tmp = tempfile::tempdir().unwrap();
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let make_state = || AppState {
            config: crate::config::AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(tmp.path().join("home")),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(tmp.path().join("home")),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db: db.clone(),
            crypto: crypto.clone(),
        };
        let om = |id: &str| RuntimeModelOption {
            id: id.to_string(),
            ..Default::default()
        };
        let settings_with_models = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            enabled_models: Some(vec![
                om("zai-coding-cn/glm-5.4"),
                om("kimi-coding/kimi-k3"),
                om("deepseek/deepseek-chat"),
            ]),
            ..Default::default()
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let settings_path = tmp
            .path()
            .join("home")
            .join(".pi")
            .join("agent")
            .join("settings.json");

        // ① Save 3 global models on a fresh dir → disk settings.json really
        // carries the qualified enabledModels array; the response echoes the
        // saved list.
        let saved = rt
            .block_on(update_global_runtime_settings(
                State(make_state()),
                Path("pi".to_string()),
                Json(settings_with_models.clone()),
            ))
            .unwrap_or_else(|e| panic!("global PUT failed: {} ({})", e.message, e.status))
            .0;
        assert_eq!(
            saved
                .runtime_settings
                .enabled_models
                .as_deref()
                .map(|m| m.len()),
            Some(3)
        );
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            val["enabledModels"],
            serde_json::json!([
                "zai-coding-cn/glm-5.4",
                "kimi-coding/kimi-k3",
                "deepseek/deepseek-chat",
            ])
        );
        assert_eq!(val["defaultProvider"], "zai-coding-cn");
        assert_eq!(val["defaultModel"], "glm-5.4");

        // ② Clear via `[]` → the disk key is removed.
        let cleared = ProfileRuntimeSettings {
            default_model: settings_with_models.default_model.clone(),
            default_thinking_level: settings_with_models.default_thinking_level.clone(),
            enabled_models: Some(Vec::new()),
            ..Default::default()
        };
        let cleared = rt
            .block_on(update_global_runtime_settings(
                State(make_state()),
                Path("pi".to_string()),
                Json(cleared),
            ))
            .unwrap_or_else(|e| panic!("global PUT ([]): {} ({})", e.message, e.status))
            .0;
        assert_eq!(
            cleared
                .runtime_settings
                .enabled_models
                .as_deref()
                .map(|m| m.len()),
            Some(0)
        );
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none());
        assert_eq!(val["defaultProvider"], "zai-coding-cn");

        // ③ Clear via `null` (enabled_models: None) → normalized to
        // `Some(Vec::new())` so the stale key stays removed.
        let nulled = ProfileRuntimeSettings {
            default_model: settings_with_models.default_model.clone(),
            default_thinking_level: settings_with_models.default_thinking_level.clone(),
            enabled_models: None,
            ..Default::default()
        };
        let nulled = rt
            .block_on(update_global_runtime_settings(
                State(make_state()),
                Path("pi".to_string()),
                Json(nulled),
            ))
            .unwrap_or_else(|e| panic!("global PUT (null): {} ({})", e.message, e.status))
            .0;
        // `null` save → store keeps None → response echoes the 049
        // read-back invariant (enabled_models None) instead of an empty list.
        assert!(nulled.runtime_settings.enabled_models.is_none());
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none());

        // Panel-side store keeps the original payload verbatim: `null` stays
        // `None` (only the apply clone is normalized).
        assert_eq!(
            load_global_pi_family_runtime_settings(&tmp.path().join("data"), AgentKind::Pi)
                .unwrap()
                .enabled_models,
            None
        );
    }

    /// I-081 S1：`pi_detach_profile`（is_live == true）撤卡级联 —— 在 agent 切换
    /// 锁下先 `remove_pi_provider_in` 清 auth.json[pid] / models.json.providers[pid]，
    /// 再级联 prune 全局运行配置 `<data_dir>/pi-family-runtime-settings.json[pi]`
    /// 与 `<agent_dir>/settings.json`（归属 `<pid>/*` 的 enabled/思考档/压缩覆盖
    /// 条目、defaultProvider+defaultModel、subagents.defaultModel 全部剔除；其它
    /// 厂商条目原样保留），并刷新 rotate 快照。非 live 卡 detach 零触碰磁盘。
    #[test]
    fn pi_detach_cascade_prunes_global_and_settings_json() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-zai-live"},"kimi-coding":{"type":"api_key","key":"sk-kimi-live"}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://open.bigmodel.cn/api","apiKey":"sk-zai-live","models":[{"id":"glm-5.4"}]},"kimi-coding":{"baseUrl":"https://api.kimi.com","apiKey":"sk-kimi-live","models":[{"id":"kimi-k3"}]}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            // 夹具采用生产写路径的真实形态：subagents.defaultModel 为裸名
            // （I-084 病灶），而非带前缀字符串。
            r#"{
  "theme": "dark",
  "enabledModels": ["zai-coding-cn/glm-5.4", "kimi-coding/kimi-k3"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "kimi-coding/kimi-k3": "low"},
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "defaultThinkingLevel": "high",
  "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low"},
  "compaction": {"enabled": true, "keepRecentTokens": 20000, "modelOverrides": {"zai-coding-cn/glm-5.4": {"reserveTokens": 100000}, "kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
        )
        .unwrap();
        // 全局运行配置：pi 混合两家厂商；omp 哨兵条目必须原样保留。
        let om = |id: &str| RuntimeModelOption {
            id: id.to_string(),
            ..Default::default()
        };
        save_global_pi_family_runtime_settings(
            &data_dir,
            AgentKind::Pi,
            &ProfileRuntimeSettings {
                default_model: Some("zai-coding-cn/glm-5.4".into()),
                default_thinking_level: Some("high".into()),
                model_thinking_levels: HashMap::from([
                    ("zai-coding-cn/glm-5.4".to_string(), "high".to_string()),
                    ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
                ]),
                subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
                subagent_thinking_level: Some("low".into()),
                model_compact_overrides: HashMap::from([
                    ("zai-coding-cn/glm-5.4".to_string(), 200_000),
                    ("kimi-coding/kimi-k3".to_string(), 256_000),
                ]),
                enabled_models: Some(vec![om("zai-coding-cn/glm-5.4"), om("kimi-coding/kimi-k3")]),
                ..Default::default()
            },
        )
        .unwrap();
        save_global_pi_family_runtime_settings(
            &data_dir,
            AgentKind::Omp,
            &ProfileRuntimeSettings {
                default_model: Some("omp-sentinel/model".into()),
                ..Default::default()
            },
        )
        .unwrap();

        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let make_card = |id: &str, pid: &str, key: &str| {
            let mut provider_options = HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            let payload = SecretPayload {
                api_key: Some(key.to_string()),
                provider_options,
                ..Default::default()
            };
            ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Pi,
                    name: format!("{id} card"),
                    auth_kind: AuthKind::ApiKey,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: false,
                    created_at: "2026-01-01T00:00:00+00:00".to_string(),
                    updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
                encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
            }
        };
        for row in [
            make_card("card-zai", "zai-coding-cn", "sk-zai-live"),
            make_card("card-kimi", "kimi-coding", "sk-kimi-live"),
            make_card("card-zai-stale", "zai-coding-cn", "sk-zai-stale"),
        ] {
            db.insert_profile(&row).unwrap();
        }
        let make_state = || AppState {
            config: crate::config::AppConfig::resolve(
                Some(data_dir.clone()),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(home.clone()),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db: db.clone(),
            crypto: crypto.clone(),
        };
        let rt = tokio::runtime::Runtime::new().unwrap();

        // ① live 卡撤出 → 磁盘 auth/models 剔除该厂商 + 全局与 settings.json
        // 级联 prune（kimi 条目保留）+ rotate 快照刷新 + backupId 回填。
        let detached = rt
            .block_on(pi_detach_profile(
                State(make_state()),
                Path("card-zai".to_string()),
            ))
            .unwrap_or_else(|e| panic!("detach live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(detached["detached"], true);
        assert!(!detached["backupId"].is_null());

        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert!(auth.get("zai-coding-cn").is_none());
        assert_eq!(auth["kimi-coding"]["key"], "sk-kimi-live");
        let models: Value =
            serde_json::from_str(&std::fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        assert!(models["providers"].get("zai-coding-cn").is_none());
        assert!(models["providers"].get("kimi-coding").is_some());

        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["enabledModels"], json!(["kimi-coding/kimi-k3"]));
        assert_eq!(
            settings["modelThinkingLevels"]["kimi-coding/kimi-k3"],
            "low"
        );
        assert!(settings.get("defaultProvider").is_none());
        assert!(settings.get("defaultModel").is_none());
        assert!(settings["subagents"].get("defaultModel").is_none());
        assert_eq!(settings["subagents"]["defaultThinking"], "low");
        assert!(settings["compaction"]["modelOverrides"]
            .get("zai-coding-cn/glm-5.4")
            .is_none());
        assert_eq!(
            settings["compaction"]["modelOverrides"]["kimi-coding/kimi-k3"]["reserveTokens"],
            60000
        );
        assert_eq!(settings["compaction"]["enabled"], true);
        assert_eq!(settings["theme"], "dark");
        assert!(data_dir.join("rotate-capabilities.json").exists());

        let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Pi).unwrap();
        assert_eq!(global.default_model, None);
        assert_eq!(global.subagent_model, None);
        assert!(global
            .model_thinking_levels
            .get("zai-coding-cn/glm-5.4")
            .is_none());
        assert_eq!(
            global
                .model_thinking_levels
                .get("kimi-coding/kimi-k3")
                .map(String::as_str),
            Some("low")
        );
        assert!(global
            .model_compact_overrides
            .get("zai-coding-cn/glm-5.4")
            .is_none());
        let enabled: Vec<String> = global
            .enabled_models
            .as_ref()
            .unwrap()
            .iter()
            .map(|o| o.id.clone())
            .collect();
        assert_eq!(enabled, vec!["kimi-coding/kimi-k3".to_string()]);
        // 姊妹 agent（omp）哨兵条目零触碰。
        assert_eq!(
            load_global_pi_family_runtime_settings(&data_dir, AgentKind::Omp)
                .unwrap()
                .default_model
                .as_deref(),
            Some("omp-sentinel/model")
        );

        // ② 非 live 卡（密钥不匹配）detach → 零触碰：无备份、settings.json
        // 字节不变、auth.json 不变。
        let settings_before = std::fs::read(agent_dir.join("settings.json")).unwrap();
        let auth_before = std::fs::read(agent_dir.join("auth.json")).unwrap();
        let stale = rt
            .block_on(pi_detach_profile(
                State(make_state()),
                Path("card-zai-stale".to_string()),
            ))
            .unwrap_or_else(|e| panic!("detach stale card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(stale["detached"], true);
        assert!(
            stale["backupId"].is_null(),
            "non-live detach must not back up"
        );
        assert_eq!(
            std::fs::read(agent_dir.join("settings.json")).unwrap(),
            settings_before
        );
        assert_eq!(
            std::fs::read(agent_dir.join("auth.json")).unwrap(),
            auth_before
        );

        // ③ 第二张 live 卡撤出 → 删空的 enabledModels / modelThinkingLevels /
        // modelOverrides 键整体删除。
        let detached_kimi = rt
            .block_on(pi_detach_profile(
                State(make_state()),
                Path("card-kimi".to_string()),
            ))
            .unwrap_or_else(|e| panic!("detach kimi card: {} ({})", e.message, e.status));
        assert_eq!(detached_kimi["detached"], true);
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(settings.get("enabledModels").is_none());
        assert!(settings.get("modelThinkingLevels").is_none());
        // 删空的 modelOverrides 键被删除；compaction 兄弟键（enabled /
        // keepRecentTokens）原样保留。
        assert_eq!(settings["compaction"]["enabled"], true);
        assert_eq!(settings["compaction"]["keepRecentTokens"], 20000);
        assert!(settings["compaction"].get("modelOverrides").is_none());
        assert_eq!(settings["theme"], "dark");
        let auth: Value =
            serde_json::from_str(&std::fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert!(auth.get("kimi-coding").is_none());
    }

    /// D4（088 S2）/ AT8：`delete_profile` 对 omp 历史档案仅删除 DB 记录，
    /// 跳过 Pi-family 级联 —— 宿主 `~/.omp/agent/*` 与全局运行配置字节 +
    /// mtime 零触碰（live / 非 live 卡一致）。
    #[test]
    fn delete_profile_omp_removes_db_row_without_touching_host_files() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".omp").join("agent");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            r#"{"kimi-coding":{"type":"api_key","key":"sk-kimi-live"},"deepseek":{"type":"api_key","key":"sk-ds-live"}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"kimi-coding":{"baseUrl":"https://api.kimi.com","apiKey":"sk-kimi-live","models":[{"id":"kimi-k3"}]},"deepseek":{"baseUrl":"https://api.deepseek.com","apiKey":"sk-ds-live","models":[{"id":"deepseek-chat"}]}}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{
  "enabledModels": ["kimi-coding/kimi-k3", "deepseek/deepseek-chat"],
  "modelThinkingLevels": {"kimi-coding/kimi-k3": "low", "deepseek/deepseek-chat": "medium"},
  "defaultProvider": "kimi-coding",
  "defaultModel": "kimi-k3",
  "compaction": {"modelOverrides": {"kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
        )
        .unwrap();
        save_global_pi_family_runtime_settings(
            &data_dir,
            AgentKind::Omp,
            &ProfileRuntimeSettings {
                default_model: Some("kimi-coding/kimi-k3".into()),
                model_thinking_levels: HashMap::from([
                    ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
                    ("deepseek/deepseek-chat".to_string(), "medium".to_string()),
                ]),
                enabled_models: Some(vec![
                    RuntimeModelOption {
                        id: "kimi-coding/kimi-k3".to_string(),
                        ..Default::default()
                    },
                    RuntimeModelOption {
                        id: "deepseek/deepseek-chat".to_string(),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            },
        )
        .unwrap();

        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let make_card = |id: &str, pid: &str, key: &str| {
            let mut provider_options = HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            let payload = SecretPayload {
                api_key: Some(key.to_string()),
                provider_options,
                ..Default::default()
            };
            ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Omp,
                    name: format!("{id} card"),
                    auth_kind: AuthKind::ApiKey,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: Vec::new(),
                    notes: None,
                    is_active_default: false,
                    created_at: "2026-01-01T00:00:00+00:00".to_string(),
                    updated_at: "2026-01-01T00:00:00+00:00".to_string(),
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
                encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
            }
        };
        for row in [
            make_card("omp-kimi", "kimi-coding", "sk-kimi-live"),
            // 密钥与磁盘不一致 → 非 live（删除时零触碰磁盘）。
            make_card("omp-ds", "deepseek", "sk-ds-offline"),
        ] {
            db.insert_profile(&row).unwrap();
        }
        let make_state = || AppState {
            config: crate::config::AppConfig::resolve(
                Some(data_dir.clone()),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(home.clone()),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db: db.clone(),
            crypto: crypto.clone(),
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let stamp = |path: &std::path::Path| {
            (
                std::fs::read(path).unwrap(),
                std::fs::metadata(path).and_then(|m| m.modified()).ok(),
            )
        };
        let auth_before = stamp(&agent_dir.join("auth.json"));
        let models_before = stamp(&agent_dir.join("models.json"));
        let settings_before = stamp(&agent_dir.join("settings.json"));
        let global_path = data_dir.join("pi-family-runtime-settings.json");
        let global_before = stamp(&global_path);

        // ① live 卡删除 → DB 行消失，宿主 omp 目录与全局配置零触碰。
        let deleted = rt
            .block_on(delete_profile(
                State(make_state()),
                Path("omp-kimi".to_string()),
            ))
            .unwrap_or_else(|e| panic!("delete live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(deleted["deleted"], true);
        assert!(db.get_profile("omp-kimi").unwrap().is_none());
        assert_eq!(stamp(&agent_dir.join("auth.json")), auth_before);
        assert_eq!(stamp(&agent_dir.join("models.json")), models_before);
        assert_eq!(stamp(&agent_dir.join("settings.json")), settings_before);
        assert_eq!(stamp(&global_path), global_before);

        // ② 非 live 卡删除 → 同样仅删 DB 行，文件字节 + mtime 不变。
        let deleted_non_live = rt
            .block_on(delete_profile(
                State(make_state()),
                Path("omp-ds".to_string()),
            ))
            .unwrap_or_else(|e| panic!("delete non-live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(deleted_non_live["deleted"], true);
        assert!(db.get_profile("omp-ds").unwrap().is_none());
        assert_eq!(stamp(&agent_dir.join("auth.json")), auth_before);
        assert_eq!(stamp(&agent_dir.join("models.json")), models_before);
        assert_eq!(stamp(&agent_dir.join("settings.json")), settings_before);
        assert_eq!(stamp(&global_path), global_before);

        // 全局 omp 历史配置原样保留（仅删 DB 行，不 prune 文件）。
        let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Omp).unwrap();
        assert_eq!(global.default_model.as_deref(), Some("kimi-coding/kimi-k3"));
    }

    /// I-084 端到端回归（verifier R1 生产链路复现）：真实
    /// `apply_runtime_settings_to_settings_path` 写入（`subagent_model =
    /// "zai-coding-cn/glm-5.3-flash"` 落盘为裸 `"glm-5.3-flash"`）→ 面板全局
    /// 运行配置记录同源 subagent_model → `prune_pi_family_provider_cascade`
    /// 撤下 zai-coding-cn → 裸 `subagents.defaultModel` 精准清除，deepseek
    /// 默认模型与用户键原样保留，全局 subagent_model 同步清空。
    #[test]
    fn pi_family_cascade_prunes_production_bare_subagent_default_model_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let settings_path = agent_dir.join(crate::providers::pi::SETTINGS_FILE_KEY);

        // ① 生产写路径：apply 真实落盘（subagent 模型被截成裸名）。
        let applied = crate::providers::pi::apply_runtime_settings_to_settings_path(
            &settings_path,
            &ProfileRuntimeSettings {
                default_model: Some("deepseek/deepseek-chat".into()),
                subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
                subagent_thinking_level: Some("low".into()),
                ..Default::default()
            },
            &RuntimeApplyContext {
                is_third_party_api: true,
                provider_id: Some("deepseek".into()),
                model_windows: HashMap::new(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(applied);
        let val: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "deepseek");
        assert_eq!(val["defaultModel"], "deepseek-chat");
        // 生产格式：裸模型名落盘（I-084 病灶形态）。
        assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash");
        assert_eq!(val["subagents"]["defaultThinking"], "low");

        // ② 面板全局运行配置记录了该厂商的 subagent_model（生产同构）→ 级联撤卡。
        save_global_pi_family_runtime_settings(
            &data_dir,
            AgentKind::Pi,
            &ProfileRuntimeSettings {
                subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
                ..Default::default()
            },
        )
        .unwrap();
        prune_pi_family_provider_cascade(&home, &data_dir, AgentKind::Pi, "zai-coding-cn").unwrap();

        // ③ 裸 subagents.defaultModel 精准清除；deepseek 默认模型与用户键保留；
        //    全局运行配置的 subagent_model 一并清空。
        let val: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["subagents"].get("defaultModel").is_none());
        assert_eq!(val["subagents"]["defaultThinking"], "low");
        assert_eq!(val["defaultProvider"], "deepseek");
        assert_eq!(val["defaultModel"], "deepseek-chat");
        let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Pi).unwrap();
        assert_eq!(global.subagent_model, None);
    }

    #[test]
    fn parse_omp_models_json_handles_multi_provider_empty_and_malformed() {
        // 1. Multi-API providers + selector fallback + thinking arrays + reasoning:false
        let multi = r#"{
            "models": [
                {
                    "provider": "opencode-go",
                    "id": "deepseek-v4.1-flash",
                    "selector": "opencode-go/deepseek-v4.1-flash",
                    "name": "DeepSeek V4.1 Flash",
                    "contextWindow": 1000000,
                    "thinking": ["low", "high", "max"]
                },
                {
                    "provider": "zai-coding-cn",
                    "id": "deepseek-v4.1-flash",
                    "name": "ZAI Flash",
                    "contextWindow": 128000,
                    "reasoning": false
                },
                {
                    "provider": "anthropic",
                    "selector": "anthropic/claude-sonnet-4-6"
                }
            ]
        }"#;
        let rows = parse_omp_models_json(multi).unwrap();
        assert_eq!(
            rows.len(),
            3,
            "same model id across different providers must stay distinct"
        );
        assert_eq!(rows[0].0.as_deref(), Some("opencode-go"));
        assert_eq!(rows[0].1.id, "deepseek-v4.1-flash");
        assert_eq!(rows[0].1.context_window, Some(1_000_000));
        assert_eq!(
            rows[0].1.reasoning_levels.as_deref(),
            Some(["low".to_string(), "high".to_string(), "max".to_string()].as_slice())
        );
        assert_eq!(rows[1].0.as_deref(), Some("zai-coding-cn"));
        assert_eq!(rows[1].1.reasoning_levels.as_deref(), Some([].as_slice()));
        assert_eq!(rows[2].0.as_deref(), Some("anthropic"));
        assert_eq!(rows[2].1.id, "claude-sonnet-4-6");

        // 2. Empty models array is valid Ok([])
        let empty = parse_omp_models_json(r#"{"models": []}"#).unwrap();
        assert!(empty.is_empty());

        // 3. Malformed JSON or missing models array returns Err (safe fallback)
        assert!(parse_omp_models_json("not valid json").is_err());
        assert!(parse_omp_models_json(r#"{"other": []}"#).is_err());
    }

    #[test]
    fn agy_disk_cache_persistence_priority_stale_detection_and_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();

        let make_state = || AppState {
            config: crate::config::AppConfig::resolve(
                Some(data_dir.clone()),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(home.clone()),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db: db.clone(),
            crypto: crypto.clone(),
        };

        let card_id = "agy-disk-cache-i135".to_string();
        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            HOST_DEFAULT_HOME_SENTINEL.to_string(),
        );
        let mut summary = ProfileSummary {
            id: card_id.clone(),
            agent: AgentKind::Antigravity,
            name: "Agy Disk Test".to_string(),
            auth_kind: AuthKind::OAuth,
            base_url: None,
            model: Some("gemini-4-neon".to_string()),
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: true,
            created_at: "2026-12-01T00:00:00Z".to_string(),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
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
        };
        let row = ProfileRow {
            summary: summary.clone(),
            encrypted_payload: crypto.encrypt_json(&payload).unwrap().into_bytes(),
        };
        db.insert_profile(&row).unwrap();
        db.update_runtime_settings(
            &card_id,
            Some(&ProfileRuntimeSettings {
                default_thinking_level: Some("high".to_string()),
                ..Default::default()
            }),
            "2026-12-01T00:00:00Z",
        )
        .unwrap();
        db.set_active_default(AgentKind::Antigravity, &card_id, "2026-12-01T00:00:00Z")
            .unwrap();

        // 1. Zero cache exists -> is_fallback == true, falls back to official_runtime_model_options
        let (models0, fb0, ts0, stale0) =
            resolve_agy_models_with_meta(Some(&data_dir), &summary, None);
        assert!(fb0, "must report is_fallback=true when zero cache exists");
        assert!(ts0.is_none());
        assert!(stale0);
        assert_eq!(
            models0,
            official_runtime_model_options(AgentKind::Antigravity)
        );
        // Zero cache -> is_agy_model_valid_in_cache fails open (true)
        assert!(is_agy_model_valid_in_cache(
            Some(&data_dir),
            &card_id,
            None,
            "gemini-2.5-pro"
        ));

        // 2. Write agy-models-cache.json -> overrides old DB persisted cache & official fallback
        let fresh_models = vec![
            RuntimeModelOption {
                id: "gemini-2.5-pro".to_string(),
                name: Some("Gemini 2.5 Pro".to_string()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "high".into()]),
            },
            RuntimeModelOption {
                id: "claude-sonnet-4-6".to_string(),
                name: Some("Claude Sonnet 4.6".to_string()),
                context_window: None,
                reasoning_levels: Some(vec!["medium".into(), "high".into()]),
            },
        ];
        let written_at = agy_disk_cache_write(&data_dir, &fresh_models).unwrap();
        assert!(agy_disk_cache_path(&data_dir).is_file());
        assert!(!agy_cache_is_stale(Some(&written_at)));
        assert!(agy_cache_is_stale(None));
        assert!(agy_cache_is_stale(Some("2020-01-01T00:00:00Z")));

        let old_db_cache = vec![RuntimeModelOption {
            id: "gemini-4-neon".to_string(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        }];
        summary.cached_models = Some(old_db_cache.clone());
        let (models1, fb1, ts1, stale1) =
            resolve_agy_models_with_meta(Some(&data_dir), &summary, Some(old_db_cache));
        assert!(!fb1, "disk cache must clear is_fallback");
        assert_eq!(ts1.as_deref(), Some(written_at.as_str()));
        assert!(!stale1);
        assert_eq!(models1, fresh_models);

        // 3. detect_stale_agy_model + get_profile_runtime_settings must warn without mutating settings.json
        let agy_cli_dir = home.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&agy_cli_dir).unwrap();
        let settings_file = agy_cli_dir.join("settings.json");
        let original_settings = r#"{"model":"gemini-4-neon","effort":"high"}"#;
        std::fs::write(&settings_file, original_settings).unwrap();

        let (warn, sugg) = detect_stale_agy_model(Some("gemini-4-neon"), &fresh_models, false);
        assert!(warn.as_deref().is_some_and(|w| w.contains("gemini-4-neon")));
        assert_eq!(sugg, vec!["gemini-2.5-pro", "claude-sonnet-4-6"]);
        assert_eq!(
            detect_stale_agy_model(Some("gemini-2.5-pro"), &fresh_models, false).0,
            None
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        let resp = rt
            .block_on(get_profile_runtime_settings(
                State(make_state()),
                Path(card_id.clone()),
            ))
            .unwrap()
            .0;
        assert_eq!(resp.is_fallback, Some(false));
        assert_eq!(resp.cached_at.as_deref(), Some(written_at.as_str()));
        assert!(resp
            .stale_model_warning
            .as_deref()
            .is_some_and(|w| w.contains("gemini-4-neon")));
        assert_eq!(
            resp.suggested_models,
            vec![
                "gemini-2.5-pro".to_string(),
                "claude-sonnet-4-6".to_string()
            ]
        );
        // Must NEVER auto-mutate host settings.json
        assert_eq!(
            std::fs::read_to_string(&settings_file).unwrap(),
            original_settings
        );

        // 4. is_agy_model_valid_in_cache rejects obsolete model names & rotate_capabilities omits them
        assert!(!is_agy_model_valid_in_cache(
            Some(&data_dir),
            &card_id,
            None,
            "gemini-4-neon"
        ));
        assert!(is_agy_model_valid_in_cache(
            Some(&data_dir),
            &card_id,
            None,
            "GEMINI-2.5-PRO"
        ));

        let rot_caps = crate::api::system::build_rotate_capabilities_response_with_data_dir(
            &db,
            &crypto,
            &home,
            Some(&data_dir),
            &|_| true,
        )
        .unwrap();
        let agy_cap = rot_caps
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Antigravity)
            .unwrap();
        assert_eq!(
            agy_cap.default_model, None,
            "obsolete defaultModel must be omitted"
        );
        assert_eq!(
            agy_cap.default_effort, None,
            "effort tied to obsolete model must be omitted"
        );
        assert_eq!(
            agy_cap
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["gemini-2.5-pro", "claude-sonnet-4-6"]
        );

        // 5. Probe failure preserves existing disk cache (C179/R1-2: failed `agy models`
        //    falling back to disk cache with warning reports is_fallback=true); failing probe
        //    with zero cache also returns is_fallback=true.
        let _bin_guard = AGY_MODELS_BIN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct AgyBinEnvGuard(Option<std::ffi::OsString>);
        impl Drop for AgyBinEnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => std::env::set_var(AGY_MODELS_BIN_ENV, v),
                    None => std::env::remove_var(AGY_MODELS_BIN_ENV),
                }
            }
        }
        let _env_restore = AgyBinEnvGuard(std::env::var_os(AGY_MODELS_BIN_ENV));
        let fail_script = tmp.path().join("mock-agy-fail.sh");
        std::fs::write(&fail_script, "#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fail_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var(AGY_MODELS_BIN_ENV, &fail_script);

        let preserved = rt
            .block_on(refresh_profile_runtime_models_inner(
                &make_state(),
                &card_id,
            ))
            .unwrap()
            .0;
        assert_eq!(preserved.is_fallback, Some(true));
        assert_eq!(preserved.source, "agy-disk-cache");
        assert_eq!(preserved.models, fresh_models);
        assert!(preserved
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("保留")));

        // Remove disk cache & test zero-cache fallback
        std::fs::remove_file(agy_disk_cache_path(&data_dir)).unwrap();
        let fb_resp = rt
            .block_on(refresh_profile_runtime_models_inner(
                &make_state(),
                &card_id,
            ))
            .unwrap()
            .0;
        assert_eq!(fb_resp.is_fallback, Some(true));
        assert_eq!(fb_resp.source, "builtin");
        assert_eq!(
            fb_resp.models,
            official_runtime_model_options(AgentKind::Antigravity)
        );

        // 6. Successful agy probe via refresh_agy_models_into_caches writes disk + DB + rotate snapshot
        let ok_script = tmp.path().join("mock-agy-ok.sh");
        std::fs::write(
            &ok_script,
            "#!/bin/sh\necho 'Fetching available models...'\nprintf 'gemini-2.5-flash\\tGemini 2.5 Flash (Low)\\n'\nprintf 'gemini-2.5-flash-high\\tGemini 2.5 Flash (High)\\n'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ok_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var(AGY_MODELS_BIN_ENV, &ok_script);
        let refreshed = rt
            .block_on(refresh_agy_models_into_caches(make_state()))
            .unwrap();
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].id, "gemini-2.5-flash");
        assert!(agy_disk_cache_read(&data_dir).is_some());
        assert!(data_dir.join("rotate-capabilities.json").is_file());
    }
    // ==================== Stage-088 S9-A: TOML dispatch / D3 / C158 ====================

    fn d3_test_state(tmp: &tempfile::TempDir) -> AppState {
        let data_dir = tmp.path().join("data");
        let user_home = tmp.path().join("home");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        let crypto = crate::crypto::CryptoService::load_or_create(&data_dir).unwrap();
        let db = crate::db::Db::open(&data_dir.join("agent_panel.db")).unwrap();
        AppState {
            config: crate::config::AppConfig::resolve(
                Some(data_dir),
                Some(user_home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(user_home),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        }
    }

    fn d3_summary(id: &str, agent: AgentKind, auth_kind: AuthKind) -> ProfileSummary {
        ProfileSummary {
            id: id.to_string(),
            agent,
            name: format!("{id} card"),
            auth_kind,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: "2026-12-06T00:00:00Z".to_string(),
            updated_at: "2026-12-06T00:00:00Z".to_string(),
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
        }
    }

    fn d3_insert_profile(
        state: &AppState,
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        payload: &SecretPayload,
    ) -> ProfileRow {
        let row = ProfileRow {
            summary: d3_summary(id, agent, auth_kind),
            encrypted_payload: state.crypto.encrypt_json(payload).unwrap().into_bytes(),
        };
        state.db.insert_profile(&row).unwrap();
        row
    }

    /// Minimal valid agent definition carrying only the requested `[models]`
    /// body (all runtime tables declared unsupported). Placed under
    /// `<data_dir>/agents` so `load_agent_config` resolves it without touching
    /// process-wide env vars.
    fn d3_write_agent_config(state: &AppState, id: &str, models_body: &str) {
        let runtime_tables = [
            "default_model",
            "default_thinking",
            "per_model_thinking",
            "subagent_model",
            "subagent_thinking",
            "compact_toggle",
            "compact_trigger",
            "compact_keep_recent",
            "compact_per_model",
        ]
        .iter()
        .map(|name| format!("[runtime.{name}]\nsupport = \"no\"\n"))
        .collect::<Vec<_>>()
        .join("\n");
        let raw = format!(
            "schema_version = 1\n\n[identity]\nid = \"{id}\"\ndisplay_name = \"Test {id}\"\npanel_config = true\n\n{runtime_tables}\n[models]\n{models_body}\n"
        );
        let dir = state.config.data_dir.join("agents");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{id}.toml")), raw).unwrap();
        crate::agent_config::load_agent_config_from_dir(&dir, id).unwrap();
    }

    fn d3_write_script(path: &FsPath, body: &str) {
        std::fs::write(path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn parse_opencode_models_output_strips_ansi_skips_headers_and_dedupes() {
        let stdout = "\u{1b}[32mopencode/big-pickle\u{1b}[0m\nModels:\nprovider/model\nplain-slug\nOPENCODE/BIG-PICKLE\nnot a model line\nhttps://opencode.ai/models\n";
        let parsed = parse_opencode_models_output(stdout);
        assert_eq!(
            parsed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["opencode/big-pickle", "plain-slug"]
        );
    }

    #[tokio::test]
    async fn opencode_cli_models_env_override_replaces_only_binary() {
        let _guard = OPENCODE_MODELS_BIN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                    None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
                }
            }
        }
        let _restore = EnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock-opencode-env.sh");
        d3_write_script(&script, "#!/bin/sh\nprintf 'env/one\\nenv/two\\n'\n");
        std::env::set_var(OPENCODE_MODELS_BIN_ENV, &script);
        let models = opencode_cli_models(
            Some("this-binary-does-not-exist models"),
            &tmp.path().to_path_buf(),
        )
        .await
        .unwrap();
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["env/one", "env/two"]
        );
    }

    #[tokio::test]
    async fn refresh_models_dispatches_opencode_command_and_error_falls_back_to_toml() {
        let _env_guard = OPENCODE_MODELS_BIN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct ClearEnvGuard(Option<std::ffi::OsString>);
        impl Drop for ClearEnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                    None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
                }
            }
        }
        let _clear_env = ClearEnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
        std::env::remove_var(OPENCODE_MODELS_BIN_ENV);
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let script = tmp.path().join("mock-opencode.sh");
        d3_write_script(
            &script,
            "#!/bin/sh\nprintf '\\033[32mopencode/big-pickle\\033[0m\\nModels:\\nprovider/model\\nplain-slug\\nOPENCODE/BIG-PICKLE\\n'\n",
        );
        d3_write_agent_config(
            &state,
            "opencode",
            &format!(
                "live_source = \"command\"\nlive_command = \"{} models\"\nlive_parser = \"opencode-models\"\n\n[models.fallback.\"opencode/fallback-only\"]\norder = 1\ndisplay = \"Fallback Only\"\n",
                script.display()
            ),
        );
        let oc_dir = state.config.user_home.join(".config").join("opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(oc_dir.join("opencode.json"), r#"{"model":"host-single"}"#).unwrap();
        d3_insert_profile(
            &state,
            "oc-live",
            AgentKind::Opencode,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );

        let refreshed = refresh_profile_runtime_models_inner(&state, "oc-live")
            .await
            .unwrap()
            .0;
        assert_eq!(refreshed.source, "opencode-models");
        assert_eq!(refreshed.is_fallback, Some(false));
        assert!(refreshed.warning.is_none());
        // R1-2: live success returns strictly live models without merging local `host-single`.
        assert_eq!(
            refreshed
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode/big-pickle", "plain-slug"]
        );
        assert_eq!(
            state
                .db
                .get_profile_cached_models("oc-live")
                .unwrap()
                .unwrap()
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode/big-pickle", "plain-slug"]
        );

        // Probe failure (including empty output) degrades to TOML fallback +
        // host config, with `is_fallback = true` and a warning.
        d3_write_script(&script, "#!/bin/sh\nexit 3\n");
        let fallback = refresh_profile_runtime_models_inner(&state, "oc-live")
            .await
            .unwrap()
            .0;
        assert_eq!(fallback.source, "official+host");
        assert_eq!(fallback.is_fallback, Some(true));
        assert!(fallback
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("opencode models") && w.contains("兜底")));
        assert_eq!(
            fallback
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["opencode/fallback-only", "host-single"]
        );
    }

    #[tokio::test]
    async fn opencode_live_enriches_local_variants_without_adding_host_models() {
        let _env_guard = OPENCODE_MODELS_BIN_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        struct EnvGuard(Option<std::ffi::OsString>);
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var(OPENCODE_MODELS_BIN_ENV, value),
                    None => std::env::remove_var(OPENCODE_MODELS_BIN_ENV),
                }
            }
        }
        let _restore = EnvGuard(std::env::var_os(OPENCODE_MODELS_BIN_ENV));
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let script = tmp.path().join("mock-opencode-variants.sh");
        d3_write_script(
            &script,
            "#!/bin/sh\nprintf 'fixture/demo\\nfixture/live-only\\n'\n",
        );
        std::env::set_var(OPENCODE_MODELS_BIN_ENV, &script);
        d3_write_agent_config(
            &state,
            "opencode",
            &format!(
                "live_source = \"command\"\nlive_command = \"{} models\"\nlive_parser = \"opencode-models\"\n\n[models.fallback.\"opencode/fallback-only\"]\norder = 1\ndisplay = \"Fallback Only\"\n",
                script.display()
            ),
        );
        let oc_dir = state.config.user_home.join(".config").join("opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(
            oc_dir.join("opencode.json"),
            r#"{
                "provider": {
                    "fixture": {
                        "models": {
                            "demo": {"variants": {"fast": {}, "deep": {}}},
                            "host-only": {"variants": {"slow": {}}}
                        }
                    },
                    "other": {"models": {"demo": {"variants": {"othervar": {}}}}}
                }
            }"#,
        )
        .unwrap();
        d3_insert_profile(
            &state,
            "oc-live-variants",
            AgentKind::Opencode,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );

        let refreshed = refresh_profile_runtime_models_inner(&state, "oc-live-variants")
            .await
            .unwrap()
            .0;
        assert_eq!(refreshed.source, "opencode-models");
        assert_eq!(refreshed.is_fallback, Some(false));
        assert!(refreshed.warning.is_none());
        assert_eq!(
            refreshed
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["fixture/demo", "fixture/live-only"]
        );
        assert!(!refreshed.models.iter().any(|m| m.id == "host-only"));
        let demo = refreshed
            .models
            .iter()
            .find(|m| m.id == "fixture/demo")
            .unwrap();
        assert_eq!(
            demo.reasoning_levels.as_deref(),
            Some(["deep".to_string(), "fast".to_string()].as_slice())
        );
        let live_only = refreshed
            .models
            .iter()
            .find(|m| m.id == "fixture/live-only")
            .unwrap();
        assert!(live_only.reasoning_levels.is_none());

        let settings = get_profile_runtime_settings(
            State(state.clone()),
            Path("oc-live-variants".to_string()),
        )
        .await
        .unwrap()
        .0;
        assert_eq!(settings.available_models.len(), 2);
        assert!(!settings
            .available_models
            .iter()
            .any(|m| m.id == "host-only"));
        let demo = settings
            .available_models
            .iter()
            .find(|m| m.id == "fixture/demo")
            .unwrap();
        assert_eq!(
            demo.reasoning_levels.as_deref(),
            Some(["deep".to_string(), "fast".to_string()].as_slice())
        );
        let live_only = settings
            .available_models
            .iter()
            .find(|m| m.id == "fixture/live-only")
            .unwrap();
        assert!(live_only.reasoning_levels.is_none());
    }

    #[tokio::test]
    async fn refresh_models_codex_catalog_prefers_card_dir_then_host_then_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_write_agent_config(
            &state,
            "codex",
            "live_source = \"cli_cache\"\nlive_parser = \"codex-model-catalog\"\n\n[models.fallback.\"codex/fallback-only\"]\norder = 1\ndisplay = \"Codex Fallback\"\n",
        );
        let host_dir = state.config.user_home.join(".codex");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(
            host_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"host-live","display_name":"Host Live","supported_reasoning_levels":["low","high"]}]}"#,
        )
        .unwrap();
        let account_dir = state.config.data_dir.join("accounts/codex/acct-1");
        std::fs::create_dir_all(&account_dir).unwrap();
        std::fs::write(
            account_dir.join("models_cache.json"),
            r#"{"models":[{"slug":"account-live","display_name":"Account Live","context_window":200000,"supported_reasoning_levels":["low","high"]}]}"#,
        )
        .unwrap();
        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
            account_dir.display().to_string(),
        );
        d3_insert_profile(
            &state,
            "codex-cache",
            AgentKind::Codex,
            AuthKind::OAuth,
            &payload,
        );

        let card = refresh_profile_runtime_models_inner(&state, "codex-cache")
            .await
            .unwrap()
            .0;
        assert_eq!(card.source, "codex-models-cache");
        assert_eq!(card.models.len(), 1);
        assert_eq!(card.models[0].id, "account-live");
        assert_eq!(card.models[0].name.as_deref(), Some("Account Live"));
        assert_eq!(card.models[0].context_window, Some(200_000));

        // Card-dir cache missing -> host `~/.codex/models_cache.json`.
        std::fs::remove_file(account_dir.join("models_cache.json")).unwrap();
        let host = refresh_profile_runtime_models_inner(&state, "codex-cache")
            .await
            .unwrap()
            .0;
        assert_eq!(host.source, "codex-models-cache");
        assert_eq!(
            host.models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["host-live"]
        );

        // Both caches missing -> TOML `[models.fallback]` builtin list.
        std::fs::remove_file(host_dir.join("models_cache.json")).unwrap();
        let builtin = refresh_profile_runtime_models_inner(&state, "codex-cache")
            .await
            .unwrap()
            .0;
        assert_eq!(builtin.source, "builtin");
        assert_eq!(
            builtin
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["codex/fallback-only"]
        );
        assert!(builtin.warning.is_some());
    }

    #[tokio::test]
    async fn codex_third_party_api_refresh_preserves_manual_model_and_reports_not_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let body = r#"{"data":[{"id":"api-live-only"}]}"#;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let payload = SecretPayload {
            api_key: Some("sk-codex-at4".to_string()),
            base_url: Some(format!("http://{addr}/v1")),
            model: Some("api-local-only".to_string()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                serde_json::json!([{
                    "id": "api-local-only",
                    "contextWindow": 200000,
                    "reasoningLevels": ["low", "high"]
                }])
                .to_string(),
            )]),
            ..Default::default()
        };
        d3_insert_profile(
            &state,
            "codex-api-at4",
            AgentKind::Codex,
            AuthKind::ApiKey,
            &payload,
        );

        let refreshed = refresh_profile_runtime_models_inner(&state, "codex-api-at4")
            .await
            .unwrap()
            .0;
        server.abort();
        assert_eq!(refreshed.source, "upstream");
        assert_eq!(refreshed.is_fallback, Some(false));
        let ids = refreshed
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>();
        assert!(
            ids.contains(&"api-local-only"),
            "manual model must be preserved: {ids:?}"
        );
        assert!(
            ids.contains(&"api-live-only"),
            "upstream model must be merged: {ids:?}"
        );
    }

    #[tokio::test]
    async fn refresh_models_none_live_source_returns_toml_fallback_only() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_write_agent_config(
            &state,
            "grok",
            "live_source = \"none\"\nlive_parser = \"none\"\n\n[models.fallback.\"grok/test-fallback\"]\norder = 1\ndisplay = \"Grok Test\"\n",
        );
        let grok_dir = state.config.user_home.join(".grok");
        std::fs::create_dir_all(&grok_dir).unwrap();
        std::fs::write(
            grok_dir.join("config.toml"),
            "model = \"host-should-not-appear\"\n",
        )
        .unwrap();
        d3_insert_profile(
            &state,
            "grok-none",
            AgentKind::Grok,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );

        let resp = refresh_profile_runtime_models_inner(&state, "grok-none")
            .await
            .unwrap()
            .0;
        assert_eq!(resp.source, "builtin");
        assert_eq!(
            resp.models
                .iter()
                .map(|m| (m.id.as_str(), m.name.as_deref()))
                .collect::<Vec<_>>(),
            vec![("grok/test-fallback", Some("Grok Test"))]
        );
    }

    fn codex_api_payload() -> SecretPayload {
        let configs = serde_json::json!([
            {"id":"gpt-5.1","contextWindow":400000,"reasoningLevels":["low","medium","high"]},
            {"id":"gpt-5.1-codex","contextWindow":400000,"reasoningLevels":["low","high"]}
        ]);
        SecretPayload {
            api_key: Some("sk-codex-d3-test".to_string()),
            provider_options: HashMap::from([(
                "codexModelConfigs".to_string(),
                configs.to_string(),
            )]),
            ..Default::default()
        }
    }

    #[test]
    fn codex_d3_rejects_out_of_list_subagent_and_unsupported_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_insert_profile(
            &state,
            "codex-d3-api",
            AgentKind::Codex,
            AuthKind::ApiKey,
            &codex_api_payload(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();

        let out_of_list = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1".into()),
            subagent_model: Some("gpt-5-codex".into()),
            ..Default::default()
        };
        let err = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("codex-d3-api".to_string()),
                Json(out_of_list),
            ))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("subagentModel"), "{}", err.message);

        let unsupported_level = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1".into()),
            subagent_model: Some("gpt-5.1-codex".into()),
            subagent_thinking_level: Some("ultra".into()),
            ..Default::default()
        };
        let err = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("codex-d3-api".to_string()),
                Json(unsupported_level),
            ))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(
            err.message.contains("subagentThinkingLevel"),
            "{}",
            err.message
        );
    }

    #[test]
    fn codex_d3_api_default_level_clears_per_model_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_insert_profile(
            &state,
            "codex-d3-clean",
            AgentKind::Codex,
            AuthKind::ApiKey,
            &codex_api_payload(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let settings = ProfileRuntimeSettings {
            default_model: Some("gpt-5.1".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([
                ("gpt-5.1".to_string(), "low".to_string()),
                ("gpt-5.1-codex".to_string(), "high".to_string()),
            ]),
            ..Default::default()
        };
        let updated = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("codex-d3-clean".to_string()),
                Json(settings),
            ))
            .unwrap()
            .0;
        assert_eq!(
            updated
                .runtime_settings
                .as_ref()
                .unwrap()
                .default_thinking_level
                .as_deref(),
            Some("high")
        );
        assert!(
            updated
                .runtime_settings
                .as_ref()
                .unwrap()
                .model_thinking_levels
                .is_empty(),
            "API card defaultThinkingLevel must clear modelThinkingLevels"
        );
    }

    #[test]
    fn codex_d3_official_card_strips_per_model_thinking_and_compact_maps() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_insert_profile(
            &state,
            "codex-d3-official",
            AgentKind::Codex,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );
        let model = official_runtime_model_options_for_paths(
            AgentKind::Codex,
            &state.config.data_dir,
            &state.config.user_home,
        )
        .first()
        .unwrap()
        .id
        .clone();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let settings = ProfileRuntimeSettings {
            default_model: Some(model.clone()),
            default_thinking_level: Some("low".into()),
            model_thinking_levels: HashMap::from([(model.clone(), "ultra".to_string())]),
            model_compact_overrides: HashMap::from([(model.clone(), 200_000)]),
            ..Default::default()
        };
        let updated = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("codex-d3-official".to_string()),
                Json(settings),
            ))
            .unwrap()
            .0;
        let stored = updated.runtime_settings.as_ref().unwrap();
        assert!(stored.model_thinking_levels.is_empty());
        assert!(stored.model_compact_overrides.is_empty());
        assert_eq!(stored.default_model.as_deref(), Some(model.as_str()));
    }

    #[test]
    fn claude_max_default_level_is_accepted_but_per_model_max_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        d3_insert_profile(
            &state,
            "claude-d3-max",
            AgentKind::Claude,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();

        let default_max = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4-6".into()),
            default_thinking_level: Some("max".into()),
            ..Default::default()
        };
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("claude-d3-max".to_string()),
                Json(default_max),
            ))
            .unwrap_or_else(|e| {
                panic!("default max must be accepted: {} ({})", e.message, e.status)
            });

        let per_model_max = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([(
                "claude-sonnet-4-6".to_string(),
                "max".to_string(),
            )]),
            ..Default::default()
        };
        let err = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("claude-d3-max".to_string()),
                Json(per_model_max),
            ))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("max"), "{}", err.message);
    }

    #[test]
    fn agy_write_path_injects_live_labels_and_validates_compact_expressions() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let profile_id = "agy-d3-labels";
        let target_home = tmp.path().join("agy-account");
        std::fs::create_dir_all(&target_home).unwrap();
        let live_models = vec![RuntimeModelOption {
            id: "live-neon".to_string(),
            name: Some("Live Neon".to_string()),
            context_window: None,
            reasoning_levels: Some(vec!["low".to_string(), "high".to_string()]),
        }];
        agy_models_cache_write(profile_id, &live_models);

        let mut payload = SecretPayload::default();
        payload.extra_env.insert(
            AGY_ACCOUNT_HOME_ENV.to_string(),
            target_home.display().to_string(),
        );
        d3_insert_profile(
            &state,
            profile_id,
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &payload,
        );
        let labels = build_agy_model_labels(
            &state.config.data_dir,
            &state.config.user_home,
            Some(profile_id),
            None,
        );
        assert_eq!(
            labels.get(&crate::providers::agy_label_lookup_key("live-neon", None)),
            Some(&"Live Neon".to_string())
        );
        assert_eq!(
            labels.get(&crate::providers::agy_label_lookup_key(
                "live-neon",
                Some("high")
            )),
            Some(&"Live Neon (High)".to_string())
        );
        assert_eq!(
            labels.get(&crate::providers::agy_label_lookup_key(
                "gemini-4-neon",
                None
            )),
            Some(&"Gemini 4 Neon".to_string())
        );

        let rt = tokio::runtime::Runtime::new().unwrap();
        let accepted = ProfileRuntimeSettings {
            default_model: Some("live-neon".into()),
            default_thinking_level: Some("high".into()),
            auto_compact_trigger_expr: Some("20%".into()),
            ..Default::default()
        };
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
                Json(accepted.clone()),
            ))
            .unwrap_or_else(|e| {
                panic!("valid agy settings rejected: {} ({})", e.message, e.status)
            });
        let settings_path = target_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        let val: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(val["model"], "Live Neon (High)");
        let env_path = settings_path.parent().unwrap().join(".codinghub-env");
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=20%\n"
        );

        let mut scaled = accepted.clone();
        scaled.auto_compact_trigger_expr = Some("800K".into());
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
                Json(scaled),
            ))
            .unwrap_or_else(|e| panic!("800K rejected: {} ({})", e.message, e.status));
        assert_eq!(
            std::fs::read_to_string(&env_path).unwrap(),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=800K\n"
        );

        for raw in ["100%", "9999"] {
            let mut invalid = accepted.clone();
            invalid.auto_compact_trigger_expr = Some(raw.to_string());
            let err = rt
                .block_on(update_profile_runtime_settings(
                    State(state.clone()),
                    Path(profile_id.to_string()),
                    Json(invalid),
                ))
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "expr={raw}");
            assert!(
                err.message.contains("autoCompactTriggerExpr"),
                "expr={raw}: {}",
                err.message
            );
        }
    }

    #[test]
    fn update_global_runtime_settings_merges_default_model_and_keeps_empty_clearing() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let agent_dir = state.config.user_home.join(".pi").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-zai-live"}}"#,
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"models":[{"id":"glm-5.4","name":"GLM 5.4","contextWindow":200000}]}}}"#,
        )
        .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let om = |id: &str| RuntimeModelOption {
            id: id.to_string(),
            ..Default::default()
        };
        let merged = rt
            .block_on(update_global_runtime_settings(
                State(state.clone()),
                Path("pi".to_string()),
                Json(ProfileRuntimeSettings {
                    default_model: Some("glm-5.4".into()),
                    enabled_models: Some(vec![
                        om("zai-coding-cn/glm-5.3"),
                        om("kimi-coding/kimi-k3"),
                    ]),
                    ..Default::default()
                }),
            ))
            .unwrap()
            .0;
        let list = merged.runtime_settings.enabled_models.as_ref().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!(list[2].id, "glm-5.4");
        assert_eq!(list[2].name.as_deref(), Some("GLM 5.4"));
        assert_eq!(list[2].context_window, Some(200_000));
        let settings_path = agent_dir.join("settings.json");
        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(disk["enabledModels"][2], "glm-5.4");

        let full_list = (0..MAX_GLOBAL_ENABLED_MODELS)
            .map(|idx| om(&format!("zai-coding-cn/fill-{idx}")))
            .collect::<Vec<_>>();
        let err = rt
            .block_on(update_global_runtime_settings(
                State(state.clone()),
                Path("pi".to_string()),
                Json(ProfileRuntimeSettings {
                    default_model: Some("zai-coding-cn/glm-5.4".into()),
                    enabled_models: Some(full_list),
                    ..Default::default()
                }),
            ))
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("上限"), "{}", err.message);

        // I-071 preserved: `[]` and `None` clear disk `enabledModels` without
        // inserting the default model.
        let cases: [(Option<Vec<RuntimeModelOption>>, Option<usize>); 2] =
            [(Some(Vec::new()), Some(0)), (None, None)];
        for (empty, expected_len) in cases {
            let cleared = rt
                .block_on(update_global_runtime_settings(
                    State(state.clone()),
                    Path("pi".to_string()),
                    Json(ProfileRuntimeSettings {
                        default_model: Some("glm-5.4".into()),
                        enabled_models: empty,
                        ..Default::default()
                    }),
                ))
                .unwrap()
                .0;
            assert_eq!(
                cleared
                    .runtime_settings
                    .enabled_models
                    .as_ref()
                    .map(|models| models.len()),
                expected_len
            );
            let disk: Value =
                serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
            assert!(disk.get("enabledModels").is_none());
        }
    }

    #[test]
    fn update_global_runtime_settings_propagates_pi_subagents_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let agent_dir = state.config.user_home.join(".pi").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let missing = rt
            .block_on(update_global_runtime_settings(
                State(state.clone()),
                Path("pi".to_string()),
                Json(ProfileRuntimeSettings::default()),
            ))
            .unwrap()
            .0;
        assert!(!missing.capabilities.supports_subagent_model);
        assert!(!missing.capabilities.supports_subagent_thinking);

        let package_dir = agent_dir
            .join("npm")
            .join("node_modules")
            .join("pi-subagents");
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(
            package_dir.join("package.json"),
            r#"{"name":"pi-subagents","version":"1.2.3"}"#,
        )
        .unwrap();
        let installed = rt
            .block_on(update_global_runtime_settings(
                State(state.clone()),
                Path("pi".to_string()),
                Json(ProfileRuntimeSettings::default()),
            ))
            .unwrap()
            .0;
        assert!(installed.capabilities.supports_subagent_model);
        assert!(installed.capabilities.supports_subagent_thinking);
    }

    #[test]
    fn opencode_variants_parse_and_subagent_writes_hash_variant() {
        // R1-3: both live output and local `opencode.json` expose declared
        // `variants` in `reasoning_levels` (missing variants stay `None`),
        // and selecting `"deep"` writes `<model>#deep` while invalid variants 400.
        let live_verbose = "\
zhipu/glm-5
{
  \"name\": \"GLM 5\",
  \"limit\": { \"context\": 200000 },
  \"variants\": { \"fast\": {}, \"deep\": {} }
}
opencode/plain-model
";
        let live_models = parse_opencode_models_output(live_verbose);
        assert_eq!(live_models.len(), 2);
        assert_eq!(live_models[0].id, "zhipu/glm-5");
        assert_eq!(
            live_models[0].reasoning_levels.as_deref(),
            Some(&["deep".to_string(), "fast".to_string()][..])
        );
        assert_eq!(live_models[1].id, "opencode/plain-model");
        assert_eq!(live_models[1].reasoning_levels, None);

        let inline_models = parse_opencode_models_output("opencode/glm-inline#fast,deep\n");
        assert_eq!(inline_models[0].id, "opencode/glm-inline");
        assert_eq!(
            inline_models[0].reasoning_levels.as_deref(),
            Some(&["fast".to_string(), "deep".to_string()][..])
        );

        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let oc_dir = state.config.user_home.join(".config").join("opencode");
        std::fs::create_dir_all(&oc_dir).unwrap();
        std::fs::write(
            oc_dir.join("opencode.json"),
            r#"{"model":"zhipu/glm-5","provider":{"zhipu":{"models":{"glm-5":{"variants":{"fast":{},"deep":{}}},"no-var":{}}}}}"#,
        )
        .unwrap();
        d3_insert_profile(
            &state,
            "oc-var",
            AgentKind::Opencode,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );
        // Active profile so PUT writes `<user_home>/.config/opencode/opencode.json`.
        state
            .db
            .set_active_default(AgentKind::Opencode, "oc-var", "2026-12-06T00:00:00Z")
            .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let got = rt
            .block_on(get_profile_runtime_settings(
                State(state.clone()),
                Path("oc-var".to_string()),
            ))
            .unwrap()
            .0;
        let glm = got
            .available_models
            .iter()
            .find(|m| m.id == "glm-5")
            .expect("glm-5 from opencode.json");
        assert_eq!(
            glm.reasoning_levels.as_deref(),
            Some(&["deep".to_string(), "fast".to_string()][..])
        );
        let no_var = got
            .available_models
            .iter()
            .find(|m| m.id == "no-var")
            .expect("no-var from opencode.json");
        assert_eq!(no_var.reasoning_levels, None);

        // Unlisted variant `"bogus"` is rejected with 400.
        let bad = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("oc-var".to_string()),
                Json(ProfileRuntimeSettings {
                    subagent_model: Some("zhipu/glm-5".into()),
                    subagent_thinking_level: Some("bogus".into()),
                    ..Default::default()
                }),
            ))
            .unwrap_err();
        assert_eq!(bad.status, StatusCode::BAD_REQUEST);

        // Listed variant `"deep"` saves and writes `agent.<id>.variant = "deep"`.
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path("oc-var".to_string()),
                Json(ProfileRuntimeSettings {
                    subagent_model: Some("zhipu/glm-5".into()),
                    subagent_thinking_level: Some("deep".into()),
                    ..Default::default()
                }),
            ))
            .unwrap();
        let written: Value = serde_json::from_str(
            &std::fs::read_to_string(oc_dir.join("opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(written["agent"]["explore"]["model"], "zhipu/glm-5");
        assert_eq!(written["agent"]["explore"]["variant"], "deep");
        assert_eq!(written["agent"]["general"]["model"], "zhipu/glm-5");
        assert_eq!(written["agent"]["general"]["variant"], "deep");
        assert!(written["agent"]["explore"].get("reasoningEffort").is_none());
    }

    // ==================== Stage-089 S4: 面板模型列表能力裁剪 ====================

    fn s4_seed_runtime_settings(state: &AppState, id: &str, settings: &ProfileRuntimeSettings) {
        let updated = state
            .db
            .update_runtime_settings_and_model(id, Some(settings), None, "2026-12-06T00:00:00Z")
            .unwrap();
        assert!(updated, "seed runtime_settings for {id}");
    }

    fn s4_db_runtime_settings(state: &AppState, id: &str) -> ProfileRuntimeSettings {
        state
            .db
            .get_profile(id)
            .unwrap()
            .unwrap_or_else(|| panic!("profile {id} must exist"))
            .summary
            .runtime_settings
            .expect("runtime_settings must stay persisted")
    }

    /// 089 S4：Antigravity 不支持逐模型思考等级——列表/详情/运行设置读路径
    /// 均在内存副本上过滤 `modelThinkingLevels`（保留 defaultModel 与
    /// autoCompactTriggerExpr），且绝不回写 DB；保存时同一 helper 清空
    /// DB 中的历史残留。
    #[test]
    fn agy_unsupported_per_model_thinking_filtered_on_read_and_cleared_on_save() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let profile_id = "agy-s4-capability";
        let account_home = tmp.path().join("agy-account-home");
        std::fs::create_dir_all(&account_home).unwrap();
        let payload = SecretPayload {
            extra_env: HashMap::from([(
                AGY_ACCOUNT_HOME_ENV.to_string(),
                account_home.display().to_string(),
            )]),
            ..Default::default()
        };
        d3_insert_profile(
            &state,
            profile_id,
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &payload,
        );

        let seeded = ProfileRuntimeSettings {
            default_model: Some("gemini-4-neon".to_string()),
            model_thinking_levels: HashMap::from([(
                "gemini-4-neon".to_string(),
                "high".to_string(),
            )]),
            auto_compact_trigger_expr: Some("20%".to_string()),
            ..Default::default()
        };
        s4_seed_runtime_settings(&state, profile_id, &seeded);

        let rt = tokio::runtime::Runtime::new().unwrap();

        // 1) list_profiles：随卡返回能力矩阵，并在响应副本上过滤不支持字段。
        let listed = rt
            .block_on(list_profiles(
                State(state.clone()),
                Query(ListProfilesQuery { agent: None }),
            ))
            .unwrap()
            .0;
        let entry = listed
            .iter()
            .find(|entry| entry.summary.id == profile_id)
            .expect("agy card must be listed");
        let caps = entry
            .runtime_capabilities
            .as_ref()
            .expect("list entry must carry runtime capabilities");
        assert!(
            !caps.supports_per_model_thinking,
            "agy per-model thinking must stay unsupported"
        );
        let listed_settings = entry
            .summary
            .runtime_settings
            .as_ref()
            .expect("runtime settings must be present");
        assert!(listed_settings.model_thinking_levels.is_empty());
        assert_eq!(
            listed_settings.default_model.as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            listed_settings.auto_compact_trigger_expr.as_deref(),
            Some("20%")
        );
        assert_eq!(
            s4_db_runtime_settings(&state, profile_id),
            seeded,
            "list read must never rewrite DB"
        );

        // 2) get_profile_runtime_settings：DB 已存配置同样读时过滤。
        let response = rt
            .block_on(get_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
            ))
            .unwrap()
            .0;
        assert!(!response.capabilities.supports_per_model_thinking);
        assert!(response.runtime_settings.model_thinking_levels.is_empty());
        assert_eq!(
            response.runtime_settings.default_model.as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            response
                .runtime_settings
                .auto_compact_trigger_expr
                .as_deref(),
            Some("20%")
        );
        assert_eq!(
            s4_db_runtime_settings(&state, profile_id),
            seeded,
            "runtime-settings read must never rewrite DB"
        );

        // 3) get_profile：单卡详情同源过滤。
        let detail = rt
            .block_on(get_profile(
                State(state.clone()),
                Path(profile_id.to_string()),
            ))
            .unwrap()
            .0;
        let detail_settings = detail
            .summary
            .runtime_settings
            .as_ref()
            .expect("detail must carry runtime settings");
        assert!(detail_settings.model_thinking_levels.is_empty());
        assert_eq!(
            detail_settings.auto_compact_trigger_expr.as_deref(),
            Some("20%")
        );
        assert_eq!(
            s4_db_runtime_settings(&state, profile_id),
            seeded,
            "profile detail read must never rewrite DB"
        );

        // 4) 保存：即使请求体仍携带历史 per-model thinking，写库前也被清空。
        let saved = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(profile_id.to_string()),
                Json(seeded.clone()),
            ))
            .unwrap()
            .0;
        let saved_settings = saved
            .runtime_settings
            .as_ref()
            .expect("saved settings must be returned");
        assert!(saved_settings.model_thinking_levels.is_empty());
        assert_eq!(
            saved_settings.default_model.as_deref(),
            Some("gemini-4-neon")
        );
        assert_eq!(
            saved_settings.auto_compact_trigger_expr.as_deref(),
            Some("20%")
        );
        let db_saved = s4_db_runtime_settings(&state, profile_id);
        assert!(
            db_saved.model_thinking_levels.is_empty(),
            "save must clear unsupported per-model thinking from DB"
        );
        assert_eq!(db_saved.default_model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(db_saved.auto_compact_trigger_expr.as_deref(), Some("20%"));
        // 落盘同步：无档位时写基座展示名。
        let settings_path = account_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(written["model"], "Gemini 4 Neon");
    }

    /// 089 S4：同库官方 Codex（OAuth）与第三方 Codex（ApiKey）对照——官方卡
    /// 读时过滤 `modelThinkingLevels` / `modelCompactOverrides`、保存后 DB 清空；
    /// API 卡两项均受支持，读与保存均原样保留。
    #[test]
    fn codex_official_vs_api_unsupported_fields_filtered_and_preserved() {
        let tmp = tempfile::tempdir().unwrap();
        let state = d3_test_state(&tmp);
        let official_id = "codex-s4-official";
        let api_id = "codex-s4-api";
        d3_insert_profile(
            &state,
            official_id,
            AgentKind::Codex,
            AuthKind::OAuth,
            &SecretPayload::default(),
        );
        d3_insert_profile(
            &state,
            api_id,
            AgentKind::Codex,
            AuthKind::ApiKey,
            &SecretPayload {
                api_key: Some("fixture-codex-s4-api-key".to_string()),
                ..Default::default()
            },
        );

        let official_model = official_runtime_model_options_for_paths(
            AgentKind::Codex,
            &state.config.data_dir,
            &state.config.user_home,
        )
        .first()
        .unwrap()
        .id
        .clone();
        let api_model = "gpt-5.1".to_string();
        let seeded_with_maps = |model: &str| ProfileRuntimeSettings {
            default_model: Some(model.to_string()),
            model_thinking_levels: HashMap::from([(model.to_string(), "low".to_string())]),
            model_compact_overrides: HashMap::from([(model.to_string(), 200_000)]),
            ..Default::default()
        };
        let official_seeded = seeded_with_maps(&official_model);
        let api_seeded = seeded_with_maps(&api_model);
        s4_seed_runtime_settings(&state, official_id, &official_seeded);
        s4_seed_runtime_settings(&state, api_id, &api_seeded);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let listed = rt
            .block_on(list_profiles(
                State(state.clone()),
                Query(ListProfilesQuery { agent: None }),
            ))
            .unwrap()
            .0;
        let official_entry = listed
            .iter()
            .find(|entry| entry.summary.id == official_id)
            .expect("official codex card must be listed");
        let api_entry = listed
            .iter()
            .find(|entry| entry.summary.id == api_id)
            .expect("api-key codex card must be listed");
        let official_caps = official_entry.runtime_capabilities.as_ref().unwrap();
        assert!(!official_caps.supports_per_model_thinking);
        assert!(!official_caps.supports_per_model_compact);
        let api_caps = api_entry.runtime_capabilities.as_ref().unwrap();
        assert!(api_caps.supports_per_model_thinking);
        assert!(api_caps.supports_per_model_compact);

        let official_listed = official_entry.summary.runtime_settings.as_ref().unwrap();
        assert!(official_listed.model_thinking_levels.is_empty());
        assert!(official_listed.model_compact_overrides.is_empty());
        assert_eq!(
            official_listed.default_model.as_deref(),
            Some(official_model.as_str())
        );
        let api_listed = api_entry.summary.runtime_settings.as_ref().unwrap();
        assert_eq!(
            api_listed
                .model_thinking_levels
                .get(&api_model)
                .map(String::as_str),
            Some("low")
        );
        assert_eq!(
            api_listed.model_compact_overrides.get(&api_model),
            Some(&200_000)
        );
        assert_eq!(
            s4_db_runtime_settings(&state, official_id),
            official_seeded,
            "list read must not rewrite the official card"
        );
        assert_eq!(
            s4_db_runtime_settings(&state, api_id),
            api_seeded,
            "list read must not rewrite the api-key card"
        );

        // 单卡运行设置读路径与列表同源。
        let official_read = rt
            .block_on(get_profile_runtime_settings(
                State(state.clone()),
                Path(official_id.to_string()),
            ))
            .unwrap()
            .0;
        assert!(!official_read.capabilities.supports_per_model_thinking);
        assert!(!official_read.capabilities.supports_per_model_compact);
        assert!(official_read
            .runtime_settings
            .model_thinking_levels
            .is_empty());
        assert!(official_read
            .runtime_settings
            .model_compact_overrides
            .is_empty());
        assert_eq!(
            s4_db_runtime_settings(&state, official_id),
            official_seeded,
            "official runtime-settings read must not rewrite DB"
        );
        let api_read = rt
            .block_on(get_profile_runtime_settings(
                State(state.clone()),
                Path(api_id.to_string()),
            ))
            .unwrap()
            .0;
        assert!(api_read.capabilities.supports_per_model_thinking);
        assert!(api_read.capabilities.supports_per_model_compact);
        assert_eq!(
            api_read
                .runtime_settings
                .model_thinking_levels
                .get(&api_model)
                .map(String::as_str),
            Some("low")
        );
        assert_eq!(
            api_read
                .runtime_settings
                .model_compact_overrides
                .get(&api_model),
            Some(&200_000)
        );
        assert_eq!(
            s4_db_runtime_settings(&state, api_id),
            api_seeded,
            "api runtime-settings read must not rewrite DB"
        );

        // 官方卡保存一次：DB 中两项不支持字段被清空，支持的 defaultModel 保留。
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(official_id.to_string()),
                Json(official_seeded.clone()),
            ))
            .unwrap();
        let official_db = s4_db_runtime_settings(&state, official_id);
        assert!(official_db.model_thinking_levels.is_empty());
        assert!(official_db.model_compact_overrides.is_empty());
        assert_eq!(
            official_db.default_model.as_deref(),
            Some(official_model.as_str())
        );

        // API 卡未设全局思考时保存一次：两项均保留。
        assert!(api_seeded.default_thinking_level.is_none());
        let _ = rt
            .block_on(update_profile_runtime_settings(
                State(state.clone()),
                Path(api_id.to_string()),
                Json(api_seeded.clone()),
            ))
            .unwrap();
        let api_db = s4_db_runtime_settings(&state, api_id);
        assert_eq!(
            api_db
                .model_thinking_levels
                .get(&api_model)
                .map(String::as_str),
            Some("low")
        );
        assert_eq!(
            api_db.model_compact_overrides.get(&api_model),
            Some(&200_000)
        );
        assert_eq!(api_db.default_model.as_deref(), Some(api_model.as_str()));
    }

    fn write_omp_test_db(omp_dir: &FsPath) {
        let conn = rusqlite::Connection::open(omp_dir.join("agent.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE auth_credentials (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                credential_type TEXT,
                data TEXT,
                salt TEXT,
                disabled_cause TEXT,
                identity_key TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "zhipu-coding-plan",
                "api_key",
                concat!("sk-", "omp-secret-leak-test-9999"),
                "salt-omp-secret-leak-test-9999",
                Option::<String>::None,
                "identity-omp-secret-leak-test-9999"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "opencode-go",
                "api_key",
                concat!("sk-", "omp-secret-leak-test-9999"),
                "salt-omp-secret-leak-test-9999",
                Option::<String>::None,
                "identity-omp-secret-leak-test-9999"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "kimi-code",
                "oauth",
                concat!("sk-", "omp-secret-leak-test-9999"),
                "salt-omp-secret-leak-test-9999",
                Some("revoked"),
                "identity-omp-secret-leak-test-9999"
            ],
        )
        .unwrap();
    }

    fn omp_file_snapshot(path: &FsPath) -> (Vec<u8>, Option<std::time::SystemTime>) {
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).unwrap().modified().ok(),
        )
    }

    #[test]
    fn omp_providers_empty_dir_returns_empty_without_creating_files() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        let before: Vec<_> = std::fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();

        let response = collect_omp_providers(&omp_dir);
        assert!(response.providers.is_empty());
        assert_eq!(response.config_summary, OmpConfigSummary::default());
        assert!(response.warning.is_none());

        let after: Vec<_> = std::fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn omp_providers_merge_sources_without_leaking_secrets_or_touching_files() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        write_omp_test_db(&omp_dir);
        std::fs::write(
            omp_dir.join("models.yml"),
            r#"providers:
  zhipu-coding-plan:
    name: "智谱 Coding Plan"
    baseUrl: "https://api.zhipu.test/v4"
    api: openai-completions
    apiKey: sk-yaml-secret-8888
    models:
      glm-5:
        name: nested-must-not-override
        apiKey: sk-yaml-secret-8888
        token: sk-yaml-secret-8888
"#,
        )
        .unwrap();
        std::fs::write(
            omp_dir.join("auth.json"),
            r#"{
  "kimi-code": { "type": "oauth", "key": "sk-json-secret-7777", "access": "sk-json-secret-7777" },
  "zhipu-coding-plan": { "key": "sk-json-secret-7777" },
  "deepseek": { "type": "api_key", "key": "sk-json-secret-7777" }
}"#,
        )
        .unwrap();
        std::fs::write(
            omp_dir.join("config.yml"),
            r#"defaultModel: k3.1-pro
defaultProvider: kimi-code
enabledModels:
  - kimi-code/k3.1-pro
  - opencode-go/deepseek-v4.1-flash:max
modelRoles:
  default: kimi-code/k3.1-pro:high
  task: opencode-go/deepseek-v4.1-flash:max
"#,
        )
        .unwrap();
        let paths = [
            omp_dir.join("agent.db"),
            omp_dir.join("models.yml"),
            omp_dir.join("auth.json"),
            omp_dir.join("config.yml"),
        ];
        let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

        let response = collect_omp_providers(&omp_dir);

        assert!(response.warning.is_none());
        let ids: Vec<_> = response
            .providers
            .iter()
            .map(|provider| provider.provider_id.as_str())
            .collect();
        // S8a / I-213：`agent.db` 存在时遗留 `auth.json` 已被完全取代，
        // auth.json 独有条目（deepseek）绝不并入面板列表。
        assert_eq!(ids, vec!["kimi-code", "opencode-go", "zhipu-coding-plan"]);
        assert!(
            response
                .providers
                .iter()
                .all(|provider| !provider.sources.iter().any(|s| s == "auth_json")),
            "auth.json must never be merged when agent.db exists: {response:?}"
        );

        let kimi = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "kimi-code")
            .unwrap();
        assert_eq!(kimi.display_name, "Kimi Code");
        assert_eq!(kimi.auth_type, "oauth");
        assert!(kimi.disabled);
        assert_eq!(kimi.sources, vec!["agent_db"]);
        assert_eq!(kimi.configured_models, vec!["k3.1-pro"]);

        let opencode = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "opencode-go")
            .unwrap();
        assert_eq!(opencode.auth_type, "api_key");
        assert!(!opencode.disabled);
        assert_eq!(opencode.sources, vec!["agent_db"]);
        assert_eq!(opencode.configured_models, vec!["deepseek-v4.1-flash"]);

        let zhipu = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "zhipu-coding-plan")
            .unwrap();
        assert_eq!(zhipu.display_name, "智谱 Coding Plan");
        assert_eq!(zhipu.auth_type, "api_key");
        assert_eq!(zhipu.sources, vec!["agent_db", "models_yml"]);
        assert_eq!(zhipu.base_url.as_deref(), Some("https://api.zhipu.test/v4"));
        assert_eq!(zhipu.api.as_deref(), Some("openai-completions"));
        assert!(zhipu.configured_models.is_empty());

        assert_eq!(response.config_summary.default_model.as_deref(), Some("k3.1-pro"));
        assert_eq!(
            response.config_summary.model_roles.get("default").map(String::as_str),
            Some("kimi-code/k3.1-pro:high")
        );
        assert_eq!(
            response.config_summary.enabled_models,
            vec!["kimi-code/k3.1-pro", "opencode-go/deepseek-v4.1-flash:max"]
        );

        let body = serde_json::to_string(&response).unwrap();
        for secret in [
            concat!("sk-", "omp-secret-leak-test-9999"),
            "sk-yaml-secret-8888",
            "sk-json-secret-7777",
            "salt-omp-secret-leak-test-9999",
            "identity-omp-secret-leak-test-9999",
        ] {
            assert!(!body.contains(secret), "response leaked {secret}: {body}");
        }
        assert!(!body.contains(&tmp.path().display().to_string()));

        let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
        assert_eq!(before, after, "OMP source files must stay byte- and mtime-identical");
    }

    #[test]
    fn omp_providers_falls_back_to_auth_json_when_agent_db_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        std::fs::write(
            omp_dir.join("models.yml"),
            r#"providers:
  deepseek:
    name: DeepSeek Legacy
    baseUrl: "https://api.deepseek.test/v1"
    apiKey: sk-yaml-secret-8888
"#,
        )
        .unwrap();
        std::fs::write(
            omp_dir.join("auth.json"),
            r#"{
  "deepseek": { "type": "api_key", "key": "sk-json-secret-7777" },
  "kimi-coding": { "type": "oauth", "access": "sk-json-secret-7777" }
}"#,
        )
        .unwrap();
        let paths = [
            omp_dir.join("models.yml"),
            omp_dir.join("auth.json"),
        ];
        let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

        let response = collect_omp_providers(&omp_dir);

        assert!(response.warning.is_none(), "{response:?}");
        let ids: Vec<_> = response
            .providers
            .iter()
            .map(|provider| provider.provider_id.as_str())
            .collect();
        assert_eq!(ids, vec!["deepseek", "kimi-coding"]);

        let deepseek = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "deepseek")
            .unwrap();
        assert_eq!(deepseek.display_name, "DeepSeek Legacy");
        assert_eq!(deepseek.auth_type, "api_key");
        assert_eq!(deepseek.sources, vec!["models_yml", "auth_json"]);

        // 无 agent.db 的旧安装：auth.json 独有的 legacy provider 照旧回退可见。
        let kimi = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "kimi-coding")
            .unwrap();
        assert_eq!(kimi.auth_type, "oauth");
        assert_eq!(kimi.sources, vec!["auth_json"]);

        let body = serde_json::to_string(&response).unwrap();
        for secret in ["sk-yaml-secret-8888", "sk-json-secret-7777"] {
            assert!(!body.contains(secret), "response leaked {secret}: {body}");
        }
        assert!(!body.contains(&tmp.path().display().to_string()));

        let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
        assert_eq!(
            before, after,
            "auth.json fallback must stay byte- and mtime-identical"
        );
    }

    #[test]
    fn omp_providers_corrupt_agent_db_degrades_without_creating_files() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        std::fs::write(omp_dir.join("agent.db"), b"definitely not a sqlite database").unwrap();
        let before: Vec<_> = std::fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();

        let response = collect_omp_providers(&omp_dir);

        assert!(response.providers.is_empty());
        let warning = response.warning.expect("corrupt agent.db must surface a warning");
        assert!(!warning.is_empty());
        assert!(!warning.contains(&tmp.path().display().to_string()));
        let after: Vec<_> = std::fs::read_dir(&omp_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(before, after, "read-only read must not create WAL/SHM/journal files");
    }

    #[test]
    fn omp_providers_models_yaml_fallback_skips_secret_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        std::fs::write(
            omp_dir.join("models.yaml"),
            "providers:\n  deepseek:\n    name: DeepSeek Live\n    apiKey: sk-yaml-secret-8888\n",
        )
        .unwrap();

        let response = collect_omp_providers(&omp_dir);
        assert_eq!(response.providers.len(), 1);
        let deepseek = &response.providers[0];
        assert_eq!(deepseek.provider_id, "deepseek");
        assert_eq!(deepseek.display_name, "DeepSeek Live");
        assert_eq!(deepseek.sources, vec!["models_yml"]);
        assert_eq!(deepseek.auth_type, "api_key");
        let body = serde_json::to_string(&response).unwrap();
        assert!(!body.contains("sk-yaml-secret-8888"));
    }

    fn write_omp_wal_test_db(omp_dir: &FsPath) {
        let conn = rusqlite::Connection::open(omp_dir.join("agent.db")).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE auth_credentials (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                credential_type TEXT,
                data TEXT,
                salt TEXT,
                disabled_cause TEXT,
                identity_key TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "kimi-code",
                "oauth",
                concat!("sk-", "omp-wal-snapshot-secret-9999"),
                "salt-omp-wal-snapshot-9999",
                Some("revoked"),
                "identity-omp-wal-snapshot-9999"
            ],
        )
        .unwrap();
        // 关闭前 checkpoint 并清空 WAL：关闭写连接后源目录只剩 agent.db。
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(conn);
    }

    fn omp_dir_file_names(dir: &FsPath) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn omp_snapshot_dirs(snapshot_parent: &FsPath) -> Vec<String> {
        if !snapshot_parent.exists() {
            return Vec::new();
        }
        let mut names: Vec<String> = std::fs::read_dir(snapshot_parent)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("omp-db-snapshot-"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn omp_providers_wal_snapshot_creates_no_companion_files_in_omp_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        let snapshot_parent = tmp.path().join("panel-data").join("tmp");
        write_omp_wal_test_db(&omp_dir);

        // WAL 模式写连接已关闭：源目录必须只剩 agent.db（无 -wal / -shm）。
        let names_before = omp_dir_file_names(&omp_dir);
        assert_eq!(names_before, vec!["agent.db".to_string()]);
        let db_path = omp_dir.join("agent.db");
        let db_before = omp_file_snapshot(&db_path);

        let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

        assert!(
            response.warning.is_none(),
            "unexpected warning: {:?}",
            response.warning
        );
        let ids: Vec<_> = response
            .providers
            .iter()
            .map(|provider| provider.provider_id.as_str())
            .collect();
        assert_eq!(ids, vec!["kimi-code"]);
        let kimi = &response.providers[0];
        assert_eq!(kimi.auth_type, "oauth");
        assert!(kimi.disabled);
        assert_eq!(kimi.sources, vec!["agent_db"]);

        // 快照读不得在 omp_dir 留下任何伴生文件，源 agent.db 字节与 mtime 不变。
        assert_eq!(omp_dir_file_names(&omp_dir), names_before);
        assert_eq!(omp_file_snapshot(&db_path), db_before);
        assert!(
            omp_snapshot_dirs(&snapshot_parent).is_empty(),
            "snapshot temp dir must be removed after reading"
        );
    }

    #[test]
    fn omp_providers_snapshot_includes_uncheckpointed_wal_rows_without_touching_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        let snapshot_parent = tmp.path().join("panel-data").join("tmp");

        let db_path = omp_dir.join("agent.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(
            "CREATE TABLE auth_credentials (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                provider TEXT NOT NULL,
                credential_type TEXT,
                data TEXT,
                salt TEXT,
                disabled_cause TEXT,
                identity_key TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "base-provider",
                "api_key",
                concat!("sk-", "omp-wal-snapshot-secret-9999"),
                "salt-omp-wal-snapshot-9999",
                Option::<String>::None,
                "identity-omp-wal-snapshot-9999"
            ],
        )
        .unwrap();
        // 先把基础行 checkpoint 进主库，再插入仅存在于 WAL 的未 checkpoint 行。
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        conn.execute(
            "INSERT INTO auth_credentials (provider, credential_type, data, salt, disabled_cause, identity_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "wal-uncheckpointed",
                "api_key",
                concat!("sk-", "omp-wal-snapshot-secret-9999"),
                "salt-omp-wal-snapshot-9999",
                Option::<String>::None,
                "identity-omp-wal-snapshot-9999"
            ],
        )
        .unwrap();

        let wal_path = omp_dir.join("agent.db-wal");
        let shm_path = omp_dir.join("agent.db-shm");
        assert!(wal_path.exists(), "uncheckpointed WAL file must exist");
        assert!(std::fs::metadata(&wal_path).unwrap().len() > 0);
        assert!(shm_path.exists(), "live WAL connection must keep -shm");
        let main_bytes = std::fs::read(&db_path).unwrap();
        let needle = b"wal-uncheckpointed";
        assert!(
            !main_bytes.windows(needle.len()).any(|window| window == needle),
            "the new row must live only in -wal, not in the main db file"
        );

        let names_before = omp_dir_file_names(&omp_dir);
        let paths = [db_path.clone(), wal_path.clone(), shm_path.clone()];
        let before: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();

        let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

        assert!(
            response.warning.is_none(),
            "unexpected warning: {:?}",
            response.warning
        );
        let ids: Vec<_> = response
            .providers
            .iter()
            .map(|provider| provider.provider_id.as_str())
            .collect();
        assert_eq!(ids, vec!["base-provider", "wal-uncheckpointed"]);
        let live = response
            .providers
            .iter()
            .find(|provider| provider.provider_id == "wal-uncheckpointed")
            .unwrap();
        assert_eq!(live.sources, vec!["agent_db"]);
        assert!(!live.disabled);

        // 三个源文件字节与 mtime 全程零变化，且零新增伴生文件。
        let after: Vec<_> = paths.iter().map(|path| omp_file_snapshot(path)).collect();
        assert_eq!(
            before, after,
            "WAL snapshot read must not touch omp source files"
        );
        assert_eq!(omp_dir_file_names(&omp_dir), names_before);
        assert!(
            omp_snapshot_dirs(&snapshot_parent).is_empty(),
            "snapshot temp dir must be removed after reading"
        );

        let body = serde_json::to_string(&response).unwrap();
        for secret in [
            concat!("sk-", "omp-wal-snapshot-secret-9999"),
            "salt-omp-wal-snapshot-9999",
            "identity-omp-wal-snapshot-9999",
        ] {
            assert!(!body.contains(secret), "response leaked {secret}: {body}");
        }

        drop(conn);
    }

    #[test]
    fn omp_providers_snapshot_failure_cleans_temporary_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let omp_dir = tmp.path().join(".omp").join("agent");
        std::fs::create_dir_all(&omp_dir).unwrap();
        let snapshot_parent = tmp.path().join("panel-data").join("tmp");
        std::fs::write(omp_dir.join("agent.db"), b"definitely not a sqlite database").unwrap();
        let names_before = omp_dir_file_names(&omp_dir);

        let response = collect_omp_providers_with_snapshot_parent(&omp_dir, &snapshot_parent);

        assert!(response.providers.is_empty());
        let warning = response
            .warning
            .expect("corrupt agent.db must surface a warning");
        assert!(
            warning.contains("agent.db"),
            "warning must name agent.db: {warning}"
        );
        assert_eq!(omp_dir_file_names(&omp_dir), names_before);
        assert!(
            omp_snapshot_dirs(&snapshot_parent).is_empty(),
            "failed snapshot must remove its temp dir"
        );
    }
}
