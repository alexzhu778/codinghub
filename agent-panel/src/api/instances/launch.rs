use super::*;


// D-015 / I-045：实例托管标记——启动时把实例目录注入进程环境，
// `env_bytes_match_profile_dir` 据此把换号后 HOME 指向账号目录的进程
// 仍可靠识别为该实例的托管进程。
pub(crate) const INSTANCE_DIR_MARKER_ENV: &str = "AGENT_PANEL_INSTANCE_DIR";

pub(super) fn inject_instance_marker(env_map: &mut HashMap<String, String>, instance_dir: &FsPath) {
    env_map.insert(
        INSTANCE_DIR_MARKER_ENV.to_string(),
        instance_dir.display().to_string(),
    );
}

pub(super) fn inject_pane_launch_env(
    config: &crate::config::AppConfig,
    agent: AgentKind,
    env_map: &mut HashMap<String, String>,
) {
    for (key, value) in crate::sessions::codex_pane_env_from_config(config, agent) {
        env_map.insert(key, value);
    }
}

/// Stage-094 (S4a): card tags decide the isolated-dir layout. A card carrying
/// exactly `test-full-copy` gets the materialized full-copy test layout; every
/// other card keeps the legacy shallow-symlink path byte-identical.
pub(super) fn isolated_dir_options_for_profile(
    row: &crate::db::ProfileRow,
) -> crate::providers::IsolatedDirOptions {
    crate::providers::IsolatedDirOptions {
        full_copy: row
            .summary
            .tags
            .iter()
            .any(|t| t == crate::providers::TEST_FULL_COPY_TAG),
    }
}

/// 阶段 137 S2（C597 #4）：`test-full-copy` 测试卡判定（标签精确命中）。
#[allow(dead_code)]
pub(crate) fn is_test_full_copy_profile(row: &crate::db::ProfileRow) -> bool {
    row.summary
        .tags
        .iter()
        .any(|t| t == crate::providers::TEST_FULL_COPY_TAG)
}

/// 阶段 137 S2：claude/codex API 卡（非 test-full-copy）资格（与挂载表同口径）。
/// Stage 166 (M1-2): 为 Claude/Codex 共享 `account-api/` 副本构造纯净启动环境变量。
/// 凭据已由 `sync_shared_api_replica_for_row` 原子落盘至 `account-api/`，此处只传目录指针与旁路标记，
/// 绝不创建或写入 `instances/<name>/`。
pub(super) fn build_shared_api_launch_env(
    agent: AgentKind,
    shared_api_dir: &FsPath,
    payload: &crate::models::SecretPayload,
) -> HashMap<String, String> {
    let mut env = HashMap::new();
    match agent {
        AgentKind::Claude => {
            env.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                shared_api_dir.display().to_string(),
            );
            env.insert("CLAUDE_SHIM_BYPASS".to_string(), "1".to_string());
        }
        AgentKind::Codex => {
            env.insert(
                "CODEX_HOME".to_string(),
                shared_api_dir.display().to_string(),
            );
            env.insert("CODEX_SHIM_BYPASS".to_string(), "1".to_string());
        }
        _ => {}
    }
    for (k, v) in &payload.extra_env {
        let kt = k.trim();
        if kt.is_empty()
            || kt == "CLAUDE_CONFIG_DIR"
            || kt == "CODEX_HOME"
        {
            continue;
        }
        env.insert(kt.to_string(), v.clone());
    }
    env
}

pub(super) fn is_api_environment_eligible_profile(
    agent: AgentKind,
    auth_kind: AuthKind,
    tags: &[String],
) -> bool {
    matches!(agent, AgentKind::Claude | AgentKind::Codex)
        && auth_kind == AuthKind::ApiKey
        && !tags
            .iter()
            .any(|t| t == crate::providers::TEST_FULL_COPY_TAG)
}

/// 阶段 137 S2（C597 #5）：在 `prepare_isolated_dir_with_options` 之前先以
/// 面板真实 `data_dir` 补齐宿主共享软链（仅 claude/codex 非 test-full-copy、
/// 非零拷贝绑定的 API 卡；官方凭据绝不链接/复制）。provider 内部也会以从
/// 实例目录反推的真实 data_dir 调用同一骨架（幂等），此处保证任意实例目录
/// 位置都传入 `state.config.data_dir` 而非任何推算值。
pub(super) fn ensure_api_snapshot_skeleton(
    state: &AppState,
    agent: AgentKind,
    row: &crate::db::ProfileRow,
    payload: &crate::models::SecretPayload,
    instance_dir: &FsPath,
) -> Result<(), ApiError> {
    if !is_api_environment_eligible_profile(agent, row.summary.auth_kind, &row.summary.tags) {
        return Ok(());
    }
    if crate::account_dirs::resolve_account_dir(agent, payload, &state.config.user_home).is_some() {
        return Ok(());
    }
    crate::account_dirs::ensure_account_dir_skeleton(
        agent,
        instance_dir,
        &state.config.user_home,
        &state.config.data_dir,
    )
    .map_err(ApiError::from)
}

/// C188：launch 请求的本地反序列化结构。仅 `profileId` 改为可省略/null-tolerant；
/// 其余字段沿用实例启动请求的既有字段约定。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInstanceInput {
    pub agent: AgentKind,
    #[serde(default, deserialize_with = "deserialize_optional_profile_id")]
    pub profile_id: String,
    pub name: String,
    pub cwd: String,
    #[serde(default = "default_full_access")]
    pub full_access: bool,
    pub extra_args: Option<Vec<String>>,
    pub initial_prompt: Option<String>,
    /// 阶段 134 S4：本次启动临时指定的模型（不写配置文件）。
    #[serde(default)]
    pub model: Option<String>,
    /// 阶段 134 S4：本次启动临时指定的思考强度（不写配置文件）。
    #[serde(default)]
    pub effort: Option<String>,
}

/// 阶段 134 S4（C536）：在 `instances.rs` 内薄包装 `InstanceView`（不动封箱的 `models.rs`），
/// 携带被当前引擎忽略的临时字段提示（空则省略，向前兼容所有既有客户端）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchInstanceResponse {
    #[serde(flatten)]
    pub instance: InstanceView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
}

impl std::ops::Deref for LaunchInstanceResponse {
    type Target = InstanceView;
    fn deref(&self) -> &Self::Target {
        &self.instance
    }
}

pub(super) fn default_full_access() -> bool {
    true
}

pub(super) fn deserialize_optional_profile_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// C188/T140：四家（pi/omp/opencode/copilot）空 profileId 原生环境直启。
/// 不查 profiles 表、不建隔离目录、不写任何宿主配置、不注入 API key；
/// 与多开共用宿主默认剥环境变量链路，返回同一 `InstanceView`。
pub(super) fn native_host_profile_name(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Pi => "Pi (Host)",
        AgentKind::Omp => "OMP (Host)",
        AgentKind::Opencode => "OpenCode (Host)",
        AgentKind::Copilot => "Copilot (Host)",
        _ => "",
    }
}

