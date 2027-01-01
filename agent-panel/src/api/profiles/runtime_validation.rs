use super::*;


/// D3 (C158): candidate-model aware validation. Candidate models come from the
/// card's current catalog (`enabledModels` + the shared read-only resolution
/// chain); an empty slice keeps the legacy capability-only behavior.
pub(crate) fn validate_runtime_settings_with_models(
    agent: AgentKind,
    capabilities: &AgentRuntimeCapabilities,
    candidate_models: &[RuntimeModelOption],
    settings: &ProfileRuntimeSettings,
) -> Result<(), ApiError> {
    validate_runtime_settings_with_models_and_auth(
        agent,
        capabilities,
        candidate_models,
        settings,
        None,
    )
}


/// Auth-aware variant used by the per-card runtime-settings write path.
/// Clause (阶段 137 S1，任务 5）：Claude 第三方 API 卡（`AuthKind::ApiKey`）
/// 的全局默认思考等级允许 `max`（写入走既有 `CLAUDE_CODE_EFFORT_LEVEL`
/// env 通道）；官方 OAuth 等账号维持 TOML 四档（low/medium/high/xhigh）
/// 校验不变。`auth_kind = None` 保持旧的 provider 额外档位行为
/// （agent 全局默认设置等无卡上下文调用方）。
pub(crate) fn validate_runtime_settings_with_models_and_auth(
    agent: AgentKind,
    capabilities: &AgentRuntimeCapabilities,
    candidate_models: &[RuntimeModelOption],
    settings: &ProfileRuntimeSettings,
    auth_kind: Option<AuthKind>,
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
        // 阶段 137 S1：per-card 写路径按鉴权区分——第三方 API 卡保留该
        // 额外档位（并显式兜底 `max`），官方 OAuth 等账号只认 TOML 四档。
        let provider_extra: Vec<&str> = if agent == AgentKind::Claude {
            match auth_kind {
                Some(AuthKind::ApiKey) => {
                    let mut extra: Vec<&str> = crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS
                        .iter()
                        .copied()
                        .filter(|level| {
                            !capabilities
                                .thinking_levels
                                .iter()
                                .any(|toml_level| toml_level.eq_ignore_ascii_case(level))
                        })
                        .collect();
                    let max_known = extra.iter().any(|level| level.eq_ignore_ascii_case("max"))
                        || capabilities
                            .thinking_levels
                            .iter()
                            .any(|level| level.eq_ignore_ascii_case("max"));
                    if !max_known {
                        extra.push("max");
                    }
                    extra
                }
                Some(_) => Vec::new(),
                None => crate::providers::claude::CLAUDE_GLOBAL_EFFORT_LEVELS
                    .iter()
                    .copied()
                    .filter(|level| {
                        !capabilities
                            .thinking_levels
                            .iter()
                            .any(|toml_level| toml_level.eq_ignore_ascii_case(level))
                    })
                    .collect(),
            }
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

    if agent == AgentKind::Antigravity {
        if let Some(sub) = settings
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_agy_subagent_model(sub, candidate_models)?;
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


pub(super) fn candidate_model_by_id<'a>(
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


pub(super) fn parse_compact_percent(raw: &str) -> Option<f64> {
    let number = raw.strip_suffix('%')?;
    if number.is_empty() || !number.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|percent| percent.is_finite() && *percent > 0.0 && *percent < 100.0)
}


pub(super) fn parse_compact_scaled_tokens(raw: &str) -> Option<u64> {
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


pub(super) fn parse_compact_integer(raw: &str) -> Option<u64> {
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok()
}


pub(super) fn validate_auto_compact_trigger_expr(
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
        if row.summary.auth_kind == AuthKind::ApiKey {
            // Stage 165 C928：ApiKey 卡只回显自身独立副本目录（非宿主指针）的
            // config.toml；解析不到副本目录时返回未配置（保持空），绝不回显
            // 宿主 live 目录或共享 account-api 的配置。
            if let Ok(payload) = decrypt_row_payload(&state, &row) {
                if let Some(Ok((dir, false))) = crate::account_dirs::resolve_account_dir(
                    AgentKind::Kimi,
                    &payload,
                    &state.config.user_home,
                ) {
                    if dir.join(crate::providers::kimi::CONFIG_FILE_KEY).is_file() {
                        current_settings =
                            crate::providers::kimi::read_runtime_settings_from_kimi_dir(&dir);
                    }
                }
            }
        } else if let Some(echoed) = read_only_kimi_runtime_echo(&state, &row) {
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
pub(super) fn read_only_agy_runtime_echo(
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
pub(super) fn read_only_kimi_runtime_echo(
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
pub(super) fn merge_runtime_model_options(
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

pub(crate) fn derive_agy_subagent_base_models(candidates: &[RuntimeModelOption]) -> Vec<String> {
    let mut out = Vec::new();
    for item in candidates {
        let raw = item.name.as_deref().unwrap_or(&item.id).trim();
        let base = strip_trailing_tier(raw);
        let low = base.to_ascii_lowercase();
        if !low.starts_with("gemini")
            || low.contains("neon")
            || low.contains("carbon")
            || low.contains("orchestrator")
            || low.contains("claude")
            || low.contains("gpt-oss")
        {
            continue;
        }
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(base)) {
            out.push(base.to_string());
        }
    }
    out
}

fn strip_trailing_tier(raw: &str) -> &str {
    for suffix in [" (Low)", " (Medium)", " (High)", " (XHigh)", " (Max)"] {
        if raw.len() > suffix.len()
            && raw[raw.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            return raw[..raw.len() - suffix.len()].trim();
        }
    }
    raw.trim()
}

fn validate_agy_subagent_model(
    sub: &str,
    candidate_models: &[RuntimeModelOption],
) -> Result<(), ApiError> {
    if strip_trailing_tier(sub) != sub {
        return Err(ApiError::bad_request(format!(
            "Antigravity subagentModel 仅保存无等级基座名，请勿带思考后缀: \"{sub}\""
        )));
    }
    let low = sub.to_ascii_lowercase();
    if !low.starts_with("gemini")
        || low.contains("neon")
        || low.contains("carbon")
        || low.contains("orchestrator")
        || low.contains("claude")
        || low.contains("gpt-oss")
    {
        return Err(ApiError::bad_request(format!(
            "Antigravity subagentModel 不支持 \"{sub}\"（仅允许 Gemini 非 Neon/Carbon 基座模型）"
        )));
    }
    let derived = derive_agy_subagent_base_models(candidate_models);
    if !derived.is_empty() && !derived.iter().any(|m| m.eq_ignore_ascii_case(sub)) {
        return Err(ApiError::bad_request(format!(
            "Antigravity subagentModel 取值 \"{sub}\" 不在当前可用 Gemini 基座列表中"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod i591_validation_tests {
    use super::*;

    #[test]
    fn i591_agy_subagent_validation_accepts_base_gemini_and_rejects_tiers_and_excluded() {
        let candidates = vec![
            RuntimeModelOption { id: "Gemini 4 Neon (High)".into(), name: Some("Gemini 4 Neon (High)".into()), context_window: None, reasoning_levels: None },
            RuntimeModelOption { id: "Gemini Helium (High)".into(), name: Some("Gemini Helium (High)".into()), context_window: None, reasoning_levels: None },
            RuntimeModelOption { id: "Gemini Hydrogen (High)".into(), name: Some("Gemini Hydrogen (High)".into()), context_window: None, reasoning_levels: None },
            RuntimeModelOption { id: "Orchestrator (Neon)".into(), name: Some("Orchestrator (Neon)".into()), context_window: None, reasoning_levels: None },
            RuntimeModelOption { id: "Claude Opus 5.5 (High)".into(), name: Some("Claude Opus 5.5 (High)".into()), context_window: None, reasoning_levels: None },
        ];
        assert_eq!(
            derive_agy_subagent_base_models(&candidates),
            vec!["Gemini Helium".to_string(), "Gemini Hydrogen".to_string()]
        );
        assert!(validate_agy_subagent_model("Gemini Helium", &candidates).is_ok());
        assert!(validate_agy_subagent_model("Gemini Hydrogen", &candidates).is_ok());
        assert!(validate_agy_subagent_model("Gemini Helium (High)", &candidates).is_err());
        assert!(validate_agy_subagent_model("Gemini 4 Neon", &candidates).is_err());
        assert!(validate_agy_subagent_model("Orchestrator (Neon)", &candidates).is_err());
        assert!(validate_agy_subagent_model("Claude Opus 5.5", &candidates).is_err());
    }
}
