use super::{ApiError, AppState};
use crate::backup;
use crate::crypto::CryptoService;
use crate::db::{Db, ProfileRow};
use crate::herdr::{env_to_btree, RunTerminalParams};
use crate::models::{
    AgentKind, AgentRuntimeCapabilities, AgyQuotaMonitorSession, AuthKind,
    CreateAntigravityAccountRequest, CreateProfileRequest, FetchModelsResponse, FetchedModelDetail,
    GlobalRuntimeSettingsResponse, ImportLiveRequest, ImportOAuthRequest, ProfileCheckResult,
    ProfileDetail, ProfileRuntimeSettings, ProfileRuntimeSettingsResponse, ProfileSummary,
    QuotaSnapshot, RefreshQuotasRequest, RuntimeModelOption, SecretPayload, TestEndpointRequest,
    TestEndpointResponse, UpdateProfileRequest,
};
use crate::oauth;
use crate::account_dirs::{
    build_account_launch_env, build_account_login_command, load_manifest, resolve_account_dir,
    save_manifest, AccountManifest, HOST_DEFAULT_DIR_SENTINEL, ZERO_COPY_AGENTS,
};
use crate::providers::antigravity::{
    apply_runtime_settings_to_account_home, build_account_env, build_login_command,
    ensure_account_home_skeleton, inspect_account_home, read_runtime_settings_from_account_home,
    resolve_account_home, AGY_ACCOUNT_HOME_ENV, AGY_MIN_AUTO_COMPACT_TOKENS,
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
use std::collections::{BTreeMap, HashMap};
use std::path::Path as FsPath;
use std::str::FromStr;
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
pub struct ListProfilesQuery {
    pub agent: Option<String>,
}

pub async fn list_profiles(
    State(state): State<AppState>,
    Query(query): Query<ListProfilesQuery>,
) -> Result<Json<Vec<ProfileSummary>>, ApiError> {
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
    Ok(Json(profiles))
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
    let runtime_settings_seeded = if auth_kind == AuthKind::ApiKey
        && supports_runtime_settings_agent(req.agent)
    {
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
    let (target_home, is_host_default) =
        resolve_account_home(&payload, &user_home)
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
    labels.insert(
        "agent_panel.profile_id".to_string(),
        row.summary.id.clone(),
    );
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
                task_agent,
                &task_dir,
                &task_home,
                &task_data,
            )?;
            // 可选一次性收编：仅 isolated 副号且显式勾选时导入宿主登录态。
            if import_host {
                crate::account_dirs::import_host_isolated_auth(
                    task_agent,
                    &task_dir,
                    &task_home,
                    &task_data,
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
    };
    state.db.insert_profile(&ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    })?;
    let login_command =
        build_account_login_command(agent, &account_dir, is_host_default, &state.config.data_dir);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "profile": summary,
            "accountDir": account_dir.display().to_string(),
            "accountHome": Value::Null,
            "loginCommand": login_command,
            "isHostDefault": is_host_default,
        })),
    ))
}

/// D-017：按卡片固定目录拉起原版 CLI 交互登录终端（零 token 读写；五平台
/// 统一路由，既有 `/profiles/{id}/antigravity/login-terminal` 100% 保留）。
pub async fn launch_account_login_terminal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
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
                task_agent,
                &task_dir,
                &task_home,
                &task_data,
            )
        })
        .await
        .map_err(|e| ApiError::internal(format!("account skeleton task failed: {e}")))?
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    }
    let login_command =
        build_account_login_command(agent, &target_dir, is_host_default, &state.config.data_dir)
            .unwrap_or_else(|| agent.default_binary().to_string());
    let env = build_account_launch_env(
        agent,
        &target_dir,
        is_host_default,
        &state.config.data_dir,
    );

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
    })))
}

/// D-017：读取五家当前生效的账号目录清单及各自落盘文件路径
/// （落盘 JSON 实时生效，未落盘时回内置默认）。
pub async fn list_account_manifests(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let data_dir = state.config.data_dir.clone();
    let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(AgentKind, AccountManifest, std::path::PathBuf)>> {
        let mut rows = Vec::new();
        for agent in ZERO_COPY_AGENTS {
            let manifest = load_manifest(&data_dir, *agent)?;
            let path = data_dir
                .join("account-manifests")
                .join(format!("{}.json", agent.as_str()));
            rows.push((*agent, manifest, path));
        }
        Ok(rows)
    })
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
        manifests.push(serde_json::to_value(&manifest).map_err(|e| {
            ApiError::internal(format!("manifest serialize failed: {e}"))
        })?);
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