pub(super) async fn launch_native_host_instance(
    state: AppState,
    req: LaunchInstanceInput,
    instance_name: String,
    cwd_path: PathBuf,
) -> Result<(StatusCode, Json<LaunchInstanceResponse>), ApiError> {
    let host_profile_name = native_host_profile_name(req.agent).to_string();

    let user_extra_args = req.extra_args.unwrap_or_default();
    let engine_table =
        crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)
            .unwrap_or_else(|_| crate::engines::load_default());
    let (launch_me_args, ignored) = engine_table.translate_launch_model_effort(
        req.agent,
        req.model.as_deref(),
        req.effort.as_deref(),
        &user_extra_args,
    );
    let mut combined_extra = launch_me_args;
    combined_extra.extend(user_extra_args.iter().cloned());
    let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
        &state.config,
        req.agent,
        crate::sessions::build_launch_argv_from_config(
            &state.config,
            req.agent,
            req.full_access,
            &combined_extra,
        )?,
    );
    // 092 S8 panel 路径：邮局通道注入（argv / env / files）统一由 engines.mjs 组装。
    let mut host_env: Vec<(String, String)> = Vec::new();
    apply_panel_mail_inject_to_launch_env_list(
        &state.config,
        req.agent,
        &instance_name,
        &cwd_path,
        &mut argv,
        &mut host_env,
    ).await;
    let cmd = build_host_default_shell_cmd_with_env(
        &state.config.user_home,
        &cwd_path,
        &host_env,
        &argv,
    );
    let cd_prefix = format!("cd {} && ", shell_quote(&cwd_path.display().to_string()));
    let exec_cmd = if let Some(rest) = cmd.strip_prefix(&cd_prefix) {
        format!("{cd_prefix}exec {rest}")
    } else {
        cmd
    };
    // C810/S5（M5）：`/bin/bash -lc` 会加载 `/etc/profile`，其中的 PATH 重置
    // 会冲掉非标准目录（如 `~/.local/bin`、nvm 等），导致目标 CLI 报 127。
    // 在命令自身开头把当前进程有效 PATH（及解析到的可执行文件父目录）安全
    // 前置回 `$PATH`，保证 profile 执行后仍能找到目标 CLI。
    let path_prefix = native_login_shell_path_prefix(&argv, &cwd_path);
    let exec_cmd = if path_prefix.is_empty() {
        exec_cmd
    } else {
        format!("{path_prefix}{exec_cmd}")
    };
    // T140/C656 #3：四家原生启动前条件剥离面板副本路径变量（共用
    // STRIP_ENV_KEYS 一字不改，用户自设在 data_dir 之外的值保留）。
    let exec_cmd = prepend_native_conditional_strip(exec_cmd, req.agent, &state.config.data_dir);

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert(
        "agent_panel.profile_name".to_string(),
        host_profile_name.clone(),
    );

    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec![
                "/bin/bash".to_string(),
                "-lc".to_string(),
                exec_cmd,
            ],
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    // 复用既有 fast-exit 检查；宿主直启没有隔离目录需要回收。
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &term.address, false).await;
        let _ = state.db.delete_instance(&instance_name);
        return Err(ApiError::bad_request(append_cleanup_failure_note(
            format_fast_exit_error(req.agent, &details, screen_text.as_deref()),
            &term.address,
            cleanup_failed,
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        spawn_deferred_initial_prompt(
            state.herdr.clone(),
            term.address.clone(),
            req.agent,
            prompt.to_string(),
        );
    }

    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: String::new(),
        profile_name: host_profile_name,
        cwd: cwd_path.display().to_string(),
        profile_dir: String::new(),
        extra_args: user_extra_args,
        created_at: Utc::now().to_rfc3339(),
    };
    if let Err(err) = state
        .db
        .upsert_instance_with_launch_override(&record, None, None)
    {
        return Err(cleanup_new_terminal_and_format_db_error(
            &state.herdr,
            &term.address,
            "保存实例记录失败",
            &err,
        )
        .await);
    }

    let view = build_instance_view(&term, Some(&record), Some(&state.db));
    Ok((
        StatusCode::CREATED,
        Json(LaunchInstanceResponse {
            instance: view,
            ignored,
        }),
    ))
}

