use super::*;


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


/// Read-only account environment resolution for a profile.
/// Zero network, zero disk writes, zero plaintext credential exposure:
/// returns only the resolved isolated directory / host-default metadata.
/// Stage 165 (A2 / A3): 将指定 `Claude` / `Codex` 面板 API 池卡的凭据与配置
/// 原子同步写入专用共享副本目录 `<data_dir>/<agent>-accounts/account-api/`（D-104 定名，仅 Claude/Codex），
/// 绝不触碰宿主原生目录，也绝不创建 `instances/<name>/`。
pub(crate) async fn sync_shared_api_replica_for_row(
    state: &AppState,
    row: &ProfileRow,
) -> Result<PathBuf, ApiError> {
    let agent = row.summary.agent;
    if !uses_shared_api_replica(agent, row.summary.auth_kind) {
        return Err(ApiError::bad_request(format!(
            "profile {} ({}) [{}] 不属于 Claude/Codex 专用共享 API 副本范围",
            row.summary.name, row.summary.id, agent
        )));
    }
    let runtime_settings = ensure_api_runtime_settings_seeded(state, row)?;
    let mut payload = decrypt_row_payload(state, row)?;
    if let Some(settings) = runtime_settings.as_ref() {
        if supports_runtime_settings_agent(agent) {
            apply_runtime_settings_overlay_to_api_view(
                agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }
    let api_dir = state.config.agent_api_shared_dir(agent);
    let task_api_dir = api_dir.clone();
    let task_user_home = state.config.user_home.clone();
    let task_data_dir = state.config.data_dir.clone();
    let task_payload = payload;
    let task_settings = runtime_settings;
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        std::fs::create_dir_all(&task_api_dir)?;
        crate::account_dirs::ensure_account_dir_skeleton(
            agent,
            &task_api_dir,
            &task_user_home,
            &task_data_dir,
        )?;
        match agent {
            AgentKind::Claude => {
                crate::providers::claude::ClaudeProvider
                    .apply_to_dir(&task_api_dir, &task_payload)?;
                // D-110：副本 .claude.json 首次以宿主为模板生成、之后只改审批键。
                crate::providers::claude::ClaudeProvider::ensure_shared_replica_claude_json(
                    &task_api_dir,
                    &task_user_home,
                    &task_payload,
                )?;
            }
            AgentKind::Codex => {
                crate::providers::codex::CodexProvider.apply_to_dir(
                    &task_api_dir,
                    &task_payload,
                    FsPath::new(""),
                )?;
                // D-110/I-405：hooks.state 键改写为副本自身路径（此前恒错传空目录从未改写）。
                crate::providers::codex::CodexProvider::rewrite_hooks_state_in_config_file(
                    &task_api_dir.join("config.toml"),
                    &task_user_home.join(".codex"),
                    &task_api_dir,
                )?;
            }
            _ => {}
        }
        if let Some(settings) = task_settings.as_ref() {
            let ctx = runtime_apply_context(agent, &task_payload);
            match agent {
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
                _ => {}
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| ApiError::internal(format!("sync shared api replica task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("failed to sync shared api replica: {e}")))?;
    Ok(api_dir)
}

pub async fn get_profile_account_env(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user_home = state.config.user_home.clone();
    if id == "native" || id.starts_with("builtin-host-") {
        let parsed_agent = id
            .strip_prefix("builtin-host-")
            .and_then(|raw| raw.parse::<AgentKind>().ok());
        let (env, unset_env) = match parsed_agent {
            Some(a) => crate::account_dirs::build_profile_env_spec(a, None, true),
            None => (
                HashMap::new(),
                crate::account_dirs::ENGINE_CONFIG_DIR_ENV_VARS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            ),
        };
        return Ok(Json(json!({
            "ok": true,
            "kind": "native",
            "agent": parsed_agent.map(|a| a.as_str()),
            "accountHome": user_home.display().to_string(),
            "accountDir": Value::Null,
            "isHostDefault": true,
            "env": env,
            "unsetEnv": unset_env,
        })));
    }
    let row = state.db.get_profile(&id)?.ok_or_else(|| {
        ApiError::not_found(format!(
            "profile {id} 未命中（面板数据库中不存在该 profile）"
        ))
    })?;
    let agent = row.summary.agent;
    // Stage 165 (C2): 彻底拦截已废弃的 LiveSnapshot（OpenCode-live）幽灵记录。
    if row.summary.auth_kind == AuthKind::LiveSnapshot {
        return Err(ApiError::not_found(format!(
            "profile {} ({}) [{}] 为已废弃的 live_snapshot 幽灵记录（无磁盘实体），请改用 builtin-host-{}",
            row.summary.name, row.summary.id, agent, agent
        )));
    }

    // Stage 165 (A2): Claude / Codex 专用共享 API 副本——先按请求精确 profileId
    // 原子同步写入 `<data_dir>/<agent>-accounts/account-api/`（D-104，仅 Claude/Codex；Kimi/Grok 共享兜底仍旧根），再返回单一真源 env，
    // 绝不创建或回落到 `instances/<name>/`。
    if uses_shared_api_replica(agent, row.summary.auth_kind) {
        let api_dir = sync_shared_api_replica_for_row(&state, &row).await?;
        let (env, unset_env) =
            crate::account_dirs::build_profile_env_spec(agent, Some(&api_dir), false);
        return Ok(Json(json!({
            "ok": true,
            "kind": "api_replica",
            "agent": agent.as_str(),
            "accountHome": api_dir.display().to_string(),
            "accountDir": api_dir.display().to_string(),
            "isHostDefault": false,
            "env": env,
            "unsetEnv": unset_env,
        })));
    }

    let payload = decrypt_row_payload(&state, &row)?;

    if agent == AgentKind::Antigravity {
        let (target_home, is_host_default) = resolve_account_home(&payload, &user_home)
            .map_err(|_| {
                ApiError::not_found(format!(
                    "profile {} ({}) [{}] 无磁盘实体（account env directory not found）",
                    row.summary.name, row.summary.id, agent
                ))
            })?;
        // I-361：非宿主默认副号目录必须真实存在（已删除目录一律 404，绝不回传幽灵路径）。
        if !is_host_default && !target_home.is_dir() {
            return Err(ApiError::not_found(format!(
                "profile {} ({}) [{}] 无磁盘实体（account env directory not found）",
                row.summary.name, row.summary.id, agent
            )));
        }
        let kind = if is_host_default {
            "native"
        } else {
            "account_home"
        };
        let (env, unset_env) =
            crate::account_dirs::build_profile_env_spec(agent, Some(&target_home), is_host_default);
        return Ok(Json(json!({
            "ok": true,
            "kind": kind,
            "agent": agent.as_str(),
            "accountHome": target_home.display().to_string(),
            "accountDir": target_home.display().to_string(),
            "isHostDefault": is_host_default,
            "env": env,
            "unsetEnv": unset_env,
        })));
    }

    // Non-antigravity engines: prefer the existing zero-copy account dir
    // resolver, then explicit path-ish payload keys that point at a real dir.
    if let Some(result) =
        crate::account_dirs::resolve_account_dir(agent, &payload, &user_home)
    {
        if let Ok((dir, is_host_default)) = result {
            if is_host_default || dir.is_dir() {
                let kind = if is_host_default {
                    "native"
                } else {
                    "account_home"
                };
                let (env, unset_env) =
                    crate::account_dirs::build_profile_env_spec(agent, Some(&dir), is_host_default);
                return Ok(Json(json!({
                    "ok": true,
                    "kind": kind,
                    "agent": agent.as_str(),
                    "accountHome": dir.display().to_string(),
                    "accountDir": dir.display().to_string(),
                    "isHostDefault": is_host_default,
                    "env": env,
                    "unsetEnv": unset_env,
                })));
            }
        }
    }

    const PATH_KEYS: [&str; 6] = [
        "accountDir",
        "account_dir",
        "configDir",
        "config_dir",
        "accountHome",
        "account_home",
    ];
    for map in [&payload.provider_options, &payload.extra_env] {
        for key in PATH_KEYS {
            let Some(raw) = map.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let dir = PathBuf::from(raw);
            if dir.is_dir() {
                let (env, unset_env) =
                    crate::account_dirs::build_profile_env_spec(agent, Some(&dir), false);
                return Ok(Json(json!({
                    "ok": true,
                    "kind": "account_home",
                    "agent": agent.as_str(),
                    "accountHome": dir.display().to_string(),
                    "accountDir": dir.display().to_string(),
                    "isHostDefault": false,
                    "env": env,
                    "unsetEnv": unset_env,
                })));
            }
        }
    }

    // Fallback: latest non-empty existing instance profile_dir for this profile.
    let instances = state.db.list_instances()?;
    if let Some(dir) = instances
        .iter()
        .filter(|inst| inst.profile_id == id)
        .map(|inst| inst.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .find(|dir| dir.is_dir())
    {
        let (env, unset_env) =
            crate::account_dirs::build_profile_env_spec(agent, Some(&dir), false);
        return Ok(Json(json!({
            "ok": true,
            "kind": "instance",
            "agent": agent.as_str(),
            "accountHome": dir.display().to_string(),
            "accountDir": dir.display().to_string(),
            "isHostDefault": false,
            "env": env,
            "unsetEnv": unset_env,
        })));
    }

    Err(ApiError::not_found(format!(
        "profile {} ({}) [{}] 无磁盘实体或凭据目录缺失（account env directory not found）",
        row.summary.name, row.summary.id, agent
    )))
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


pub(super) fn is_sensitive_option_key(key: &str) -> bool {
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


pub(super) fn sanitize_provider_options(raw: HashMap<String, String>) -> HashMap<String, String> {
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
pub(super) const OMP_CONFIG_RETIRED_MESSAGE: &str = "omp 已退出配置体系，仅保留历史档案展示与已有实例启动";


/// D4 守卫：omp 的档案创建 / 导入 / 更新 / 鉴权 / 运行设置 / 模型与额度刷新
/// 等配置入口一律在触发任何读写之前拒绝。
pub(super) fn guard_omp_config_entry(agent: AgentKind) -> Result<(), ApiError> {
    if agent == AgentKind::Omp {
        return Err(ApiError::bad_request(OMP_CONFIG_RETIRED_MESSAGE));
    }
    Ok(())
}


/// `zcode` / `devin` / `antigravity` / `gemini` 仅支持官方鉴权（快照登录 / OAuth），拒绝第三方 API 预设注入。
pub(super) fn validate_auth_kind_for_agent(agent: AgentKind, auth_kind: AuthKind) -> Result<(), ApiError> {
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
    let mut summary = ProfileSummary {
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
    // 阶段 137 S2：首条自动挂载——claude/codex 非 test-full-copy ApiKey 卡在
    // 该 agent 无挂载记录时自动设为挂载条目（已有挂载不覆盖；只写挂载表，
    // 不动默认指针，与 activate 互不相干）。
    super::api_environment::try_auto_mount_first_api_card(
        &state,
        req.agent,
        &summary.id,
        auth_kind,
        &summary.tags,
    );
    // `insert_profile` 不写 runtime_settings_json 列；非空时补一次纯配置落盘
    // （沿用 created_at，不改变卡片新鲜度）。
    if let Some(settings) = runtime_settings_seeded.as_ref() {
        state
            .db
            .update_runtime_settings(&summary.id, Some(settings), &summary.created_at)?;
    }
    // 135 S3b（C560）：新建卡按 Agent 默认运行设置播种（仅
    // `runtime_settings.is_none()` 时生效，已显式指定的绝不覆盖）。
    super::agent_defaults::seed_profile_defaults_if_configured(&state, &mut summary);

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


/// `clearApiKey: Some(true)` drops the stored secret and its credential hint.
pub(super) fn apply_clear_api_key(
    payload: &mut SecretPayload,
    credential_hint: &mut Option<String>,
    clear: Option<bool>,
) {
    if clear == Some(true) {
        payload.api_key = None;
        *credential_hint = None;
    }
}


/// C676 #3: when a Pi card's stored `base_url` is exactly its native
/// builtin provider's official default endpoint, clear it to `None` in
/// the payload being synced/persisted. User-supplied non-official
/// addresses (relay/proxy, `api.kimi.ai`, …) are never touched. Returns
/// true when the payload was changed.
pub(super) fn clear_official_builtin_base_url(payload: &mut SecretPayload) -> bool {
    let Some(raw) = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let raw = raw.to_string();
    let (provider_id, _) = crate::providers::pi::resolve_provider_and_api(payload);
    if !crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&provider_id.as_str()) {
        return false;
    }
    if !crate::providers::pi::is_builtin_default_base_url(&provider_id, Some(&raw)) {
        return false;
    }
    payload.base_url = None;
    true
}


/// C681: Pi-family coexist sync to the host `<agent_dir>/` (auth.json +
/// models.json; `settings.json` is never touched). Shared by
/// `update_profile` and `api_pool::update_api_pool_entry` so pool edits
/// reached already-live Pi cards exactly like single-card edits. Callers
/// must already hold `agent_switch_lock(agent)` (the lock is not
/// re-entrant); failures surface as an explicit internal error, never a
/// silent success.
pub(crate) async fn sync_pi_family_coexist_to_host(
    state: &AppState,
    agent: AgentKind,
    payload: SecretPayload,
) -> Result<(), ApiError> {
    let user_home = state.config.user_home.clone();
    tokio::task::spawn_blocking(move || {
        crate::providers::pi::apply_pi_provider_coexist_in(
            &crate::providers::pi::pi_family_dir(&user_home, agent),
            &payload,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("pi-family key sync task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("pi-family key sync failed: {e}")))?;
    Ok(())
}


/// I-300：请求只携带 `name` / `tags` / `notes`（敏感字段全部缺省，
/// `clearApiKey` 不是 `Some(true)`）时为纯元数据更新。
pub(super) fn update_request_is_metadata_only(req: &UpdateProfileRequest) -> bool {
    req.api_key.is_none()
        && req.base_url.is_none()
        && req.model.is_none()
        && req.extra_env.is_none()
        && req.extra_env_patch.is_none()
        && req.provider_options.is_none()
        && req.clear_api_key != Some(true)
}


pub async fn update_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProfileRequest>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let initial_row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 历史档案只读展示，更新入口在解密/加锁/写盘之前拒止。
    guard_omp_config_entry(initial_row.summary.agent)?;

    // Y4: agent 切换锁提前到临界区入口，覆盖「再读行 → 合并 → 写库 → 活跃卡
    // 落盘」全程；下方活跃卡同步复用此锁，绝不在持锁期间重复获取同一把锁。
    // Stage 138 R1 #1：锁前行仅用于判定 agent 与 omp 守卫；取锁后必须重新
    // 从 DB 读取当前行——等待锁期间持锁方的并发改动（base_url /
    // encrypted_payload 等）须以库内现值为准，绝不拿锁前旧行整行覆盖。
    let agent = initial_row.summary.agent;
    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;
    let mut row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    guard_omp_config_entry(row.summary.agent)?;

    // I-300 + C620：纯元数据更新（只含 name/tags/notes）零副作用快路径——
    // 只写这三列：不解密（不调 `decrypt_row_payload`）、不重新加密
    // （`encrypted_payload` 原字节不变）、不写 `runtime_settings`、不 bump
    // `updated_at`、不调任何宿主同步（`apply_to_default` / Pi 共存同步 /
    // rotate 快照刷新），也不做会解密的响应标注。默认卡（is_active_default）
    // 改名同样走此路，宿主原生配置字节不变。
    // Stage 138 R1 #1：改走窄元数据更新（仅实际提交的列），响应从 DB
    // 重新读取当前行返回（并发字段即时反映）。
    if update_request_is_metadata_only(&req) {
        let name_value: Option<String> = match &req.name {
            Some(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::bad_request("Profile 名称不能为空"));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let notes_value: Option<Option<String>> = req.notes.as_ref().map(|notes| {
            let trimmed = notes.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        let notes_arg: Option<Option<&str>> = match &notes_value {
            Some(Some(text)) => Some(Some(text.as_str())),
            Some(None) => Some(None),
            None => None,
        };
        state.db.update_profile_metadata(
            &id,
            name_value.as_deref(),
            req.tags.as_deref(),
            notes_arg,
        )?;
        let fresh = state
            .db
            .get_profile(&id)?
            .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
        // 响应标注（免解密）：仅内置坑位卡可由 id 前缀判定宿主默认，
        // 并只读探测宿主旧 API 残留（I-106 徽章保真）；其余卡不做需解密
        // 的标注，保持零解密承诺。绝不回写 DB。
        let mut resp_summary = fresh.summary;
        if crate::api::system::is_builtin_host_profile_id(&resp_summary.id)
            && resp_summary.auth_kind == AuthKind::OAuth
            && ZERO_COPY_AGENTS.contains(&resp_summary.agent)
        {
            resp_summary.is_host_default = Some(true);
            let remnants =
                inspect_host_api_remnants(resp_summary.agent, &state.config.user_home);
            if !remnants.is_empty() {
                resp_summary.host_api_remnants = Some(remnants);
            }
        }
        return Ok(Json(resp_summary));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let old_api_key = payload.api_key.clone();
    let old_base_url = payload.base_url.clone();
    let old_model = payload.model.clone();
    let old_provider_options = payload.provider_options.clone();
    let old_extra_env = payload.extra_env.clone();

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

    // I-300：模型 / 思考等级 / 启用模型只认 `runtime_settings`（由
    // `PUT .../runtime-settings` 与新建卡首次提取管辖）——删除此处旧的
    // `merge_api_payload_into_runtime_settings` 合并调用，`update_profile`
    // 的 model/providerOptions 只落 payload 与列，不再回写 runtime_settings。
    // R3: 落盘前剔除临时键，`claudeAutoCompactWindowClear` 永不进密文 payload。
    payload.provider_options.remove("claudeAutoCompactWindowClear"); crate::api::api_pool::validate_commandcode_profile(payload.model.as_deref(), &payload.provider_options)?;

    // C676 #3: Pi card synced on edit — an official-default builtin
    // base_url stored by an older version clears to None here (and counts
    // as a sensitive change below, so the host coexist/apply sync
    // self-heals models.json). Custom relay addresses stay untouched.
    if row.summary.agent == AgentKind::Pi && clear_official_builtin_base_url(&mut payload) {
        row.summary.base_url = None;
    }

    row.summary.updated_at = Utc::now().to_rfc3339();
    row.encrypted_payload = state.crypto.encrypt_json(&payload)?.into_bytes();

    state.db.update_profile(&row)?;

    // I-300 + C620：宿主同步只在敏感字段（api_key / clear_api_key /
    // base_url / model / provider_options / extra_env / extra_env_patch）
    // 真有变化时执行——按最终 payload 与更新前快照逐项比对（clearApiKey
    // 的效果已落入 api_key 变化）；字段缺省或同值提交不触发同步。
    let sensitive_changed = payload.api_key != old_api_key
        || payload.base_url != old_base_url
        || payload.model != old_model
        || payload.provider_options != old_provider_options
        || payload.extra_env != old_extra_env;

    // If this profile is already the active host default, immediately sync the updated
    // config (model, baseUrl, extra models, slots, API key, etc.) to host disk so edits
    // take effect without requiring the user to re-activate it. The pure-config
    // runtime channel layers right on top (existing runtime_settings, unchanged
    // by this endpoint), so Compact/Thinking tunables are not lost to the
    // payload rewrite.
    if row.summary.is_active_default && sensitive_changed {
        // Y4: 函数入口已持有该 agent 的切换锁，此处直接复用，不再重复获取。
        let user_home = state.config.user_home.clone();
        let sync_payload = payload.clone();
        let sync_settings = row
            .summary
            .runtime_settings
            .clone()
            .filter(|s| !s.is_empty());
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
    // base_url / model / provider_options / extra_env 任一变化，即在已持有的
    // `agent_switch_lock` 下调用 `apply_pi_provider_coexist_in` 同步落盘
    // `auth.json` 与 `models.json`（硬红线：settings.json 绝不动），免去
    // 「改模型后必须移除重挂才生效」；仅改名/标签等非管辖字段不触发同步。
    if was_live
        && matches!(agent, AgentKind::Pi | AgentKind::Omp)
        && row.summary.auth_kind == AuthKind::ApiKey
        && sensitive_changed
        && (cfg!(test) || crate::config::is_agent_cli_installed(agent))
    {
        // Y4: 函数入口已持有该 agent 的切换锁，此处直接复用，不再重复获取。
        sync_pi_family_coexist_to_host(&state, agent, payload.clone()).await?;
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


#[derive(Debug, Default, Deserialize)]
pub struct DeleteProfileQuery {
    #[serde(default, rename = "keepDir", alias = "keep_dir")]
    pub keep_dir: Option<bool>,
}


pub async fn delete_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DeleteProfileQuery>,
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

    let keep_dir = query.keep_dir.unwrap_or(false);
    let mut removed_account_home = false;
    if !keep_dir && row.summary.agent == AgentKind::Antigravity {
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
    } else if !keep_dir
        && matches!(
            row.summary.agent,
            AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
        )
    {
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
        "keptAccountDir": keep_dir,
    })))
}


/// Deletion safety: `path` must canonicalize strictly inside `root` (and never
/// equal it), so a stray/symlinked pointer can never escape the accounts root.
pub(super) fn path_is_strictly_within(path: &FsPath, root: &FsPath) -> bool {
    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canon != canon_root && canon.starts_with(&canon_root)
}


/// I-041 激活前安装校验：未安装 CLI 的 agent 禁止设为默认生效（仅可保存预设），
/// 在创建备份/写盘之前直接拒绝，绝不在 `user_home` 下创建任何目录或文件。
/// `installed` 为探测结果（生产传 `config::is_agent_cli_installed(agent)`，单测可注入 false）；
/// `enforce` 为生产开关：运行构建恒 `true`，`cargo test` 构建经 `cfg!(test)` 默认跳过，
/// 保证既有离线测试不因宿主机未装某个 CLI 而误挂。
pub(super) fn ensure_agent_installed_for_activate(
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
pub(super) fn shared_api_replica_backup_targets(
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
    // `<data_dir>/<agent>-accounts/account-api/`（D-104，仅 Claude/Codex；Kimi/Grok 共享兜底仍旧根），宿主默认目录零触碰）。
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
    // 共享 API 副本目录 `<data_dir>/<agent>-accounts/account-api/`（D-104，仅 Claude/Codex；Kimi/Grok 共享兜底仍旧根）（全部第三方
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
                        crate::providers::claude::ClaudeProvider::ensure_shared_replica_claude_json(
                            &task_api_dir,
                            &task_user_home,
                            &task_payload,
                        )?;
                    }
                    AgentKind::Codex => {
                        crate::providers::codex::CodexProvider.apply_to_dir(
                            &task_api_dir,
                            &task_payload,
                            FsPath::new(""),
                        )?;
                        crate::providers::codex::CodexProvider::rewrite_hooks_state_in_config_file(
                            &task_api_dir.join("config.toml"),
                            &task_user_home.join(".codex"),
                            &task_api_dir,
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
pub(super) fn family_display_name(agent: AgentKind) -> String {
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
pub(super) fn clear_same_provider_active_default(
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

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // Stage 138 R1 #1 + R2（C641）：取锁后重读当前行并重解密，对最新行重新
    // 校验「Pi 且 API Key 卡」与「密钥非空」；不符合立即返回 400，绝不执行
    // 备份、落盘或 clear_same_provider_active_default。
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    guard_omp_config_entry(agent)?;
    if agent != AgentKind::Pi || row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 {} API Key 卡，无法接入",
            family_display_name(agent)
        )));
    }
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

    // C676 #3: attach sync clears a legacy official-default builtin
    // base_url — in the host-bound payload and in the stored card — so
    // the coexist merge zero-writes instead of re-writing the official
    // endpoint into models.json. Custom addresses are untouched.
    let mut attach_payload = payload.clone();
    if clear_official_builtin_base_url(&mut attach_payload) {
        let mut cleared_row = row.clone();
        cleared_row.summary.base_url = None;
        cleared_row.encrypted_payload =
            state.crypto.encrypt_json(&attach_payload)?.into_bytes();
        state.db.update_profile(&cleared_row)?;
    }

    let profile_name = row.summary.name.clone();
    let data_dir = state.config.data_dir.clone();
    let user_home = state.config.user_home.clone();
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