pub async fn update_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProfileRequest>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let mut row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // Y4: agent 切换锁提前到临界区入口，覆盖「再读行 → 合并 → 写库 → 活跃卡
    // 落盘」全程；下方活跃卡同步复用此锁，绝不在持锁期间重复获取同一把锁。
    let agent = row.summary.agent;
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    let mut payload = decrypt_row_payload(&state, &row)?;
    let old_api_key = payload.api_key.clone();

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

    if let Some(extra_env) = req.extra_env {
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
    let merged_runtime = if row.summary.auth_kind == AuthKind::ApiKey
        && supports_runtime_settings_agent(agent)
    {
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
        state
            .db
            .update_runtime_settings(&row.summary.id, Some(settings), &row.summary.updated_at)?;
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
    let key_changed = payload.api_key != old_api_key;
    if was_live
        && matches!(agent, AgentKind::Pi | AgentKind::Omp)
        && row.summary.auth_kind == AuthKind::ApiKey
        && key_changed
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
                // D-018 删卡四步序 ①：先从热更新名单摘除该账号并登记内存守卫
                //（防巡检竞态误拉；守卫 RAII，随删卡分支结束自动释放）。
                let _del_guard =
                    crate::agy_quota_daemon::begin_profile_deletion(&state.config.data_dir, &id)
                        .await;
                // ② 精准关闭该卡绑定的隐藏额度监控 pane（@codinghub_account
                // 标签匹配，绝不对主 codinghub socket kill-server）——否则监控
                // 进程仍占住账号目录，下方 in-use 守卫会误报冲突；停止失败不
                // 阻塞删除（tmux 缺失时自然 Ok；真卡死由 in-use 守卫兑底拒绝）。
                let _ = crate::agy_quota_daemon::stop_monitor_session(&id).await;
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

    // I-081: Pi/OMP API Key 卡删除级联 —— 判定与 `annotate_pi_live_status_with`
    // 同源（is_live == true 才动磁盘）；必须在删除行之前判（annotate 需读该卡
    // 行解密比对磁盘密钥）。
    let mut pi_family_cleanup: Option<(AgentKind, String)> = None;
    if matches!(row.summary.agent, AgentKind::Pi | AgentKind::Omp)
        && row.summary.auth_kind == AuthKind::ApiKey
    {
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

    // D-015 方案 A1：Antigravity 无拷贝分支 —— 零备份、零写宿主 .gemini /
    // Keyring，仅确保副号账号目录骨架并原子写 <data_dir>/antigravity-default-home
    // 指针。必须先于 `agent_switch_lock`（TokioMutex 不可重入）完成并提前 return。
    if agent == AgentKind::Antigravity {
        let payload = decrypt_row_payload(&state, &initial_row)?;
        let user_home = state.config.user_home.clone();
        let (target_home, is_host_default) =
            resolve_account_home(&payload, &user_home)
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
        let updated = state
            .db
            .get_profile(&id)?
            .map(|r| r.summary)
            .unwrap_or(initial_row.summary);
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
    if matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
    ) {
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
                            task_agent,
                            &task_dir,
                            &task_home,
                            &task_data,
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
                let updated = state
                    .db
                    .get_profile(&id)?
                    .map(|r| r.summary)
                    .unwrap_or(initial_row.summary);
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
        let check = check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);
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
                let ctx = runtime_apply_context(agent, &payload);
                provider.apply_runtime_settings_only(&user_home, &settings, &ctx)?;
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
    if !matches!(agent, AgentKind::Pi | AgentKind::Omp) || row.summary.auth_kind != AuthKind::ApiKey
    {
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
    if !matches!(agent, AgentKind::Pi | AgentKind::Omp) || row.summary.auth_kind != AuthKind::ApiKey
    {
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

pub async fn check_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileCheckResult>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D-015：Antigravity 零 token 入库，本地只读检查的是账号目录而非密文。
    if row.summary.agent == AgentKind::Antigravity {
        let payload = decrypt_row_payload(&state, &row)?;
        let user_home = state.config.user_home.clone();
        let (target_home, is_host_default) =
            resolve_account_home(&payload, &user_home)
                .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let (result, fresh_hint) = tokio::task::spawn_blocking(move || {
            inspect_account_home(&target_home, is_host_default)
        })
        .await
        .map_err(|e| ApiError::internal(format!("check task failed: {e}")))?;

        state.db.update_check_result(
            &id,
            &result.checked_at,
            &result.status,
            &result.message,
        )?;
        // 邮箱新识别出时回填 credential_hint（不改密文 payload）。
        if let Some(hint) = fresh_hint {
            if row.summary.credential_hint.as_deref() != Some(hint.as_str()) {
                if let Some(mut fresh) = state.db.get_profile(&id)? {
                    fresh.summary.credential_hint = Some(hint);
                    fresh.summary.updated_at = Utc::now().to_rfc3339();
                    state.db.update_profile(&fresh)?;
                }
            }
        }
        // 035 S2：检查通过后自动拉起隐藏额度监控（仅非测试构建；后台
        // tokio::spawn，不阻塞检查响应；纯本地判活/拉起，零网络）。
        if result.ok {
            #[cfg(not(test))]
            {
                let spawn_state = state.clone();
                let spawn_id = id.clone();
                tokio::spawn(async move {
                    spawn_agy_quota_monitor_if_needed(&spawn_state, &spawn_id).await;
                });
            }
        }
        return Ok(Json(result));
    }

    let payload = decrypt_row_payload(&state, &row)?;
    let result = check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);

    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    Ok(Json(result))
}

/// 035 S2：Antigravity 卡检查成功后的隐藏 tmux 额度监控拉起链（仅非测试
/// 构建）。组合复用 064 S1 pane 级公开接口（`is_tmux_installed` /
/// `inspect_monitor_pane` / `spawn_monitor_pane`），与
/// `agy_quota_daemon::reconcile_all_monitors` 同一套约束：已登录且未存活才
/// 拉起；无 tmux / 未登录 / 旧版卡一律跳过；任何失败只记日志，绝不影响检查
/// 结果。
#[cfg(not(test))]
async fn spawn_agy_quota_monitor_if_needed(state: &AppState, id: &str) {
    use crate::agy_quota_daemon::{inspect_monitor_pane, is_tmux_installed, spawn_monitor_pane};
    let Ok(Some(row)) = state.db.get_profile(id) else {
        return;
    };
    let Ok(payload) = decrypt_row_payload(state, &row) else {
        return;
    };
    let Ok((target_home, is_host_default)) =
        resolve_account_home(&payload, &state.config.user_home)
    else {
        return;
    };
    let (check, _) = inspect_account_home(&target_home, is_host_default);
    if !check.ok || !is_tmux_installed() {
        return;
    }
    if inspect_monitor_pane(id).await.is_some() {
        return; // 已存活：不重复拉起。
    }
    match spawn_monitor_pane(&target_home, is_host_default, &state.config.user_home, id).await {
        Ok(pane_id) => tracing::info!("agy quota monitor: check 已拉起监控 pane {pane_id}"),
        Err(e) => tracing::warn!("agy quota monitor: check 拉起 {} pane 失败: {e}", id),
    }
}

// ============ 035 S2：Antigravity 隐藏额度监控管理面（路由接线） ============

/// `GET /api/v1/instances/agy-quota-monitors` — 列出每张 Antigravity 账号卡
/// 隐藏 tmux 额度监控会话的运行状态。响应体 camelCase，字段与
/// `models.rs::AgyQuotaMonitorSession` 1:1（前端 types/api.ts 已对齐，勿增减）。
pub async fn list_agy_quota_monitors(
    State(state): State<AppState>,
) -> Result<Json<Vec<AgyQuotaMonitorSession>>, ApiError> {
    let sessions = crate::agy_quota_daemon::list_monitor_sessions(&state).await?;
    Ok(Json(sessions))
}

/// `POST /api/v1/instances/agy-quota-monitors/{id}/restart` — 强制重启指定卡
/// 的隐藏监控会话（kill + 重拉），返回最新状态条目。
pub async fn restart_agy_quota_monitor(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<AgyQuotaMonitorSession>, ApiError> {
    // 先做存在性预检（404 语义），再交由 daemon 持锁强制重启。
    if state.db.get_profile(&id)?.is_none() {
        return Err(ApiError::not_found(format!("账号卡 {id} 不存在")));
    }
    let session = crate::agy_quota_daemon::restart_monitor_session(&state, &id).await?;
    Ok(Json(session))
}

pub async fn refresh_profile_quota(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    let snap = crate::quota::fetch_profile_quota(&state, &row).await?;
    state.db.update_quota(&id, &snap)?;

    let updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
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

    let mut payload = decrypt_row_payload(&state, &row)?;
    crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let result = check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);
    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    let updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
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
        // 035 C014 补轮（撤销 027 S2 的「未点名跳过 Antigravity」）：S1 起
        // `fetch_profile_quota` 在入口把 Antigravity 短路到隐藏 tmux 监控会话
        // 的 `/usage` 抓屏；确定性前置检查（legacy 卡 / 未登录 / 缺 tmux/agy）
        // 全离线返回 `supported=false` 安全形态，依然零 Google 内部接口、
        // 零 OAuth 刷新。
        let Some(row) = state.db.get_profile(&summary.id)? else {
            continue;
        };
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

fn pi_style_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_global_thinking: true,
        supports_per_model_thinking: true,
        thinking_levels: ["off", "low", "medium", "high", "max"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        per_model_thinking_levels: ["off", "low", "medium", "high", "max"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        supports_subagent_model: true,
        supports_subagent_thinking: true,
        subagent_thinking_levels: ["low", "medium", "high", "max"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        supports_auto_compact_toggle: true,
        supports_auto_compact_trigger: true,
        supports_per_model_compact: true,
        supports_keep_recent_tokens: true,
        ..Default::default()
    }
}

fn claude_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_global_thinking: true,
        supports_per_model_thinking: true,
        thinking_levels: crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        per_model_thinking_levels: crate::providers::claude::CLAUDE_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        supports_subagent_model: true,
        supports_subagent_thinking: true,
        subagent_thinking_levels: crate::providers::claude::CLAUDE_SUBAGENT_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        supports_auto_compact_toggle: false,
        supports_auto_compact_trigger: true,
        supports_per_model_compact: true,
        min_compact_tokens: Some(crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW),
        note: Some("effortLevel 写入顶层与 env.CLAUDE_CODE_EFFORT_LEVEL；autoCompactWindow 最低 100000".to_string()),
        ..Default::default()
    }
}

fn codex_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_global_thinking: true,
        supports_per_model_thinking: true,
        thinking_levels: CODEX_RUNTIME_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        per_model_thinking_levels: CODEX_RUNTIME_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        supports_subagent_model: true,
        supports_subagent_thinking: true,
        subagent_thinking_levels: CODEX_RUNTIME_EFFORT_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        supports_auto_compact_trigger: true,
        supports_per_model_compact: true,
        note: Some("per-model 调优仅在已存在 agent-panel-model-catalog.json 时生效".to_string()),
        ..Default::default()
    }
}

fn opencode_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_subagent_model: true,
        supports_subagent_thinking: true,
        subagent_thinking_levels: ["low", "medium", "high", "xhigh"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        supports_auto_compact_toggle: true,
        supports_auto_compact_trigger: true,
        note: Some("OpenCode 无全局思考档位；thinking 走 agent.{explore,general}.reasoningEffort".to_string()),
        ..Default::default()
    }
}

fn grok_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_subagent_model: true,
        note: Some("Grok 当前仅支持 [subagents.models] explore 槽位".to_string()),
        ..Default::default()
    }
}