pub async fn launch_instance(
    State(state): State<AppState>,
    Json(req): Json<LaunchInstanceInput>,
) -> Result<(StatusCode, Json<LaunchInstanceResponse>), ApiError> {
    let instance_name =
        sanitize_instance_name(&req.name).map_err(|e| ApiError::bad_request(e.to_string()))?;

    let cwd_trimmed = req.cwd.trim();
    if cwd_trimmed.is_empty() {
        return Err(ApiError::bad_request("工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(cwd_trimmed);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    // T140 跨轨契约：四家名单内 agent 一律原生环境启动——带非空 profileId
    // 直接 400 `isolated_launch_unsupported`（绝不查卡/建副本）；空 profileId
    // 走四家共用原生直启。其余 agent 保持原有“必须绑定 profile”行为。
    if NATIVE_HOST_ONLY_AGENTS.contains(&req.agent) {
        if !req.profile_id.trim().is_empty() {
            return Err(ApiError::bad_request_with_code(
                "isolated_launch_unsupported",
                "该 agent 直接使用原生环境，不按账户启动",
            ));
        }
        return launch_native_host_instance(state, req, instance_name, cwd_path).await;
    }
    if req.profile_id.trim().is_empty() {
        return Err(ApiError::bad_request("profileId 不能为空"));
    }

    let row = state
        .db
        .get_profile(&req.profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {} not found", req.profile_id)))?;

    if row.summary.agent != req.agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与请求的 agent {} 不匹配",
            row.summary.name, row.summary.agent, req.agent
        )));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(req.agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            req.agent,
            &payload,
            &state.config.user_home,
        );
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }
    let host_default_target =
        profile_host_default_target(req.agent, &payload, &state.config.user_home)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let is_host_default = matches!(host_default_target, Some((_, true)));

    let is_shared_api_replica = !is_host_default
        && is_api_environment_eligible_profile(req.agent, row.summary.auth_kind, &row.summary.tags);
    let instance_dir = if is_shared_api_replica {
        state.config.agent_api_shared_dir(req.agent)
    } else {
        state.config.instances_dir().join(&instance_name)
    };
    // Stage 166 (M1-2): Claude/Codex 非 test-full-copy API 卡复用共享 `account-api/`，
    // 支持多终端并发启动，不创建 `instances/<name>/`、不走单目录占用门禁。
    if !is_host_default
        && !is_shared_api_replica
        && matches!(req.agent, AgentKind::Claude | AgentKind::Codex)
        && row.summary.auth_kind == AuthKind::ApiKey
    {
        // test-full-copy ApiKey 卡仍走单实例目录与占用门禁。
        guard_instance_dir_not_in_use_by_cli(&state, req.agent, &instance_dir).await?;
    }
    let dir_existed_before = if is_shared_api_replica {
        true
    } else {
        instance_dir.exists()
    };
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影——运行配置里
    // 清掉的参数（主模型 / 子代理槽位 / Codex 思考档位 / Compact 窗口）不会从旧
    // encrypted_payload 复活进隔离目录。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                req.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }

    let user_extra_args = req.extra_args.unwrap_or_default();
    let engine_table =
        crate::engines::load_for_paths(&state.config.data_dir, &state.config.user_home)
            .unwrap_or_else(|_| crate::engines::load_default());
    let (launch_me_args, ignored) = if req.agent == AgentKind::Antigravity {
        if has_agy_model_override(&user_extra_args) && req.model.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
            (Vec::new(), vec!["model:overridden".to_string()])
        } else {
            (agy_settings_args_from_model_effort_with_cache(req.model.as_deref(), req.effort.as_deref(), row.summary.cached_models.as_deref()), Vec::new())
        }
    } else {
        engine_table.translate_launch_model_effort(req.agent, req.model.as_deref(), req.effort.as_deref(), &user_extra_args)
    };
    let mut override_args = launch_me_args.clone();
    override_args.extend(user_extra_args.iter().cloned());

    let mut env_map = if is_shared_api_replica {
        // Stage 166 (M1-2): 同步共享 `account-api/` 副本，不创建 `instances/<name>/`。
        let shared_dir = crate::api::profiles::sync_shared_api_replica_for_row(&state, &row).await?;
        build_shared_api_launch_env(req.agent, &shared_dir, &payload)
    } else if is_host_default && req.agent == AgentKind::Antigravity {
        // I-137: host-default agy launch does not create an unused isolated dir.
        let mut env = crate::providers::antigravity::build_account_env(&state.config.user_home, true);
        for (k, v) in &payload.extra_env {
            let kt = k.trim();
            if !kt.is_empty() && kt != crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV {
                env.insert(kt.to_string(), v.clone());
            }
        }
        env
    } else {
        ensure_api_snapshot_skeleton(&state, req.agent, &row, &payload, &instance_dir)?;
        provider.prepare_isolated_dir_with_options(
            &instance_dir,
            &state.config.user_home,
            &payload,
            isolated_dir_options_for_profile(&row),
        )?
    };

    let mut launch_extra_args = Vec::new();
    if is_shared_api_replica {
        // Stage 166 (M1-2): runtime_settings 已由 sync_shared_api_replica_for_row 写入 account-api/。
    } else if is_host_default {
        // I-137: never create an unused isolated dir or overwrite host ~/.codex / ~/.claude
        // config files; apply runtime settings cleanly via CLI flags / process env.
        if let Some(settings) = runtime_settings.as_ref() {
            launch_extra_args = build_host_default_runtime_cli_flags(
                &state,
                req.agent,
                &row.summary.id,
                row.summary.cached_models.as_deref(),
                settings,
                &override_args,
                &mut env_map,
            );
        }
    } else {
        inject_instance_marker(&mut env_map, &instance_dir);
        // Layer this profile's own non-secret runtime settings on top of the
        // freshly prepared isolated dir (pure-config channel: never touches
        // credential files).
        if let Some(mut settings) = runtime_settings {
            if req.agent == AgentKind::Antigravity {
                if let Some(ref m) = settings.default_model {
                    if !crate::api::profiles::is_agy_model_valid_in_cache(
                        Some(&state.config.data_dir),
                        &row.summary.id,
                        row.summary.cached_models.as_deref(),
                        m,
                    ) {
                        settings.default_model = None;
                        settings.default_thinking_level = None;
                    }
                }
            }
            let ctx = crate::api::profiles::runtime_apply_context(req.agent, &payload);
            provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
        }
    }
    launch_extra_args.extend(launch_me_args);
    launch_extra_args.extend(user_extra_args.iter().cloned());
    inject_pane_launch_env(&state.config, req.agent, &mut env_map);

    let mut argv = crate::sessions::wrap_pane_launch_argv_from_config(
        &state.config,
        req.agent,
        crate::sessions::build_launch_argv_from_config(
            &state.config,
            req.agent,
            req.full_access,
            &launch_extra_args,
        )?,
    );
    // 092 S8 panel 路径：宿主默认与隔离实例两种形态都合入邮局注入
    // （argv 直传 run_terminal；env_map 作为 RunTerminalParams.env；files 落到 cwd）。
    let mail_inject = apply_panel_mail_inject_to_launch(
        &state.config, req.agent, &instance_name, &cwd_path, &mut argv, &mut env_map,
    ).await;
    let agy_post_ready_prompt = extract_agy_post_ready_prompt(req.agent, mail_inject.as_ref());

    // 阶段 137 S2（#4）：claude/codex ApiKey 新建会话与 resume 一样落
    // `run-session.sh`（0600，key 只进文件不进 argv/日志）并经 shell wrapper
    // 启动，保证 revive/rotate 重跑原脚本保留原快照、不退回原生账号。
    let argv = if !is_host_default
        && !is_shared_api_replica
        && matches!(req.agent, AgentKind::Claude | AgentKind::Codex)
        && row.summary.auth_kind == AuthKind::ApiKey
    {
        let script_path = write_launch_script(&instance_dir, &cwd_path, &env_map, &argv)?;
        build_shell_wrapper_argv(&script_path)
    } else {
        argv
    };

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    if !is_host_default {
        labels.insert(
            "agent_panel.instance_dir".to_string(),
            instance_dir.display().to_string(),
        );
    }
    // B5-06: agy launches always persist their account home label so a later
    // restart can restore the exact same account.
    let agy_home_value = agy_home_label_value(req.agent, &host_default_target, &env_map);
    sync_antigravity_preserved_home_label(req.agent, agy_home_value.as_deref(), &mut labels);

    let term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: env_to_btree(env_map),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await
    {
        Ok(t) => t,
        Err(err) => {
            if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
                let _ = std::fs::remove_dir_all(&instance_dir);
            }
            return Err(err.into());
        }
    };

    // I-137: briefly check post-launch status to catch immediate crashes / bad CLI flags
    // while gracefully tolerating mocked or unavailable `terminal.get` in unit tests.
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &term.address, false).await;
        let _ = state.db.delete_instance(&instance_name);
        if !is_host_default && !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
            let _ = std::fs::remove_dir_all(&instance_dir);
        }
        return Err(ApiError::bad_request(append_cleanup_failure_note(
            format_fast_exit_error(req.agent, &details, screen_text.as_deref()),
            &term.address,
            cleanup_failed,
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        spawn_deferred_initial_prompt(
            state.herdr.clone(),
            term.address.clone(),
            req.agent,
            prompt.to_string(),
        );
    }
    spawn_agy_post_ready_prompt(state.herdr.clone(), term.address.clone(), agy_post_ready_prompt);

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: if is_host_default {
            String::new()
        } else {
            instance_dir.display().to_string()
        },
        extra_args: user_extra_args,
        created_at,
    };
    // I-310 + C651 #2：只持久化新建时真正生效的模型/等级；被 extra_args 覆盖
    // （`*:overridden`）或被平台忽略（`*:unsupported` 等）的字段一律存 NULL，
    // 绝不让已忽略的字段在后续重启中复活。
    let model_ignored = ignored.iter().any(|s| s.starts_with("model:"));
    let effort_ignored = ignored.iter().any(|s| s.starts_with("effort:"));
    // I-403：字段被 extraArgs 覆盖（*:overridden）或未给字段时，从 extraArgs
    // 提取实际生效的模型/档位补存，保证重启/换号续接不丢档。
    let (extra_model, extra_effort) = extract_model_effort_from_extra_args(&record.extra_args);
    let effective_launch_model: Option<String> = if model_ignored {
        extra_model
    } else {
        req.model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(extra_model)
    };
    let effective_launch_effort: Option<String> = if effort_ignored {
        extra_effort
    } else {
        req.effort
            .as_deref()
            .map(str::trim)
            .filter(|s| {
                !s.is_empty() && !matches!(s.to_ascii_lowercase().as_str(), "auto" | "default")
            })
            .map(str::to_string)
            .or(extra_effort)
    };
    if let Err(err) = state.db.upsert_instance_with_launch_override(
        &record,
        effective_launch_model.as_deref(),
        effective_launch_effort.as_deref(),
    ) {
        return Err(cleanup_new_terminal_and_format_db_error(
            &state.herdr,
            &term.address,
            "保存新建实例记录失败",
            &err,
        )
        .await);
    }

    let view = build_instance_view(&term, Some(&record), Some(&state.db));
    Ok((
        StatusCode::CREATED,
        Json(LaunchInstanceResponse {
            instance: view,
            ignored,
        }),
    ))
}

