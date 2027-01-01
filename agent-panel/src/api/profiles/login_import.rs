use super::*;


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
    // 135 S3b（C560）：新建 Antigravity 卡按 Agent 默认运行设置播种（仅
    // `runtime_settings.is_none()` 时生效，已显式指定的绝不覆盖）。
    let mut summary = summary;
    super::agent_defaults::seed_profile_defaults_if_configured(&state, &mut summary);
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
    // 135 S3b（C560）：新建零拷贝卡按 Agent 默认运行设置播种（仅
    // `runtime_settings.is_none()` 时生效，已显式指定的绝不覆盖）。
    super::agent_defaults::seed_profile_defaults_if_configured(&state, &mut summary);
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


// ==================== Stage 137 S5：pi 登录 / 检测、opencode 登录与模型实时读取 ====================

/// pi 登录 / 检测共用的 provider 严格白名单。provider 只以 argv 数组元素
/// 传入 CLI，绝不拼 shell 字符串，白名单外一律 400。
pub(super) const PI_LOGIN_PROVIDERS: [&str; 9] = [
    "anthropic",
    "openai",
    "openai-codex",
    "github-copilot",
    "openrouter",
    "kimi-coding",
    "meta",
    "xai",
    "radius",
];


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
pub(super) fn apply_extra_env_patch(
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


/// Stage 165 (C1): 泛化 TUI 登录终端启动端点 `POST /api/v1/agents/{agent}/login-terminal`。
/// 支持可选 `profileId`：
/// - 单目录原生引擎（OpenCode/Gemini/Copilot/Zcode/Devin/Muse）及原生卡：启动原生环境；
/// - Kimi/Grok/Claude/Codex/Antigravity 副本卡：注入对应隔离目录环境变量与 `<AGENT>_SHIM_BYPASS=1`。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentLoginTerminalRequest {
    pub profile_id: Option<String>,
}

pub async fn agent_login_terminal(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let agent: AgentKind = agent_raw
        .trim()
        .parse()
        .map_err(|_| ApiError::bad_request(format!("不支持的 agent: {agent_raw}")))?;
    guard_omp_config_entry(agent)?;
    if agent == AgentKind::Pi {
        return Err(ApiError::bad_request(
            "Pi 登录请使用 /api/v1/agents/pi/login-terminal",
        ));
    }
    let req: AgentLoginTerminalRequest = if body.is_empty() {
        AgentLoginTerminalRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("无效的登录终端请求体: {e}")))?
    };

    if !cfg!(test) && !crate::config::is_agent_cli_installed(agent) {
        return Err(ApiError::bad_request(format!(
            "本机未安装 {} CLI（{}），无法打开登录终端；安装后即可使用",
            agent,
            agent.default_binary()
        )));
    }

    let user_home = state.config.user_home.clone();
    let requested_pid = req
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (target_dir, is_host_default, resolved_profile_id, resolved_profile_name) =
        match requested_pid {
            None | Some("native") => (
                user_home.clone(),
                true,
                format!("builtin-host-{}", agent.as_str()),
                format!("{} 原生环境", agent.as_str()),
            ),
            Some(pid) if pid.starts_with("builtin-host-") => (
                user_home.clone(),
                true,
                pid.to_string(),
                format!("{} 原生环境", agent.as_str()),
            ),
            Some(pid) => {
                let row = state.db.get_profile(pid)?.ok_or_else(|| {
                    ApiError::not_found(format!(
                        "profile {pid} [{agent}] 未命中（不存在于面板数据库）"
                    ))
                })?;
                if row.summary.agent != agent {
                    return Err(ApiError::bad_request(format!(
                        "profile {} ({}) 属于 {}，与请求路径 {} 不匹配",
                        row.summary.name, row.summary.id, row.summary.agent, agent
                    )));
                }
                if row.summary.auth_kind == AuthKind::LiveSnapshot {
                    return Err(ApiError::bad_request(format!(
                        "profile {} ({}) [{}] 为已废弃的 live_snapshot，请使用原生环境 builtin-host-{}",
                        row.summary.name, row.summary.id, agent, agent
                    )));
                }
                let payload = decrypt_row_payload(&state, &row)?;
                if let Some(Ok((dir, is_host))) =
                    crate::account_dirs::resolve_account_dir(agent, &payload, &user_home)
                {
                    if !is_host {
                        let task_agent = agent;
                        let task_dir = dir.clone();
                        let task_home = user_home.clone();
                        let task_data = state.config.data_dir.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            crate::account_dirs::ensure_account_dir_skeleton(
                                task_agent, &task_dir, &task_home, &task_data,
                            )
                        })
                        .await;
                    }
                    (dir, is_host, row.summary.id.clone(), row.summary.name.clone())
                } else {
                    (user_home.clone(), true, row.summary.id.clone(), row.summary.name.clone())
                }
            }
        };

    let (env_map, _unset_env) = crate::account_dirs::build_profile_env_spec(
        agent,
        if is_host_default {
            None
        } else {
            Some(target_dir.as_path())
        },
        is_host_default,
    );

    let argv: Vec<String> = match agent {
        AgentKind::Opencode => vec![
            opencode_login_binary(),
            "auth".to_string(),
            "login".to_string(),
        ],
        _ => vec![agent.default_binary().to_string()],
    };

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.profile_id".to_string(), resolved_profile_id.clone());
    labels.insert("agent_panel.profile_name".to_string(), resolved_profile_name);
    labels.insert(
        "agent_panel.purpose".to_string(),
        format!("{}-login", agent.as_str()),
    );
    let terminal_name = format!(
        "{}-login-{}",
        agent.as_str(),
        resolved_profile_id.chars().take(12).collect::<String>()
    );
    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: argv.clone(),
            cwd: user_home.display().to_string(),
            name: Some(terminal_name),
            env: env_to_btree(env_map.clone()),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    Ok(Json(json!({
        "ok": true,
        "agent": agent.as_str(),
        "profileId": resolved_profile_id,
        "paneId": term.address.clone(),
        "terminal": term.address.clone(),
        "address": term.address,
        "name": term.name,
        "argv": argv,
        "accountDir": target_dir.display().to_string(),
        "isHostDefault": is_host_default,
        "env": env_map,
    })))
}