/// 035 S2：Antigravity 纯本地运行配置能力矩阵 —— 五档思考档位、无子代理槽位、
/// 无 autoCompact 开关（仅触发阈值）。实际写入走每账号独立的 settings.json 与
/// .codinghub-env，各账号物理隔离互不串扰。
fn antigravity_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_global_thinking: true,
        supports_per_model_thinking: true,
        thinking_levels: AGY_RUNTIME_THINKING_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        per_model_thinking_levels: AGY_RUNTIME_THINKING_LEVELS
            .iter()
            .map(|s| s.to_string())
            .collect(),
        supports_subagent_model: false,
        supports_subagent_thinking: false,
        subagent_thinking_levels: Vec::new(),
        supports_auto_compact_toggle: false,
        supports_auto_compact_trigger: true,
        supports_per_model_compact: false,
        supports_keep_recent_tokens: false,
        note: Some(
            "纯本地写入该账号独立的 settings.json（model / effort / effortByBase）与 .codinghub-env（AGY_CLI_AUTO_COMPACT_OVERRIDE，支持 token 数，启动 agy 时自动生效），各账号物理隔离互不串扰"
                .to_string(),
        ),
        ..Default::default()
    }
}

fn kimi_runtime_capabilities() -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: true,
        supports_default_model: true,
        supports_global_thinking: true,
        // I-099（062）：对齐本机 kimi-code v2.8.1 真实 config.toml 语义 ——
        // Kimi 真正读取的全局思考配置是顶层 `[thinking] enabled/effort`，
        // 误导性的「逐模型 thinking」UI 关闭（`[models."<alias>"].default_effort`
        // 仅作旧档位回显兼容，不再作为主编辑面）。
        supports_per_model_thinking: false,
        thinking_levels: KIMI_RUNTIME_THINKING_LEVELS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        // 保留给前端默认模型档位过滤兼容（035 语义不变）。
        per_model_thinking_levels: KIMI_RUNTIME_THINKING_LEVELS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        // I-099（062）：开放 Subagent 副模型与思考等级读写
        // `[secondary_model] default_model + default_effort`，解决用户无法
        // 钉死 Subagent 模型而误烧 K3 的痛点。
        supports_subagent_model: true,
        supports_subagent_thinking: true,
        subagent_thinking_levels: KIMI_RUNTIME_THINKING_LEVELS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        note: Some(
            "纯本地写入该账号绑定目录 config.toml 的顶层 [thinking] enabled/effort 与 [secondary_model] default_model/default_effort（Kimi Code CLI v2 真实读取语义；写入时自动清掉 [secondary_model] 内冲突的 models/model/force，清空时整表移除；凭据文件零触碰；零拷贝副号直写自身目录，不依赖激活默认）"
                .to_string(),
        ),
        ..Default::default()
    }
}

/// I-049：Kimi 思考档位白名单（capabilities 与 validate_runtime_settings
/// 同源）。Kimi CLI 无 `--effort` 旗标，运行配置通道通过纯本地写账号
/// config.toml 的顶层 `[thinking].effort`（062：全局主模型与 Subagent 副
/// 模型共用同一档位白名单）弥补。
const KIMI_RUNTIME_THINKING_LEVELS: &[&str] = &["low", "high", "max"];

pub(crate) fn runtime_capabilities(agent: AgentKind) -> AgentRuntimeCapabilities {
    match agent {
        AgentKind::Pi | AgentKind::Omp => pi_style_runtime_capabilities(),
        AgentKind::Claude => claude_runtime_capabilities(),
        AgentKind::Codex => codex_runtime_capabilities(),
        AgentKind::Opencode => opencode_runtime_capabilities(),
        AgentKind::Grok => grok_runtime_capabilities(),
        AgentKind::Antigravity => antigravity_runtime_capabilities(),
        AgentKind::Kimi => kimi_runtime_capabilities(),
        _ => unsupported_runtime_capabilities(agent),
    }
}