/// I-403（C941）：新建时调用方把模型/档位写进 `extraArgs`（如 `--effort low`、
/// `--settings {"effortLevel":"low"}`）而非 model/effort 字段时，translate 会记
/// `*:overridden` 且两列存 NULL、重启续接丢档。此处从 extraArgs 只读提取实际
/// 生效的模型/档位值补存两列（来源仍只限本实例的 launch 记录范围）。
pub(super) fn extract_model_effort_from_extra_args(
    args: &[String],
) -> (Option<String>, Option<String>) {
    let mut model: Option<String> = None;
    let mut effort: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].trim();
        let take_next = |i: &mut usize| -> Option<String> {
            if *i + 1 < args.len() {
                *i += 1;
                Some(args[*i].clone())
            } else {
                None
            }
        };
        if a == "--model" || a == "-m" {
            if let Some(v) = take_next(&mut i) {
                model = Some(v);
            }
        } else if let Some(v) = a.strip_prefix("--model=").or_else(|| a.strip_prefix("-m=")) {
            model = Some(v.to_string());
        } else if a == "-c" {
            if let Some(v) = take_next(&mut i) {
                if let Some(eq) = v.find("model_reasoning_effort=") {
                    effort = Some(v[eq + "model_reasoning_effort=".len()..].to_string());
                }
            }
        } else if a == "--effort" {
            if let Some(v) = take_next(&mut i) {
                effort = Some(v);
            }
        } else if let Some(v) = a.strip_prefix("--effort=") {
            effort = Some(v.to_string());
        } else if a == "--settings" {
            if let Some(raw) = take_next(&mut i) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if effort.is_none() {
                        // I-403（C943）：--settings 内嵌 env.CLAUDE_CODE_EFFORT_LEVEL 优先于顶层 effortLevel。
                        let from_env = val
                            .get("env")
                            .and_then(|e| e.get("CLAUDE_CODE_EFFORT_LEVEL"))
                            .and_then(|x| x.as_str());
                        let from_top = val.get("effortLevel").and_then(|x| x.as_str());
                        if let Some(e) = from_env.or(from_top) {
                            effort = Some(e.to_string());
                        }
                    }
                    if model.is_none() {
                        if let Some(m) = val.get("model").and_then(|x| x.as_str()) {
                            model = Some(m.to_string());
                        }
                    }
                }
            }
        } else if let Some(raw) = a.strip_prefix("--settings=") {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
                if effort.is_none() {
                    let from_env = val
                        .get("env")
                        .and_then(|e| e.get("CLAUDE_CODE_EFFORT_LEVEL"))
                        .and_then(|x| x.as_str());
                    let from_top = val.get("effortLevel").and_then(|x| x.as_str());
                    if let Some(e) = from_env.or(from_top) {
                        effort = Some(e.to_string());
                    }
                }
                if model.is_none() {
                    if let Some(m) = val.get("model").and_then(|x| x.as_str()) {
                        model = Some(m.to_string());
                    }
                }
            }
        }
        i += 1;
    }
    let clean = |v: Option<String>| {
        v.and_then(|s| {
            let s = s.trim().to_string();
            if s.is_empty() || matches!(s.to_ascii_lowercase().as_str(), "auto" | "default") {
                None
            } else {
                Some(s)
            }
        })
    };
    (clean(model), clean(effort))
}

pub(super) fn build_zero_copy_account_roots(state: &AppState) -> Vec<crate::sessions::ZeroCopyAccountRoot> {
    let mut roots = Vec::new();
    let summaries = match state.db.list_profiles(None) {
        Ok(list) => list,
        Err(_) => return roots,
    };
    let user_home = &state.config.user_home;
    for summary in summaries {
        if summary.auth_kind != AuthKind::OAuth
            || !crate::account_dirs::ZERO_COPY_AGENTS.contains(&summary.agent)
        {
            continue;
        }
        let resolved_from_payload = state
            .db
            .get_profile(&summary.id)
            .ok()
            .flatten()
            .and_then(|row| decrypt_row_payload(state, &row).ok())
            .and_then(|payload| {
                crate::account_dirs::resolve_account_dir(summary.agent, &payload, user_home)
            })
            .and_then(|res| res.ok());

        if let Some((account_dir, is_host_default)) = resolved_from_payload {
            roots.push(crate::sessions::ZeroCopyAccountRoot {
                agent: summary.agent,
                account_dir,
                is_host_default,
                profile_name: summary.name,
                profile_id: Some(summary.id.clone()),
            });
        } else if crate::api::system::is_builtin_host_profile_id(&summary.id) {
            let host_dir = if summary.agent == AgentKind::Antigravity {
                user_home.clone()
            } else if let Some(manifest) = crate::account_dirs::builtin_manifest(summary.agent) {
                user_home.join(&manifest.host_dir_rel)
            } else {
                continue;
            };
            roots.push(crate::sessions::ZeroCopyAccountRoot {
                agent: summary.agent,
                account_dir: host_dir,
                is_host_default: true,
                profile_name: summary.name,
                profile_id: Some(summary.id.clone()),
            });
        }
    }
    roots
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(super) fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn write_launch_script(
    instance_dir: &FsPath,
    cwd: &FsPath,
    env_map: &HashMap<String, String>,
    argv: &[String],
) -> Result<PathBuf> {
    if argv.is_empty() {
        bail!("launch command argv cannot be empty");
    }
    std::fs::create_dir_all(instance_dir)?;

    let mut lines = Vec::with_capacity(env_map.len() + 4);
    lines.push("#!/usr/bin/env bash".to_string());
    // B5-06: the launch-script `unset` header and the host-default shell
    // command's `env -u` list share the single STRIP_ENV_KEYS table so the
    // two can never drift apart.
    lines.push(format!("unset {}", STRIP_ENV_KEYS.join(" ")));

    let mut keys: Vec<&String> = env_map.keys().filter(|k| is_valid_env_key(k)).collect();
    keys.sort();

    for key in keys {
        let value = &env_map[key];
        if value.is_empty() {
            lines.push(format!("unset {key}"));
        } else {
            lines.push(format!("export {key}={}", shell_quote(value)));
        }
    }

    lines.push(format!(
        "cd {} || exit 1",
        shell_quote(&cwd.display().to_string())
    ));
    let cmd_line = argv
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!("exec {cmd_line}"));

    let mut script = lines.join("\n");
    script.push('\n');

    let script_path = instance_dir.join("run-session.sh");
    crate::backup::atomic_write_file(&script_path, script.as_bytes(), true)?;
    Ok(script_path)
}

pub(super) fn build_shell_wrapper_argv(script_path: &FsPath) -> Vec<String> {
    vec![
        "/bin/bash".to_string(),
        "-c".to_string(),
        format!(
            "bash {}; exec /bin/bash",
            shell_quote(&script_path.display().to_string())
        ),
    ]
}

#[allow(dead_code)]
pub(crate) fn build_host_default_shell_cmd(
    user_home: &FsPath,
    cwd: &FsPath,
    argv: &[String],
) -> String {
    build_host_default_shell_cmd_with_env(user_home, cwd, &[], argv)
}

/// Single source of truth for env keys stripped from inherited environments:
/// used by `write_launch_script` (`unset …`) and by the host-default shell
/// command builders (`env -u …`). Covers every agent's account-dir vars,
/// API keys, shim bypasses and the agy file-token/disable-update switches.
pub(super) const STRIP_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "OPENAI_API_KEY",
    "XAI_API_KEY",
    "GEMINI_API_KEY",
    "GEMINI_API_BASE_URL",
    "GOOGLE_GEMINI_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GROK_HOME",
    "GEMINI_CLI_HOME",
    "ANTIGRAVITY_CONFIG_DIR",
    "ZCODE_DATA_BASE_DIR",
    "ZCODE_HOME",
    "ZCODE_CREDENTIALS_FILE",
    "ZCODE_CREDENTIAL_SECRET_FILE",
    "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "DBUS_SESSION_BUS_ADDRESS",
    // I-077：补剥漏掉的隔离环境变量（Pi/OMP/Kimi/Agy/面板托管标记/第三方卡）
    "PI_CODING_AGENT_DIR",
    "OMP_AGENT_DIR",
    "OMP_CODING_AGENT_DIR",
    "KIMI_CODE_HOME",
    "AGENT_PANEL_INSTANCE_DIR",
    "AGY_SHIM_BYPASS",
    // D-017：四平台薄 shim 逃生阀，宿主默认壳必须同步剥除
    "CLAUDE_SHIM_BYPASS",
    "CODEX_SHIM_BYPASS",
    "KIMI_SHIM_BYPASS",
    "GROK_SHIM_BYPASS",
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    // I-188：宿主默认 agy 不得继承隔离态禁更新开关
    "AGY_CLI_DISABLE_AUTO_UPDATE",
    "KIMI_API_KEY",
    "DEEPSEEK_API_KEY",
    "OPENAI_BASE_URL",
];

/// T140/C656 #3：仅四家原生启动/续接命令条件剥离的 6 个路径变量。
/// 共用 `STRIP_ENV_KEYS` 一字不改（其他 agent 启动脚本逐字节不变）；
/// 凭据类（`OPENCODE_CONFIG_CONTENT`、`GITHUB_TOKEN`、`GH_TOKEN`、`COPILOT_*`
/// 凭据）一律不在此列、绝不剥。
pub(crate) const NATIVE_CONDITIONAL_STRIP_KEYS: &[&str] = &[
    "PI_CONFIG_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
    "OMP_CONFIG_DIR",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_DIR",
    "COPILOT_HOME",
];