/// Curated official model lists for supported agents (no secrets involved).
pub(crate) fn official_runtime_model_options(agent: AgentKind) -> Vec<RuntimeModelOption> {
    // 039 S1：Antigravity 精选基座兑底（`agy models` 失败或缓存未命中时回落）。
    // 干净基座 id + 准确展示名 + 思考档位阶梯：无 `-high` 尾缀、无
    // `reasoning_levels: None`（`None` 会让前端回落平台全集档位）。
    if agent == AgentKind::Antigravity {
        let curated: &[(&str, &str, &[&str])] = &[
            (
                "gemini-4-neon",
                "Gemini 4 Neon",
                &["low", "medium", "high", "xhigh"],
            ),
            (
                "gemini-4-carbon",
                "Gemini 4 Carbon",
                &["low", "medium", "high"],
            ),
            ("gemini-4-argon", "Gemini 4 Argon", &["low", "medium", "high"]),
            (
                "gemini-4-hydrogen",
                "Gemini 4 Hydrogen",
                &["low", "medium", "high", "xhigh"],
            ),
            (
                "gemini-3.8-flash",
                "Gemini 3.8 Flash",
                &["low", "medium", "high"],
            ),
            ("claude-opus-5-5", "Claude Opus 5.5", &["low", "medium", "high"]),
            (
                "claude-sonnet-5-5",
                "Claude Sonnet 5.5",
                &["low", "medium", "high"],
            ),
            ("gpt-oss-120b", "GPT-OSS 120B", &["medium"]),
        ];
        return curated
            .iter()
            .map(|(id, name, levels)| RuntimeModelOption {
                id: (*id).to_string(),
                name: Some((*name).to_string()),
                context_window: None,
                reasoning_levels: Some(levels.iter().map(|l| (*l).to_string()).collect()),
            })
            .collect();
    }
    let ids: &[&str] = match agent {
        AgentKind::Claude => &["claude-opus-4-5", "claude-sonnet-4-5", "claude-haiku-4-5"],
        AgentKind::Codex => &[
            "gpt-5.1-codex-max",
            "gpt-5.1-codex",
            "gpt-5-codex",
            "gpt-5.1",
        ],
        AgentKind::Opencode => &["grok-code", "qwen3-coder"],
        AgentKind::Grok => &["grok-4.7", "grok-4"],
        // Pi/OMP snapshots carry their own models.json catalog, which is not
        // enumerated here; the editor accepts free-form ids.
        _ => &[],
    };
    ids.iter()
        .map(|id| RuntimeModelOption {
            id: (*id).to_string(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        })
        .collect()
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
/// back-fill of old API-key cards.
pub(crate) fn supports_runtime_settings_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Pi
            | AgentKind::Omp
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
            if payload.provider_options.contains_key("claudeAutoCompactWindow") {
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
    // Authoritative main-model sync: the runtime config is the single source,
    // so both Some and None project onto the view (`None` clears the form's
    // main-model slot for cards that persisted an empty default_model).
    *model = rt.default_model.clone();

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
        match rt.subagent_model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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
                provider_options
                    .insert("codexSubagentReasoningEffort".to_string(), level.to_string());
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
                provider_options
                    .insert("claudeAutoCompactWindow".to_string(), n.to_string());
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
                push_option(
                    &mut options,
                    &cfg.id,
                    cfg.name,
                    cfg.context_window,
                    None,
                );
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
                let window = obj.get("contextWindow").and_then(Value::as_u64);
                push_option(&mut options, id, name, window, None);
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
                    .unwrap_or("")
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
    if let Some(model) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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
                if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(raw) {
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
    }
}

/// Secret-free apply context for the pure-config update path: built only from
/// the non-secret `ProfileSummary` (auth kind / base url / model). The PUT
/// handler never decrypts `encrypted_payload` (AT2 red line).
pub fn runtime_context_from_summary(agent: AgentKind, summary: &ProfileSummary) -> RuntimeApplyContext {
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
    }
}

fn validate_runtime_settings(
    agent: AgentKind,
    settings: &ProfileRuntimeSettings,
) -> Result<(), ApiError> {
    let invalid_level = |field: &str, level: &str, allowed: &[&str]| {
        ApiError::bad_request(format!(
            "{field} 取值 \"{level}\" 不受支持，允许: {}",
            allowed.join("/")
        ))
    };
    match agent {
        AgentKind::Claude => {
            if let Some(level) = settings
                .default_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        "defaultThinkingLevel",
                        level,
                        crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS,
                    ));
                }
            }
            for (model, level) in &settings.model_thinking_levels {
                let level = level.trim();
                if !crate::providers::claude::CLAUDE_EFFORT_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        &format!("modelThinkingLevels[{model}]"),
                        level,
                        crate::providers::claude::CLAUDE_EFFORT_LEVELS,
                    ));
                }
            }
            if let Some(level) = settings
                .subagent_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !crate::providers::claude::CLAUDE_SUBAGENT_EFFORT_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        "subagentThinkingLevel",
                        level,
                        crate::providers::claude::CLAUDE_SUBAGENT_EFFORT_LEVELS,
                    ));
                }
            }
            if let Some(tokens) = settings.auto_compact_trigger_tokens {
                if tokens < crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW {
                    return Err(ApiError::bad_request(format!(
                        "Claude autoCompactWindow 不得低于 {}（当前 {tokens}）",
                        crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW
                    )));
                }
            }
            for (model, tokens) in &settings.model_compact_overrides {
                if *tokens < crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW {
                    return Err(ApiError::bad_request(format!(
                        "Claude modelCompactOverrides[{model}] 不得低于 {}（当前 {tokens}）",
                        crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW
                    )));
                }
            }
            Ok(())
        }
        AgentKind::Codex => {
            for (field, level) in [
                ("defaultThinkingLevel", settings.default_thinking_level.as_deref()),
                ("subagentThinkingLevel", settings.subagent_thinking_level.as_deref()),
            ] {
                if let Some(level) = level.map(str::trim).filter(|s| !s.is_empty()) {
                    if !CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.to_ascii_lowercase().as_str()) {
                        return Err(invalid_level(field, level, CODEX_RUNTIME_EFFORT_LEVELS));
                    }
                }
            }
            Ok(())
        }
        AgentKind::Pi | AgentKind::Omp | AgentKind::Opencode | AgentKind::Grok => Ok(()),
        AgentKind::Antigravity => {
            // 035 S2：五档思考档位白名单 + auto compact 触发阈值下限
            // （与 antigravity_runtime_capabilities 同源，参见
            // `AGY_RUNTIME_THINKING_LEVELS` / `AGY_MIN_AUTO_COMPACT_TOKENS`）。
            if let Some(level) = settings
                .default_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        "defaultThinkingLevel",
                        level,
                        AGY_RUNTIME_THINKING_LEVELS,
                    ));
                }
            }
            for (model, level) in &settings.model_thinking_levels {
                let level = level.trim();
                if !AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        &format!("modelThinkingLevels[{model}]"),
                        level,
                        AGY_RUNTIME_THINKING_LEVELS,
                    ));
                }
            }
            if let Some(tokens) = settings.auto_compact_trigger_tokens {
                if tokens < AGY_MIN_AUTO_COMPACT_TOKENS {
                    return Err(ApiError::bad_request(format!(
                        "Antigravity autoCompactTriggerTokens 不得低于 {}（当前 {tokens}）",
                        AGY_MIN_AUTO_COMPACT_TOKENS
                    )));
                }
            }
            Ok(())
        }
        AgentKind::Kimi => {
            // I-049：default_thinking_level 与 model_thinking_levels 均须属于
            // KIMI_RUNTIME_THINKING_LEVELS（config.toml default_effort 白名单）。
            // 062 S4：Subagent 副模型思考等级（[secondary_model].default_effort）
            // 与全局档位共用同一白名单。
            if let Some(level) = settings
                .default_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !KIMI_RUNTIME_THINKING_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        "defaultThinkingLevel",
                        level,
                        KIMI_RUNTIME_THINKING_LEVELS,
                    ));
                }
            }
            for (model, level) in &settings.model_thinking_levels {
                let level = level.trim();
                if !KIMI_RUNTIME_THINKING_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        &format!("modelThinkingLevels[{model}]"),
                        level,
                        KIMI_RUNTIME_THINKING_LEVELS,
                    ));
                }
            }
            if let Some(level) = settings
                .subagent_thinking_level
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !KIMI_RUNTIME_THINKING_LEVELS
                    .iter()
                    .any(|l| l.eq_ignore_ascii_case(level))
                {
                    return Err(invalid_level(
                        "subagentThinkingLevel",
                        level,
                        KIMI_RUNTIME_THINKING_LEVELS,
                    ));
                }
            }
            Ok(())
        }
        _ => Err(ApiError::bad_request(format!(
            "{} 暂不支持运行配置调优",
            agent
        ))),
    }
}

pub async fn get_profile_runtime_settings(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileRuntimeSettingsResponse>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 老卡惰性回填（ApiKey 卡一次性解密提取落盘；官方卡原样返回现有值）。
    let mut summary = row.summary.clone();
    summary.runtime_settings = ensure_api_runtime_settings_seeded(&state, &row)?;
    let agent = summary.agent;
    let capabilities = runtime_capabilities(agent);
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
            current_settings = crate::providers::kimi::read_runtime_settings_from_kimi_dir(
                &crate::providers::kimi::KimiProvider::resolve_live_dir(&state.config.user_home),
            );
        }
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
    }))
}

/// 035 S2：Antigravity 只读回显辅助（`get_profile_runtime_settings` 专用）。
/// 任何失败（旧版卡缺 AGY_ACCOUNT_HOME / 目录缺失）都回落 `None`，绝不报错。
fn read_only_agy_runtime_echo(state: &AppState, row: &ProfileRow) -> Option<ProfileRuntimeSettings> {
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
    resolve_profile_available_models_with(&state.db, &state.crypto, &state.config.user_home, row)
}

/// I-051 核心纯函数（无需完整 `AppState`，供 rotate-capabilities 快照与
/// 单测直接调用）。模型来源优先级：
/// - `ApiKey` 卡（硬红线：绝不跌落 `official_runtime_model_options`）：
///   `enabled_models`(非空) → `cached_models_json`(非空) → 解密 payload 提取
///   → 仍空且 `summary.model` 非空则构造单元素兑底；
/// - Kimi（官方/快照卡）：宿主 `config.toml` → `cached_models_json` →
///   解密快照 `files["config.toml"]`；
/// - Codex：`codex_models_from_cache` → `cached_models_json` → 官方精选；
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
        // Codex 官方鉴权卡：优先读宿主机 models_cache.json 的真实模型列表。
        let cached = codex_models_from_cache(user_home);
        if !cached.is_empty() {
            return Ok(cached);
        }
        return Ok(persisted.unwrap_or_else(|| official_runtime_model_options(agent)));
    }
    if agent == AgentKind::Antigravity {
        // 039 S1 / I-029：Antigravity 官方鉴权卡优先读最近一次 `agy models`
        // 进程内缓存（零网络、0ms）；未命中回落 `cached_models_json` 持久化
        // 缓存（跨重启保留）；再未命中才回落内置精选基座列表。
        let cached = agy_models_cache_read(&summary.id);
        if !cached.is_empty() {
            return Ok(cached);
        }
        return Ok(persisted.unwrap_or_else(|| official_runtime_model_options(agent)));
    }
    Ok(persisted.unwrap_or_else(|| official_runtime_model_options(agent)))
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
    let toml_str = std::fs::read_to_string(dir.join(crate::providers::kimi::CONFIG_FILE_KEY)).ok()?;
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
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let output = std::process::Command::new(binary)
            .arg("--list-models")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output();
        let _ = tx.send(output);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Ok(output)) = rx.try_recv() {
            return parse_pi_cli_model_rows(&String::from_utf8_lossy(&output.stdout));
        }
        if Instant::now() >= deadline {
            return Vec::new();
        }
        std::thread::sleep(Duration::from_millis(50));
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
    validate_runtime_settings(agent, &settings)?;

    // Pure-config write: only `runtime_settings_json` (+ `updated_at`) changes;
    // `encrypted_payload` is never read, decrypted, or rewritten here (AT2).
    // ApiKey 卡同时同步普通列 `profiles.model`（单源双向同步）；官方鉴权卡不动 model 列。
    // R1: 支持 ApiKey 卡永远 `Some`——空配置也落 `{}` 而非 NULL，惰性回填门
    // （`runtime_settings.is_none()`）自然短路，清空不再被旧 payload 复活；
    // 官方鉴权卡保持旧语义（非空才落盘）。
    let stored = if row.summary.auth_kind == AuthKind::ApiKey
        && supports_runtime_settings_agent(agent)
    {
        Some(settings.clone())
    } else {
        (!settings.is_empty()).then_some(settings.clone())
    };
    let updated_at = Utc::now().to_rfc3339();
    let sync_model = (row.summary.auth_kind == AuthKind::ApiKey)
        .then_some(settings.default_model.as_deref());
    let updated = state
        .db
        .update_runtime_settings_and_model(&id, stored.as_ref(), sync_model, &updated_at)?;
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
        tokio::task::spawn_blocking(move || {
            apply_runtime_settings_to_account_home(&target_home, &apply_settings)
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
    } else if row.summary.is_active_default {
        let ctx = runtime_context_from_summary(agent, &row.summary);
        let user_home = state.config.user_home.clone();
        let apply_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            provider_for(agent).apply_runtime_settings_only(&user_home, &apply_settings, &ctx)
        })
        .await
        .map_err(|e| ApiError::internal(format!("apply runtime settings task failed: {e}")))??;
    }

    let refreshed = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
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
}