/// 面板数据目录规范化：去掉尾斜杠（`/` 本身保留）。
pub(super) fn normalize_data_dir_for_match(data_dir: &FsPath) -> String {
    let raw = data_dir.display().to_string();
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// C656 #3 条件谓词：值精确等于（去尾斜杠后的）面板数据目录，或位于其下
/// （`<data_dir>/*`，含值自带尾斜杠的精确目录形）时才命中。同前缀兄弟目录
/// （如 `<data_dir>-evil`）不命中。此谓词与 shell 端 case 前缀同语义，
/// 供单测独立核对边界（shell 端无法在 Rust 侧读取子进程运行时环境值）。
#[allow(dead_code)]
pub(super) fn env_value_inside_data_dir(value: &str, data_dir: &FsPath) -> bool {
    let norm = normalize_data_dir_for_match(data_dir);
    if norm == "/" {
        return value.starts_with('/');
    }
    value == norm || value.strip_prefix(&format!("{norm}/")).is_some()
}

/// 四家原生命令前的条件剥离前缀：逐键 `case "$KEY" in '<data_dir>'|'<data_dir>'/*)
/// unset KEY;; esac; `——仅当运行时值落在面板数据目录内才 unset，用户在
/// 面板数据目录之外自设的值（如自己机器上的 pi 配置目录）原样保留。
pub(super) fn native_conditional_strip_prefix(data_dir: &FsPath) -> String {
    let norm = normalize_data_dir_for_match(data_dir);
    let mut out = String::new();
    for key in NATIVE_CONDITIONAL_STRIP_KEYS {
        if norm == "/" {
            out.push_str(&format!("case \"${key}\" in '/'|'/'*) unset {key};; esac; "));
        } else {
            out.push_str(&format!(
                "case \"${key}\" in {}|{}/*) unset {key};; esac; ",
                shell_quote(&norm),
                shell_quote(&norm)
            ));
        }
    }
    out
}

/// 仅对四家名单内 agent 在启动/原生恢复/重启命令前追加条件剥离；其他 agent
/// 命令逐字节不变（此函数原样返回入参命令）。
pub(super) fn prepend_native_conditional_strip(
    cmd: String,
    agent: AgentKind,
    data_dir: &FsPath,
) -> String {
    if !NATIVE_HOST_ONLY_AGENTS.contains(&agent) {
        return cmd;
    }
    format!("{}{}", native_conditional_strip_prefix(data_dir), cmd)
}

/// C810/S5（M5）：只读解析目标可执行文件在显式 `PATH` 中的绝对路径并返回其
/// 父目录（不修改进程环境，便于单测注入临时 PATH）。已是带路径分隔符的
/// 相对/绝对路径时直接取父目录；裸名用 `which::which_in` 在给定 PATH 中查找。
pub(super) fn resolve_executable_parent_in_path(
    binary: &str,
    path_value: &str,
    cwd: &FsPath,
) -> Option<PathBuf> {
    let binary = binary.trim();
    if binary.is_empty() {
        return None;
    }
    if binary.contains('/') {
        return PathBuf::from(binary)
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(FsPath::to_path_buf);
    }
    which::which_in(binary, Some(path_value.to_string()), cwd)
        .ok()
        .and_then(|found| found.parent().map(FsPath::to_path_buf))
}

/// C810/S5（M5）：构造登录 shell 启动命令开头的 PATH 恢复片段。`/bin/bash -lc`
/// 会先执行 `/etc/profile` 重置 PATH，仅靠继承环境里的非标准目录会丢失；
/// 把解析到的可执行文件父目录与当前进程有效 PATH 安全前置回 `$PATH`
///（单引号转义，无命令注入面），再拼上 profile 后的 `$PATH` 兜底。
pub(super) fn login_shell_path_prefix(
    path_value: &str,
    executable_parent: Option<&FsPath>,
) -> String {
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut push_unique = |value: PathBuf| {
        if value.as_os_str().is_empty() {
            return;
        }
        if !entries.iter().any(|existing| existing == &value) {
            entries.push(value);
        }
    };
    if let Some(parent) = executable_parent {
        push_unique(parent.to_path_buf());
    }
    for dir in std::env::split_paths(path_value) {
        push_unique(dir);
    }
    if entries.is_empty() {
        return String::new();
    }
    let Ok(joined) = std::env::join_paths(&entries) else {
        return String::new();
    };
    let joined = joined.to_string_lossy().to_string();
    format!("export PATH={}:\"$PATH\"; ", shell_quote(&joined))
}

/// C810/S5（M5）：目标 CLI 在 profile 执行后若已可解析（例如用户
/// `.bash_profile`/`.profile` 自行补回目录）则保持其既有 PATH 优先级；
/// 仅当 `command -v` 找不到目标 CLI（典型 127 场景）时才前置恢复路径，
/// 避免无条件覆盖用户/登录 profile 显式配置的 PATH 顺序。
pub(super) fn conditional_login_shell_path_prefix(
    binary: &str,
    path_value: &str,
    executable_parent: Option<&FsPath>,
) -> String {
    let assignment = login_shell_path_prefix(path_value, executable_parent);
    if assignment.is_empty() {
        return String::new();
    }
    let binary = binary.trim();
    if binary.is_empty() {
        return assignment;
    }
    format!(
        "if ! command -v {} >/dev/null 2>&1; then {assignment}fi; ",
        shell_quote(binary)
    )
}

/// C810/S5（M5）：原生直启路径的组合 helper——用当前进程有效 PATH 解析
/// `argv[0]` 所在目录并生成条件 PATH 恢复前缀；与启动命令的
/// `env -u STRIP_ENV_KEYS` 剥离链相互独立、互不覆盖。
pub(super) fn native_login_shell_path_prefix(argv: &[String], cwd: &FsPath) -> String {
    let effective_path = std::env::var("PATH").unwrap_or_default();
    let binary = argv.first().map(String::as_str).unwrap_or("");
    let resolved_parent = resolve_executable_parent_in_path(binary, &effective_path, cwd);
    conditional_login_shell_path_prefix(binary, &effective_path, resolved_parent.as_deref())
}

pub(crate) fn build_host_default_shell_cmd_with_env(
    user_home: &FsPath,
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(
        STRIP_ENV_KEYS.len() * 2 + extra_env.len() * 2 + argv.len() + 2,
    );
    parts.push("env".to_string());
    for key in STRIP_ENV_KEYS {
        parts.push("-u".to_string());
        parts.push((*key).to_string());
    }
    // GNU env 只在首个 NAME=VALUE 之前识别 `-u`；空值 extra_env 必须与
    // STRIP_ENV_KEYS 一起前置，否则会被当成要执行的命令（127）。
    let mut assignments: Vec<(&str, &str)> = Vec::new();
    for (key, value) in extra_env {
        if !is_valid_env_key(key) {
            continue;
        }
        if value.is_empty() {
            parts.push("-u".to_string());
            parts.push(key.clone());
        } else {
            assignments.push((key.as_str(), value.as_str()));
        }
    }
    parts.push(format!(
        "HOME={}",
        shell_quote(&user_home.display().to_string())
    ));
    for (key, value) in assignments {
        parts.push(format!("{key}={}", shell_quote(value)));
    }
    for arg in argv {
        parts.push(shell_quote(arg));
    }
    format!(
        "cd {} && {}",
        shell_quote(&cwd.display().to_string()),
        parts.join(" ")
    )
}

pub(super) fn build_host_default_shell_cmd_with_env_inner(
    user_home: &FsPath,
    home_override: Option<&FsPath>,
    skip_strip_keys: &[&str],
    raw_env_keys: &[&str],
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(
        STRIP_ENV_KEYS.len() * 2 + extra_env.len() * 2 + argv.len() + 2,
    );
    parts.push("env".to_string());
    for key in STRIP_ENV_KEYS {
        if skip_strip_keys.contains(key) {
            continue;
        }
        parts.push("-u".to_string());
        parts.push((*key).to_string());
    }
    // GNU env 只在首个 NAME=VALUE 之前识别 `-u`；空值 extra_env 必须与
    // STRIP_ENV_KEYS 一起前置，否则会被当成要执行的命令（127）。
    let mut assignments: Vec<(&str, &str)> = Vec::new();
    for (key, value) in extra_env {
        if !is_valid_env_key(key) {
            continue;
        }
        // 重启保号分支由 home_override 统一输出唯一 HOME，忽略 extra_env 中的 HOME。
        if home_override.is_some() && key == "HOME" {
            continue;
        }
        if value.is_empty() {
            parts.push("-u".to_string());
            parts.push(key.clone());
        } else {
            assignments.push((key.as_str(), value.as_str()));
        }
    }
    parts.push(format!(
        "HOME={}",
        shell_quote(&home_override.unwrap_or(user_home).display().to_string())
    ));
    for (key, value) in assignments {
        if key == "DBUS_SESSION_BUS_ADDRESS" {
            // B5-06: always double-quote the bus address so empty/spacey
            // values can never produce an illegal shell statement.
            parts.push(format!("{key}={}", shell_double_quote(value)));
        } else if raw_env_keys.contains(&key) {
            parts.push(format!("{key}={value}"));
        } else {
            parts.push(format!("{key}={}", shell_quote(value)));
        }
    }
    for arg in argv {
        parts.push(shell_quote(arg));
    }
    format!(
        "cd {} && {}",
        shell_quote(&cwd.display().to_string()),
        parts.join(" ")
    )
}

/// I-234：宿主默认重启/恢复命令统一入口（不改 `build_host_default_shell_cmd_with_env`
/// 本体，保持其静态锚点零变化）。仅当 `agent == AgentKind::Antigravity` 且宿主机存在
/// `antigravity-oauth-token` 时跳过剥除并显式注入 `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`；
/// 其余情形与 `build_host_default_shell_cmd_with_env` 逐字一致。
pub(super) fn build_host_default_shell_cmd_for_agent(
    user_home: &FsPath,
    agent: AgentKind,
    cwd: &FsPath,
    extra_env: &[(String, String)],
    argv: &[String],
) -> String {
    if agent == AgentKind::Antigravity
        && crate::providers::antigravity::has_host_file_token(user_home)
    {
        let mut effective_env: Vec<(String, String)> = extra_env
            .iter()
            .filter(|(k, _)| k != "AGY_CLI_FORCE_FILE_TOKEN_STORAGE")
            .cloned()
            .collect();
        effective_env.push((
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_string(),
            "1".to_string(),
        ));
        return build_host_default_shell_cmd_with_env_inner(
            user_home,
            None,
            &["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"],
            &["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"],
            cwd,
            &effective_env,
            argv,
        );
    }
    build_host_default_shell_cmd_with_env(user_home, cwd, extra_env, argv)
}

/// I-188：无 profile 的宿主默认恢复/重启走 shell 命令路径时，对 Antigravity
/// 显式剥离 ssh 会话变量（空值 extra_env 由 build_host_default_shell_cmd_with_env
/// 统一前置为 `env -u`）。
///
/// 核对结论：herdr `RunTerminalParams.env` 是 BTreeMap 叠加语义（key=value，无 unset
/// 表达），`env_to_btree` 只做容器转换；因此 `launch_instance` 与带 profile 的宿主
/// 默认 resume 直接 `run_terminal` 时无法剥离父进程 SSH_*。为不改变 argv 的 agent
/// 识别，SSH 剥离只落在本 shell 命令路径（restart / 无 profile resume）。
pub(super) fn append_antigravity_host_default_ssh_strip(agent: AgentKind, env: &mut Vec<(String, String)>) {
    if agent != AgentKind::Antigravity {
        return;
    }
    for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
        if !env.iter().any(|(existing, _)| existing == key) {
            env.push((key.to_string(), String::new()));
        }
    }
}