/// Dedupe-merge upstream model options into the card-configured ones
/// (card metadata wins; only new ids are appended; never returns secrets).
fn merge_runtime_model_options(options: &mut Vec<RuntimeModelOption>, upstream: Vec<RuntimeModelOption>) {
    for option in upstream {
        if options.iter().any(|existing| existing.id.eq_ignore_ascii_case(&option.id)) {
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
    let path = user_home.join(".codex").join("models_cache.json");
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
        if options.iter().any(|existing| existing.id.eq_ignore_ascii_case(&id)) {
            continue;
        }
        let name = obj.get("display_name").and_then(Value::as_str).and_then(trimmed);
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
            if options.iter().any(|existing| existing.id.eq_ignore_ascii_case(&id)) {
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

/// Best-effort `<binary> --list-models` probe with a hard 5s timeout.
/// Returns provider-tagged rows (6-column tables carry the provider in the
/// first column; legacy tables report `None`).
async fn pi_cli_list_models(agent: AgentKind) -> anyhow::Result<Vec<PiCliModelRow>> {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(agent.default_binary())
            .arg("--list-models")
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("超时（5s）"))?
    .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    Ok(parse_pi_cli_model_rows(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Host-config model ids for Claude / OpenCode / Grok (merge candidates on
/// top of the official builtin list; ids only, no secrets):
/// Claude `~/.claude/settings.json` (`model` + `modelSettings` keys),
/// OpenCode `~/.config/opencode/opencode.json` (`model` + `provider.*.models`),
/// Grok `~/.grok/config.toml` (`model` + `subagents.models.explore`).
fn host_config_models(user_home: &FsPath, agent: AgentKind) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let push_id = |options: &mut Vec<RuntimeModelOption>, raw: &str| {
        let Some(id) = trimmed(raw) else {
            return;
        };
        if options.iter().any(|existing| existing.id.eq_ignore_ascii_case(&id)) {
            return;
        }
        options.push(RuntimeModelOption {
            id,
            name: None,
            context_window: None,
            reasoning_levels: None,
        });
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
            let dir = user_home.join(".config").join("opencode");
            for file in ["opencode.json", "opencode.jsonc"] {
                let Ok(bytes) = std::fs::read(dir.join(file)) else {
                    continue;
                };
                let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                if let Some(model) = val.get("model").and_then(Value::as_str) {
                    // `model` is provider-qualified ("zhipu/glm-5"); the bare
                    // id is the selectable option.
                    let bare = model.rsplit_once('/').map(|(_, name)| name).unwrap_or(model);
                    push_id(&mut options, bare);
                }
                let providers = val.get("provider").and_then(Value::as_object);
                for provider in providers.into_iter().flat_map(|p| p.values()) {
                    let models = provider.get("models").and_then(Value::as_object);
                    for key in models.into_iter().flatten().map(|m| m.0) {
                        push_id(&mut options, key);
                    }
                }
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

/// 039 S1：Antigravity 基座模型进程内缓存（`profile_id` → 最近一次
/// `agy models` 非空聚合列表）。`refresh_profile_runtime_models` 在
/// `agy_cli_models` 返回非空列表时写入；`get_profile_runtime_settings` 对
/// Antigravity 官方卡优先零网络直读，未命中回落 `official_runtime_model_options`。
static AGY_MODELS_CACHE: OnceLock<RwLock<HashMap<String, Vec<RuntimeModelOption>>>> =
    OnceLock::new();

fn agy_models_cache() -> &'static RwLock<HashMap<String, Vec<RuntimeModelOption>>> {
    AGY_MODELS_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 写入该卡最近一次非空 `agy models` 聚合结果（锁中毒静默跳过，不影响主流程）。
fn agy_models_cache_write(profile_id: &str, models: &[RuntimeModelOption]) {
    if let Ok(mut cache) = agy_models_cache().write() {
        cache.insert(profile_id.to_string(), models.to_vec());
    }
}

/// 零网络读取该卡缓存；未命中（或锁中毒）返回空 Vec，由调用方回落兑底列表。
fn agy_models_cache_read(profile_id: &str) -> Vec<RuntimeModelOption> {
    agy_models_cache()
        .read()
        .ok()
        .and_then(|cache| cache.get(profile_id).cloned())
        .unwrap_or_default()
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
    bases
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

/// 在该账号隔离 env 下执行原版 `agy models`（零 `-p`、10s 硬超时、argv 逐项
/// 直传绝不经 `sh -c` 拼接）。二进制缺失 / 非零退出 / 超时 → Err。
async fn agy_cli_models(
    target_home: &FsPath,
    is_host_default: bool,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let mut command = tokio::process::Command::new(
        std::env::var(AGY_MODELS_BIN_ENV)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "agy".to_string()),
    );
    command.arg("models");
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
        if crate::providers::pi::prune_pi_provider_from_runtime_settings(&mut global, provider_id)
        {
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
/// routes — strictly `pi` / `omp`; every other agent (known or unknown) is a
/// 400.
fn global_runtime_settings_agent(raw: &str) -> Result<AgentKind, ApiError> {
    let parsed = AgentKind::from_str(raw).map_err(|_| {
        ApiError::bad_request(format!("未知 agent '{raw}'：全局运行配置仅支持 pi / omp"))
    })?;
    if !matches!(parsed, AgentKind::Pi | AgentKind::Omp) {
        return Err(ApiError::bad_request(format!(
            "{parsed} 不支持全局运行配置：仅 pi / omp（Pi 家族共享引擎）"
        )));
    }
    Ok(parsed)
}

/// Stage-049: provider ids currently live in the agent dir's `auth.json`
/// (entries whose key shape yields a comparable plaintext key — the same
/// `Some(key)` criterion as the live-status mutex judgment), sorted for
/// deterministic responses.
fn pi_family_active_providers(user_home: &FsPath, agent: AgentKind) -> Vec<String> {
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let mut providers: Vec<String> = crate::providers::pi::read_pi_auth_provider_keys_in(&dir)
        .into_iter()
        .filter(|(_, key)| key.is_some())
        .map(|(pid, _)| pid)
        .collect();
    providers.sort();
    providers
}

/// Stage-049: merged candidate catalog for the Pi-family global editor —
/// `models-store.json` + host `models.json` + the engine builtin catalog,
/// strictly filtered to `active_providers` and every id qualified
/// `<provider_id>/<model_id>` (zero un-active vendor models, zero bare ids).
/// The GET path never probes the CLI (fast read path); refresh-models layers
/// provider-tagged CLI rows on top separately.
fn pi_family_active_provider_models(
    user_home: &FsPath,
    agent: AgentKind,
    active_providers: &[String],
) -> Vec<RuntimeModelOption> {
    if active_providers.is_empty() {
        return Vec::new();
    }
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let store_rows = pi_models_store_rows_in(&dir);
    let host_rows = pi_host_models_rows_in(&dir);
    let mut out: Vec<RuntimeModelOption> = Vec::new();
    for pid in active_providers {
        for (row_pid, option) in store_rows.iter().chain(host_rows.iter()) {
            if row_pid != pid {
                continue;
            }
            let mut qualified = option.clone();
            if !qualified.id.contains('/') {
                qualified.id = format!("{pid}/{}", qualified.id);
            }
            if out
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&qualified.id))
            {
                continue;
            }
            out.push(qualified);
        }
        for mut option in pi_builtin_catalog_models(user_home, Some(pid)) {
            if !option.id.contains('/') {
                option.id = format!("{pid}/{}", option.id);
            }
            if out
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            out.push(option);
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
    let available_models = pi_family_active_provider_models(&user_home, agent, &active_providers);
    GlobalRuntimeSettingsResponse {
        runtime_settings,
        available_models,
        capabilities: runtime_capabilities(agent),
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
    let active_providers = pi_family_active_providers(&state.config.user_home, agent);
    let mut model_windows: HashMap<String, u64> = HashMap::new();
    let candidates =
        pi_family_active_provider_models(&state.config.user_home, agent, &active_providers);
    for option in candidates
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
async fn pi_family_cli_rows_for_refresh(agent: AgentKind) -> (Vec<PiCliModelRow>, Option<String>) {
    if cfg!(test) {
        return (Vec::new(), None);
    }
    match pi_cli_list_models(agent).await {
        Ok(rows) => (rows, None),
        Err(err) => (
            Vec::new(),
            Some(format!(
                "`{} --list-models` 探测失败: {err}，已返回本地目录中的模型",
                agent.default_binary()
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
        }));
    }
    let (cli_rows, cli_warning) = pi_family_cli_rows_for_refresh(agent).await;
    let mut warning = cli_warning;

    let active = active_providers.clone();
    let mut models = tokio::task::spawn_blocking(move || {
        pi_family_active_provider_models(&user_home, agent, &active)
    })
    .await
    .map_err(|e| ApiError::internal(format!("global model scan task failed: {e}")))?;
    for (provider, mut option) in cli_rows {
        let matches_active = provider
            .as_deref()
            .is_some_and(|pid| active_providers.iter().any(|a| a == pid));
        if !matches_active {
            continue;
        }
        if let Some(pid) = provider.as_deref() {
            if !option.id.contains('/') {
                option.id = format!("{pid}/{}", option.id);
            }
        }
        if models
            .iter()
            .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
        {
            continue;
        }
        models.push(option);
    }
    if models.is_empty() && warning.is_none() {
        warning = Some("宿主机未发现任何可用模型".to_string());
    }
    Ok(Json(RefreshRuntimeModelsResponse {
        models,
        source: "pi-family-global".to_string(),
        warning,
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
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: options,
                    source: "pi-local-chain".to_string(),
                    warning: None,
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
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ApiError::internal(format!("failed to build HTTP client: {e}")))?;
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
            let body_bytes = resp.bytes().await.unwrap_or_default();
            let (_models, details) = extract_all_models_with_details(&body_bytes, true);
            if details.is_empty() {
                continue;
            }
            merge_runtime_model_options(&mut options, runtime_options_from_details(&details));
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            return Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "upstream".to_string(),
                warning: None,
            }));
        }
        return Ok(Json(RefreshRuntimeModelsResponse {
            models: options,
            source: "local".to_string(),
            warning: Some("上游 /models 拉取失败（网络/鉴权/无列表），已返回卡片当前已配置的模型".to_string()),
        }));
    }

    // 官方鉴权卡：纯本地来源，零上游探测（I-047：Kimi 零网络读 config.toml）。
    match agent {
        AgentKind::Codex => {
            let cached = codex_models_from_cache(&state.config.user_home);
            if cached.is_empty() {
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: official_runtime_model_options(AgentKind::Codex),
                    source: "builtin".to_string(),
                    warning: Some(
                        "~/.codex/models_cache.json 不存在或为空，已回落官方内置模型列表".to_string(),
                    ),
                }));
            }
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            state.db.set_profile_cached_models(&row.summary.id, Some(&cached))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models: cached,
                source: "codex-models-cache".to_string(),
                warning: None,
            }))
        }
        AgentKind::Pi | AgentKind::Omp => {
            let home = state.config.user_home.clone();
            let is_pi = agent == AgentKind::Pi;
            let mut cli_rows: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
            let mut warning: Option<String> = None;
            match pi_cli_list_models(agent).await {
                Ok(rows) => cli_rows = rows,
                Err(err) => {
                    warning = Some(format!(
                        "`{} --list-models` 探测失败: {err}，已返回宿主 models.json 中的模型",
                        agent.default_binary()
                    ));
                }
            }
            // I-064: snapshot/official Pi cards merge models-store.json +
            // host models.json + CLI rows; with more than one provider in the
            // mix every tagged id becomes `<provider>/<model>` so vendors
            // never collide. OMP keeps the historical models.json + CLI path.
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
                merge_runtime_model_options(
                    &mut base,
                    cli_rows.into_iter().map(|(_, o)| o).collect(),
                );
                base
            };
            if options.is_empty() && warning.is_none() {
                warning = Some("宿主机未发现任何可用模型".to_string());
            }
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "host".to_string(),
                warning,
            }))
        }
        AgentKind::Claude | AgentKind::Opencode | AgentKind::Grok => {
            let home = state.config.user_home.clone();
            let host_models =
                tokio::task::spawn_blocking(move || host_config_models(&home, agent))
                    .await
                    .map_err(|e| ApiError::internal(format!("host model scan task failed: {e}")))?;
            let mut options = official_runtime_model_options(agent);
            merge_runtime_model_options(&mut options, host_models);
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "official+host".to_string(),
                warning: None,
            }))
        }
        AgentKind::Kimi => {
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
                        }));
                    }
                }
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: Vec::new(),
                    source: "kimi-config-toml".to_string(),
                    warning: Some("config.toml 无 [models] 段或不可读".to_string()),
                }));
            }
            state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models,
                source: "kimi-config-toml".to_string(),
                warning: None,
            }))
        }
        AgentKind::Antigravity => {
            // 035 S2：在该账号隔离 env 下执行原版 `agy models`（零 `-p`，
            // 10s 超时），逐行解析 `<id>\t<Display Name>` 去重返回；失败
            // （二进制缺失 / 超时 / 非零退出 / 零模型行）回落内置精选列表
            // 并附 warning，绝不 500。
            let payload = decrypt_row_payload(state, &row)?;
            let (target_home, is_host_default) = resolve_account_home(
                &payload,
                &state.config.user_home,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
            match agy_cli_models(&target_home, is_host_default).await {
                Ok(models) if !models.is_empty() => {
                    // 039 S1：非空聚合结果写入进程内缓存，供
                    // `get_profile_runtime_settings` 零网络直读；I-029：同时
                    // 持久化到 `cached_models_json`（跨重启保留）。
                    agy_models_cache_write(&row.summary.id, &models);
                    state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models,
                        source: "agy-cli-models".to_string(),
                        warning: None,
                    }))
                }
                Ok(_) => Ok(Json(RefreshRuntimeModelsResponse {
                    models: official_runtime_model_options(agent),
                    source: "builtin".to_string(),
                    warning: Some(
                        "`agy models` 未解析到任何模型行，已回落内置精选模型列表".to_string(),
                    ),
                })),
                Err(err) => Ok(Json(RefreshRuntimeModelsResponse {
                    models: official_runtime_model_options(agent),
                    source: "builtin".to_string(),
                    warning: Some(format!(
                        "`agy models` 探测失败: {err}，已回落内置精选模型列表"
                    )),
                })),
            }
        }
        _ => {
            // 其余平台：返回空数组，绝不发任何 Google 内部请求。
            Ok(Json(RefreshRuntimeModelsResponse {
                models: Vec::new(),
                source: "unsupported".to_string(),
                warning: Some(format!("{agent} 暂不支持实时拉模")),
            }))
        }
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
                p.as_str()
                    .map(str::trim)
                    .is_some_and(|s| {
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

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| ApiError::internal(format!("failed to build HTTP client: {e}")))?;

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
                let body_bytes = resp.bytes().await.unwrap_or_default();
                let latency_ms = started.elapsed().as_millis() as u64;
                if (200..300).contains(&code) {
                    let (models, model_details) = extract_all_models_with_details(&body_bytes, true);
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

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|e| ApiError::internal(format!("failed to build HTTP client: {e}")))?;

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
    let body_bytes = resp.bytes().await.unwrap_or_default();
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
        assert_eq!(details[1].input.as_deref(), Some(["text".to_string()].as_slice()));
        assert_eq!(details[1].name, None);

        assert_eq!(details[2].context_window, Some(4096));
        assert_eq!(details[2].max_tokens, Some(1024));
        assert_eq!(details[2].reasoning, Some(true));
        assert_eq!(details[2].input.as_deref(), Some(["image".to_string()].as_slice()));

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
        assert_eq!(models, vec!["glm-5-turbo", "glm-5-lite", "glm-5-string-levels"]);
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
            Some(
                ["low".to_string(), "high".to_string(), "medium".to_string()].as_slice()
            )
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
        assert_eq!(blank_override[0], "https://api.deepseek.com/anthropic/v1/models");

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
        assert!(volces.iter().any(|u| u == "https://ark.example.test/v1/models"));
        assert!(volces.iter().any(|u| u == "https://ark.example.test/models"));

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
        assert!(zen_go.iter().any(|u| u == "https://opencode.example.test/v1/models"));
        assert!(zen_go.iter().any(|u| u == "https://opencode.example.test/models"));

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
        assert!(zen.iter().any(|u| u == "https://opencode.example.test/models"));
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
            rt.model_thinking_levels.get("gpt-5.1-codex").map(String::as_str),
            Some("xhigh")
        );
        assert_eq!(rt.model_thinking_levels.get("gpt-5").map(String::as_str), Some("low"));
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
                ("codexSubagentReasoningEffort".to_string(), "low".to_string()),
            ]),
            ..Default::default()
        };
        let rt = extract_runtime_settings_from_payload(AgentKind::Codex, &cleared);
        assert_eq!(rt.subagent_model, None);
        assert_eq!(rt.subagent_thinking_level, None);

        let generic_cleared = SecretPayload {
            provider_options: HashMap::from([
                ("subagentModelClear".to_string(), "true".to_string()),
                ("codexSubagentReasoningEffortClear".to_string(), "true".to_string()),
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
            (AgentKind::Opencode, "opencodeSubagentModel", "explore-model"),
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
                ("codexSubagentModel".to_string(), "gpt-5.1-codex-mini".to_string()),
                ("codexSubagentReasoningEffort".to_string(), "medium".to_string()),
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
            merged.model_thinking_levels.get("gpt-5").map(String::as_str),
            Some("low")
        );
        assert_eq!(merged.auto_compact_enabled, Some(true));
        assert_eq!(merged.auto_compact_trigger_tokens, Some(600_000));
        assert_eq!(merged.auto_compact_keep_recent_tokens, Some(20_000));
        assert_eq!(merged.model_compact_overrides.get("glm-5.4"), Some(&200_000));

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
        assert_eq!(merged.model_compact_overrides.get("glm-5.4"), Some(&200_000));

        // Claude：携带 claudeAutoCompactWindow 时同步（非法值 -> None）。
        let with_window = SecretPayload {
            provider_options: HashMap::from([(
                "claudeAutoCompactWindow".to_string(),
                "50000".to_string(),
            )]),
            ..Default::default()
        };
        let merged =
            merge_api_payload_into_runtime_settings(AgentKind::Claude, &with_window, Some(existing));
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
        assert_eq!(opts.get("codexReasoningEffort").map(String::as_str), Some("xhigh"));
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
            ("codexSubagentReasoningEffort".to_string(), "low".to_string()),
            ("codexReasoningEffort".to_string(), "low".to_string()),
            ("claudeAutoCompactWindow".to_string(), "600000".to_string()),
        ]);
        apply_runtime_settings_overlay_to_api_view(AgentKind::Codex, &cleared, &mut model, &mut opts);
        assert_eq!(model, None);
        assert!(!opts.contains_key("codexSubagentModel"));
        assert!(!opts.contains_key("codexSubagentReasoningEffort"));
        assert!(!opts.contains_key("codexReasoningEffort"));
        assert_eq!(opts.get("claudeAutoCompactWindow").map(String::as_str), Some("600000"));

        // Claude：窗口 Some 写字符串、None 删键。
        let claude_rt = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4-5".into()),
            subagent_model: Some("claude-haiku-4-5".into()),
            auto_compact_trigger_tokens: Some(600_000),
            ..Default::default()
        };
        let mut model = None;
        let mut opts = HashMap::new();
        apply_runtime_settings_overlay_to_api_view(AgentKind::Claude, &claude_rt, &mut model, &mut opts);
        assert_eq!(model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            opts.get("claudeSubagentModel").map(String::as_str),
            Some("claude-haiku-4-5")
        );
        assert_eq!(opts.get("claudeAutoCompactWindow").map(String::as_str), Some("600000"));

        let cleared_claude = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: None,
            ..Default::default()
        };
        let mut model = Some("keep-empty".into());
        let mut opts = HashMap::from([(
            "claudeAutoCompactWindow".to_string(),
            "600000".to_string(),
        )]);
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
                ["low".to_string(), "medium".to_string(), "high".to_string(), "xhigh".to_string()]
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
        assert!(extract_runtime_settings_from_payload(AgentKind::Claude, &claude_payload)
            .enabled_models
            .is_none());
        let grok_payload = SecretPayload {
            model: Some("grok-4".into()),
            ..Default::default()
        };
        assert!(extract_runtime_settings_from_payload(AgentKind::Grok, &grok_payload)
            .enabled_models
            .is_none());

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
        let configs: Value = serde_json::from_str(opts.get("opencodeModelConfigs").unwrap()).unwrap();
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
        apply_runtime_settings_overlay_to_api_view(AgentKind::Claude, &claude_rt, &mut model, &mut opts);
        assert_eq!(opts.get("claudeHaikuModel").map(String::as_str), Some("haiku-a"));
        assert_eq!(opts.get("claudeSonnetModel").map(String::as_str), Some("sonnet-a"));
        assert_eq!(opts.get("claudeOpusModel").map(String::as_str), Some("opus-a"));
        assert_eq!(opts.get("claudeFableModel").map(String::as_str), Some("fable-a"));
        assert_eq!(opts.get("claudeAutoCompactWindow").map(String::as_str), Some("600000"));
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

    /// C015 裁决 A 期望表逐条断言：27 行样本 → 恰好 11 条基座，顺序 = 首次
    /// 出现，`id`/`name`/`reasoning_levels` 全部精确；档位按
    /// low→medium→high→xhigh→max 阶梯序；`gpt-oss-120b` 仅 `["medium"]`；
    /// 3 个 Orchestrator 为显式 `Some([])`（非 `None`，前端据此显「无可用档位」）。
    #[test]
    fn parse_agy_models_table_aggregates_27_line_sample_into_11_bases() {
        let options = parse_agy_models_table(AGY_MODELS_27_LINES);
        assert_eq!(options.len(), 11, "exactly 11 bases: {options:?}");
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
        // 期望表 #5：Orchestrator (Neon) → 独立基座，显式 Some([]) 非 None。
        assert_eq!(
            options[4],
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-neon".into(),
                name: Some("Orchestrator (Neon)".into()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            }
        );
        // 期望表 #6：Orchestrator (Carbon) → 独立基座，显式 Some([])。
        assert_eq!(
            options[5],
            RuntimeModelOption {
                id: "gemini-pro-orchestrator".into(),
                name: Some("Orchestrator (Carbon)".into()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            }
        );
        // 期望表 #7：Orchestrator (Argon) → 独立基座，显式 Some([])。
        assert_eq!(
            options[6],
            RuntimeModelOption {
                id: "gemini-pro-orchestrator-argon".into(),
                name: Some("Orchestrator (Argon)".into()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            }
        );
        // 期望表 #8：gemini-3.8-flash，3 档。
        assert_eq!(
            options[7],
            RuntimeModelOption {
                id: "gemini-3.8-flash".into(),
                name: Some("Gemini 3.8 Flash".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #9：claude-opus-5-5，3 档。
        assert_eq!(
            options[8],
            RuntimeModelOption {
                id: "claude-opus-5-5".into(),
                name: Some("Claude Opus 5.5".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #10：claude-sonnet-5-5，3 档。
        assert_eq!(
            options[9],
            RuntimeModelOption {
                id: "claude-sonnet-5-5".into(),
                name: Some("Claude Sonnet 5.5".into()),
                context_window: None,
                reasoning_levels: Some(vec!["low".into(), "medium".into(), "high".into()]),
            }
        );
        // 期望表 #11：gpt-oss-120b，仅 ["medium"]。
        assert_eq!(
            options[10],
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

    /// 039 S1：Antigravity 内置兑底 = 契约 8 条精选基座（准确 name + 档位
    /// 阶梯，无 `-high` 尾缀、无 `reasoning_levels: None`）。
    #[test]
    fn official_runtime_model_options_antigravity_curated_eight_bases() {
        let options = official_runtime_model_options(AgentKind::Antigravity);
        let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "gemini-4-neon",
                "gemini-4-carbon",
                "gemini-4-argon",
                "gemini-4-hydrogen",
                "gemini-3.8-flash",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "gpt-oss-120b",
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
        assert_eq!(options[7].name.as_deref(), Some("GPT-OSS 120B"));
        assert_eq!(
            options[7].reasoning_levels.as_deref(),
            Some(["medium".to_string()].as_slice())
        );
        // 接缝自证：全部显式 Some（档位阶梯），绝非 None。
        assert!(options.iter().all(|o| o.reasoning_levels.is_some()));
    }

    /// 039 S1 缓存接缝：注入 profile_id 直写直读（零网络、零真实 `agy`
    /// 进程）；`get_profile_runtime_settings` 对 Antigravity 官方卡优先命中
    /// 缓存（返回注入列表而非内置兑底），未命中卡回落内置 8 条精选。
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
            .block_on(get_profile_runtime_settings(State(make_state()), Path(hit_id)))
            .unwrap_or_else(|e| panic!("hit handler failed: {} ({})", e.message, e.status));
        // 命中卡：零网络返回注入缓存列表（非内置兑底）。
        assert_eq!(hit.0.available_models, cached);
        let miss = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(get_profile_runtime_settings(State(make_state()), Path(miss_id)))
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
            },
            encrypted_payload: Vec::new(),
        };

        let resolve = |row: &ProfileRow| {
            resolve_profile_available_models_with(&db, &crypto, &user_home, row).unwrap_or_else(
                |e| panic!("resolve failed: {} ({})", e.message, e.status),
            )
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
            resolve_profile_available_models_with(&db, &crypto, &user_home, row).unwrap_or_else(
                |e| panic!("resolve failed: {} ({})", e.message, e.status),
            )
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

    /// `{agent}` 路径段校验：仅 pi/omp 放行；其余已知 agent 与未知串一律 400。
    #[test]
    fn global_runtime_settings_agent_rejects_non_family_agents() {
        assert!(matches!(
            global_runtime_settings_agent("pi"),
            Ok(AgentKind::Pi)
        ));
        assert!(matches!(
            global_runtime_settings_agent("omp"),
            Ok(AgentKind::Omp)
        ));
        for bad in [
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
            saved.runtime_settings.enabled_models.as_deref().map(|m| m.len()),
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
            cleared.runtime_settings.enabled_models.as_deref().map(|m| m.len()),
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
            .block_on(pi_detach_profile(State(make_state()), Path("card-zai".to_string())))
            .unwrap_or_else(|e| panic!("detach live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(detached["detached"], true);
        assert!(!detached["backupId"].is_null());

        let auth: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert!(auth.get("zai-coding-cn").is_none());
        assert_eq!(auth["kimi-coding"]["key"], "sk-kimi-live");
        let models: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        assert!(models["providers"].get("zai-coding-cn").is_none());
        assert!(models["providers"].get("kimi-coding").is_some());

        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["enabledModels"], json!(["kimi-coding/kimi-k3"]));
        assert_eq!(settings["modelThinkingLevels"]["kimi-coding/kimi-k3"], "low");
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
        assert!(global.model_thinking_levels.get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(
            global.model_thinking_levels.get("kimi-coding/kimi-k3").map(String::as_str),
            Some("low")
        );
        assert!(global.model_compact_overrides.get("zai-coding-cn/glm-5.4").is_none());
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
            .block_on(pi_detach_profile(State(make_state()), Path("card-zai-stale".to_string())))
            .unwrap_or_else(|e| panic!("detach stale card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(stale["detached"], true);
        assert!(stale["backupId"].is_null(), "non-live detach must not back up");
        assert_eq!(std::fs::read(agent_dir.join("settings.json")).unwrap(), settings_before);
        assert_eq!(std::fs::read(agent_dir.join("auth.json")).unwrap(), auth_before);

        // ③ 第二张 live 卡撤出 → 删空的 enabledModels / modelThinkingLevels /
        // modelOverrides 键整体删除。
        let detached_kimi = rt
            .block_on(pi_detach_profile(State(make_state()), Path("card-kimi".to_string())))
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
        let auth: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert!(auth.get("kimi-coding").is_none());
    }

    /// I-081 S1：`delete_profile`（OMP Pi-family ApiKey 卡且 is_live == true）
    /// 删除级联同源 —— 删除 DB 行后，在 agent 切换锁下级联清理
    /// auth.json[pid] / models.json.providers[pid] / 全局运行配置[omp] /
    /// `<agent_dir>/settings.json`；非 live 卡删除零触碰磁盘。
    #[test]
    fn delete_profile_cascade_prunes_omp_family_when_live() {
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

        // ① live 卡删除 → DB 行消失 + 磁盘级联清理（kimi 条目全部剔除，
        // deepseek 保留）。
        let deleted = rt
            .block_on(delete_profile(State(make_state()), Path("omp-kimi".to_string())))
            .unwrap_or_else(|e| panic!("delete live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(deleted["deleted"], true);
        assert!(db.get_profile("omp-kimi").unwrap().is_none());
        let auth: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert!(auth.get("kimi-coding").is_none());
        assert_eq!(auth["deepseek"]["key"], "sk-ds-live");
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            settings["enabledModels"],
            json!(["deepseek/deepseek-chat"])
        );
        assert_eq!(settings["modelThinkingLevels"]["deepseek/deepseek-chat"], "medium");
        assert!(settings.get("defaultProvider").is_none());
        assert!(settings.get("defaultModel").is_none());
        assert!(settings["compaction"].get("modelOverrides").is_none());
        let global = load_global_pi_family_runtime_settings(&data_dir, AgentKind::Omp).unwrap();
        assert_eq!(global.default_model, None);
        assert!(global.model_thinking_levels.get("kimi-coding/kimi-k3").is_none());
        let enabled: Vec<String> = global
            .enabled_models
            .as_ref()
            .unwrap()
            .iter()
            .map(|o| o.id.clone())
            .collect();
        assert_eq!(enabled, vec!["deepseek/deepseek-chat".to_string()]);

        // ② 非 live 卡删除 → 零触碰：settings.json 与全局存储字节不变。
        let settings_before = std::fs::read(agent_dir.join("settings.json")).unwrap();
        let global_before =
            std::fs::read(data_dir.join("pi-family-runtime-settings.json")).unwrap();
        let deleted_non_live = rt
            .block_on(delete_profile(State(make_state()), Path("omp-ds".to_string())))
            .unwrap_or_else(|e| panic!("delete non-live card: {} ({})", e.message, e.status))
            .0;
        assert_eq!(deleted_non_live["deleted"], true);
        assert!(db.get_profile("omp-ds").unwrap().is_none());
        assert_eq!(std::fs::read(agent_dir.join("settings.json")).unwrap(), settings_before);
        assert_eq!(
            std::fs::read(data_dir.join("pi-family-runtime-settings.json")).unwrap(),
            global_before
        );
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
}