pub(super) async fn find_herdr_space_for_cwd(
    herdr: &HerdrClient,
    cwd: &FsPath,
    user_home: &FsPath,
) -> Option<String> {
    let target_norm = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Ok(terminals) = herdr.list_terminals(true).await {
        for t in terminals {
            if !t.state.eq_ignore_ascii_case("live") {
                continue;
            }
            let Some(space) = t
                .labels
                .get("herdr.space")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if t.cwd.trim().is_empty() {
                continue;
            }
            let t_path = PathBuf::from(t.cwd.trim());
            let t_norm = std::fs::canonicalize(&t_path).unwrap_or(t_path);
            if t_norm == target_norm {
                return Some(space.to_string());
            }
        }
    }
    // I-077 回落：无活终端命中时读总台在管项目记录表（~/.config/codinghub/projects.json，
    // 缺席时回落 legacy ~/.config/multi-cli/projects.json，与 sessions::read_active_project_dirs
    // 同一解析顺序），cwd 命中已登记项目路径则返回其目录名作为 herdr.space，保留项目分栏。
    let project_dirs = crate::sessions::read_active_project_dirs(user_home);
    for proj in project_dirs {
        if target_norm == proj || target_norm.starts_with(&proj) {
            if let Some(name) = proj.file_name() {
                return Some(name.to_string_lossy().to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InitialPromptOutcome {
    Sent,
    SentFallback,
    AbortedFinished,
    AbortedTerminalGone,
    TimedOutBareShell,
}

#[derive(Debug, Clone, Copy)]
struct InitialPromptTiming {
    poll_interval: std::time::Duration,
    max_wait: std::time::Duration,
    settle_status: std::time::Duration,
    settle_no_status: std::time::Duration,
    settle_pi_fallback: std::time::Duration,
}

impl Default for InitialPromptTiming {
    fn default() -> Self {
        Self {
            poll_interval: std::time::Duration::from_millis(250),
            max_wait: std::time::Duration::from_secs(20),
            settle_status: std::time::Duration::from_millis(600),
            settle_no_status: std::time::Duration::from_millis(2500),
            settle_pi_fallback: std::time::Duration::from_secs(6),
        }
    }
}

fn agent_reports_herdr_status(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Claude
            | AgentKind::Codex
            | AgentKind::Kimi
            | AgentKind::Antigravity
            | AgentKind::Opencode
            | AgentKind::Omp
            | AgentKind::Pi
    )
}

fn is_bare_shell_foreground(term: &crate::herdr::HerdrTerminal) -> bool {
    let Some(fg) = term.foreground.as_ref().and_then(serde_json::Value::as_object) else {
        return term.status_app().is_none();
    };
    let name = fg
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fg.get("argv")
                .and_then(serde_json::Value::as_array)
                .and_then(|a| a.first())
                .and_then(serde_json::Value::as_str)
                .and_then(|s| std::path::Path::new(s).file_name())
                .and_then(|s| s.to_str())
        })
        .unwrap_or("");
    let base = name.trim_start_matches('-').to_ascii_lowercase();
    let is_shell = matches!(base.as_str(), "bash" | "sh" | "zsh" | "fish" | "dash" | "");
    if !is_shell {
        return false;
    }
    // Wrapped launch (`bash -c "bash '.../run-session.sh'; exec /bin/bash"`) is not an idle bare shell
    // while `run-session.sh` is executing the agent inside it.
    let argv = fg
        .get("argv")
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let is_wrapper = argv.iter().any(|a| *a == "-c")
        && argv.iter().any(|a| a.contains("run-session.sh"));
    !is_wrapper
}

async fn deliver_initial_prompt_when_ready<FGet, FutGet, FSend, FutSend>(
    agent: AgentKind,
    timing: InitialPromptTiming,
    mut get_details: FGet,
    mut send_prompt: FSend,
) -> InitialPromptOutcome
where
    FGet: FnMut() -> FutGet,
    FutGet: std::future::Future<Output = anyhow::Result<crate::herdr::HerdrTerminalDetails>>,
    FSend: FnMut() -> FutSend,
    FutSend: std::future::Future<Output = anyhow::Result<()>>,
{
    let reports_status = agent_reports_herdr_status(agent);
    let started = std::time::Instant::now();
    let mut non_bare_since: Option<std::time::Instant> = None;
    let mut last_non_bare = false;

    loop {
        match get_details().await {
            Ok(details) => {
                if details.terminal.state.eq_ignore_ascii_case("finished") {
                    return InitialPromptOutcome::AbortedFinished;
                }
                let non_bare = !is_bare_shell_foreground(&details.terminal)
                    || details.terminal.status_app().is_some();
                last_non_bare = non_bare;
                if non_bare {
                    non_bare_since.get_or_insert_with(std::time::Instant::now);
                } else {
                    non_bare_since = None;
                }
                let status_ready = details
                    .terminal
                    .status_word()
                    .as_deref()
                    .is_some_and(|s| {
                        s.eq_ignore_ascii_case("idle") || s.eq_ignore_ascii_case("done")
                    });

                if non_bare && status_ready {
                    if !timing.settle_status.is_zero() {
                        tokio::time::sleep(timing.settle_status).await;
                    }
                    if let Err(err) = send_prompt().await {
                        tracing::warn!(?err, ?agent, "deferred initialPrompt send failed");
                    }
                    return InitialPromptOutcome::Sent;
                }
                if !reports_status
                    && non_bare_since
                        .is_some_and(|since| since.elapsed() >= timing.settle_no_status)
                {
                    if let Err(err) = send_prompt().await {
                        tracing::warn!(?err, ?agent, "deferred initialPrompt send failed");
                    }
                    return InitialPromptOutcome::Sent;
                }
                if agent == AgentKind::Pi
                    && non_bare_since
                        .is_some_and(|since| since.elapsed() >= timing.settle_pi_fallback)
                {
                    if let Err(err) = send_prompt().await {
                        tracing::warn!(?err, ?agent, "deferred initialPrompt fallback send failed");
                    }
                    return InitialPromptOutcome::SentFallback;
                }
            }
            Err(err) => {
                let msg = err.to_string().to_ascii_lowercase();
                if msg.contains("no terminal")
                    || msg.contains("not_found")
                    || msg.contains("not found")
                {
                    return InitialPromptOutcome::AbortedTerminalGone;
                }
            }
        }

        if started.elapsed() >= timing.max_wait {
            if last_non_bare {
                let _ = send_prompt().await;
                return InitialPromptOutcome::SentFallback;
            }
            return InitialPromptOutcome::TimedOutBareShell;
        }
        tokio::time::sleep(timing.poll_interval).await;
    }
}

/// I-356 / C794 / C796: Waits in the background until the launched agent TUI is ready (`idle`/`done`
/// + 600ms settle for status-reporting engines including `pi`, with a 6s non-shell fallback for `pi`
/// without `herdr-web-ui.js`, or 2500ms non-shell settle for non-status engines), then delivers
/// `initialPrompt` (`pi` uses non-resizing bracketed paste + 150ms + `Enter`; others use `send_text`)
/// without blocking HTTP `201`.
fn spawn_deferred_initial_prompt(
    herdr: crate::herdr::HerdrClient,
    addr: String,
    agent: AgentKind,
    prompt: String,
) {
    tokio::spawn(async move {
        let addr_get = addr.clone();
        let herdr_get = herdr.clone();
        let outcome = deliver_initial_prompt_when_ready(
            agent,
            InitialPromptTiming::default(),
            move || {
                let h = herdr_get.clone();
                let a = addr_get.clone();
                async move { h.get_terminal_details(&a).await }
            },
            move || {
                let h = herdr.clone();
                let a = addr.clone();
                let p = prompt.clone();
                async move {
                    if agent == AgentKind::Pi {
                        h.send_paste_and_enter(&a, &p, std::time::Duration::from_millis(150))
                            .await?;
                    } else {
                        let _ = h.send_text(&a, &p).await?;
                    }
                    Ok(())
                }
            },
        )
        .await;
        tracing::debug!(?outcome, ?agent, "deferred initialPrompt delivery finished");
    });
}

#[cfg(test)]
mod initial_prompt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn mk_details(state: &str, fg_name: &str, status: Option<serde_json::Value>) -> crate::herdr::HerdrTerminalDetails {
        crate::herdr::HerdrTerminalDetails {
            terminal: crate::herdr::HerdrTerminal {
                address: "t-test".to_string(),
                name: None,
                labels: Default::default(),
                argv: vec![],
                agent: Some("codex".to_string()),
                cwd: "/tmp".to_string(),
                state: state.to_string(),
                status,
                turn: None,
                created_ms: None,
                pid: Some(1234),
                foreground: Some(serde_json::json!({ "name": fg_name, "argv": [fg_name] })),
            },
            exit_code: None,
            signal: None,
            reason: None,
        }
    }

    #[tokio::test]
    async fn c794_deferred_initial_prompt_waits_for_idle_status_then_sends() {
        let polls = Arc::new(AtomicUsize::new(0));
        let sent = Arc::new(AtomicUsize::new(0));
        let p_c = Arc::clone(&polls);
        let s_c = Arc::clone(&sent);

        let timing = InitialPromptTiming {
            poll_interval: std::time::Duration::from_millis(10),
            max_wait: std::time::Duration::from_secs(2),
            settle_status: std::time::Duration::from_millis(20),
            settle_no_status: std::time::Duration::from_millis(50),
            settle_pi_fallback: std::time::Duration::from_secs(1),
        };
        let outcome = deliver_initial_prompt_when_ready(
            AgentKind::Codex,
            timing,
            move || {
                let n = p_c.fetch_add(1, Ordering::SeqCst);
                let det = match n {
                    0 => mk_details("live", "bash", None),
                    1 => mk_details("live", "codex", Some(serde_json::json!({ "app": "codex", "state": "working" }))),
                    _ => mk_details("live", "codex", Some(serde_json::json!({ "app": "codex", "state": "idle" }))),
                };
                async move { Ok(det) }
            },
            move || {
                s_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;

        assert_eq!(outcome, InitialPromptOutcome::Sent);
        assert_eq!(polls.load(Ordering::SeqCst), 3);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn c794_deferred_initial_prompt_aborts_immediately_on_fast_exit_or_missing_terminal() {
        let sent = Arc::new(AtomicUsize::new(0));
        let s1 = Arc::clone(&sent);
        let timing = InitialPromptTiming {
            poll_interval: std::time::Duration::from_millis(10),
            max_wait: std::time::Duration::from_secs(1),
            settle_status: std::time::Duration::from_millis(10),
            settle_no_status: std::time::Duration::from_millis(20),
            settle_pi_fallback: std::time::Duration::from_millis(200),
        };

        let out_finished = deliver_initial_prompt_when_ready(
            AgentKind::Kimi,
            timing,
            || async { Ok(mk_details("finished", "kimi", None)) },
            move || {
                s1.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert_eq!(out_finished, InitialPromptOutcome::AbortedFinished);
        assert_eq!(sent.load(Ordering::SeqCst), 0);

        let s2 = Arc::clone(&sent);
        let out_gone = deliver_initial_prompt_when_ready(
            AgentKind::Kimi,
            timing,
            || async { Err(anyhow::anyhow!("no terminal found")) },
            move || {
                s2.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert_eq!(out_gone, InitialPromptOutcome::AbortedTerminalGone);
        assert_eq!(sent.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn c796_pi_initial_prompt_uses_fast_idle_path() {
        let polls = Arc::new(AtomicUsize::new(0));
        let sent = Arc::new(AtomicUsize::new(0));
        let p_c = Arc::clone(&polls);
        let s_c = Arc::clone(&sent);

        let timing = InitialPromptTiming {
            poll_interval: std::time::Duration::from_millis(10),
            max_wait: std::time::Duration::from_secs(2),
            settle_status: std::time::Duration::from_millis(15),
            settle_no_status: std::time::Duration::from_millis(50),
            settle_pi_fallback: std::time::Duration::from_secs(1),
        };
        let started = std::time::Instant::now();
        let outcome = deliver_initial_prompt_when_ready(
            AgentKind::Pi,
            timing,
            move || {
                let n = p_c.fetch_add(1, Ordering::SeqCst);
                let det = match n {
                    0 => mk_details("live", "bash", None),
                    1 => mk_details("live", "pi", Some(serde_json::json!({ "app": "pi", "state": "working" }))),
                    _ => mk_details("live", "pi", Some(serde_json::json!({ "app": "pi", "state": "idle" }))),
                };
                async move { Ok(det) }
            },
            move || {
                s_c.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;

        assert_eq!(outcome, InitialPromptOutcome::Sent);
        assert_eq!(polls.load(Ordering::SeqCst), 3);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < std::time::Duration::from_millis(500));
    }

    #[tokio::test]
    async fn c796_pi_initial_prompt_falls_back_without_status_but_ignores_bare_shell() {
        let sent = Arc::new(AtomicUsize::new(0));
        let s1 = Arc::clone(&sent);
        let timing = InitialPromptTiming {
            poll_interval: std::time::Duration::from_millis(10),
            max_wait: std::time::Duration::from_secs(2),
            settle_status: std::time::Duration::from_millis(10),
            settle_no_status: std::time::Duration::from_millis(20),
            settle_pi_fallback: std::time::Duration::from_millis(60),
        };

        let started = std::time::Instant::now();
        let out_fallback = deliver_initial_prompt_when_ready(
            AgentKind::Pi,
            timing,
            || async { Ok(mk_details("live", "pi", None)) },
            move || {
                s1.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert_eq!(out_fallback, InitialPromptOutcome::SentFallback);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < std::time::Duration::from_millis(500));

        // Bare shell must NOT trigger pi fallback and must time out as TimedOutBareShell.
        let s2 = Arc::clone(&sent);
        let bare_timing = InitialPromptTiming {
            poll_interval: std::time::Duration::from_millis(10),
            max_wait: std::time::Duration::from_millis(120),
            settle_status: std::time::Duration::from_millis(10),
            settle_no_status: std::time::Duration::from_millis(20),
            settle_pi_fallback: std::time::Duration::from_millis(40),
        };
        let out_bare = deliver_initial_prompt_when_ready(
            AgentKind::Pi,
            bare_timing,
            || async { Ok(mk_details("live", "bash", None)) },
            move || {
                s2.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        )
        .await;
        assert_eq!(out_bare, InitialPromptOutcome::TimedOutBareShell);
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }
}
