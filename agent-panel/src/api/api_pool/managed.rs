use super::*;

// --- 受管卡创建 / 预填 ------------------------------------------------------

pub(super) fn model_config_entries_json(
    ids: &[String],
    mark_builtin_inherit: bool,
) -> Result<String, ApiError> {
    let entries: Vec<Value> = ids
        .iter()
        .map(|id| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".to_string(), json!(id));
            if mark_builtin_inherit {
                obj.insert("builtinInherit".to_string(), json!(true));
            }
            Value::Object(obj)
        })
        .collect();
    serde_json::to_string(&entries).map_err(|e| ApiError::internal(e.to_string()))
}

pub(super) fn present<'a>(value: Option<&'a String>) -> Option<&'a str> {
    value
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
}

/// 按 TOML 预设为受管卡预填 `providerOptions`（与前端
/// `buildPresetProviderOptions` 同口径的后端复刻）：Claude 四档映射 +
/// 鉴权模式、Codex wire_api / provider、Pi 原生内置标记等。
pub(super) fn build_preset_provider_options(
    agent: AgentKind,
    vendor_id: &str,
    binding: &VendorBindingFile,
    default_model: &str,
) -> HashMap<String, String> {
    let mut opts: HashMap<String, String> = HashMap::new();
    macro_rules! insert {
        ($key:expr, $value:expr) => {{
            let value = $value.trim();
            if !value.is_empty() {
                opts.insert($key.to_string(), value.to_string());
            }
        }};
        ($key:expr, $value:expr,) => {{
            let value = $value.trim();
            if !value.is_empty() {
                opts.insert($key.to_string(), value.to_string());
            }
        }};
    }
    insert!("presetId", vendor_id);
    let group = protocol_group_for_agent(agent);
    let models = binding.models.clone().unwrap_or_default();
    let config_ids = if !models.is_empty() {
        dedup_models(models.clone())
    } else if !default_model.trim().is_empty() {
        vec![default_model.trim().to_string()]
    } else {
        Vec::new()
    };

    if group == "claude" {
        let slot_owned: String = present(binding.claude_model_slot.as_ref())
            .map(str::to_string)
            .unwrap_or_else(|| default_model.trim().to_string());
        let sonnet = present(binding.claude_sonnet_model.as_ref())
            .map(str::to_string)
            .unwrap_or_else(|| slot_owned.clone());
        let fable = present(binding.claude_fable_model.as_ref())
            .map(str::to_string)
            .unwrap_or_else(|| slot_owned.clone());
        insert!(
            "claudeAuthMode",
            present(binding.claude_auth_mode.as_ref()).unwrap_or("auth_token"),
        );
        insert!("claudeSonnetModel", &sonnet);
        insert!("claudeOpusModel", &slot_owned);
        insert!("claudeFableModel", &fable);
        if let Some(light) = present(binding.default_subagent_model.as_ref()) {
            insert!("claudeHaikuModel", light);
            insert!("claudeSmallFastModel", light);
            insert!("claudeSubagentModel", light);
        }
        if let Some(enabled) = binding.claude_enable_1m_suffix {
            insert!(
                "claudeEnable1mSuffix",
                if enabled { "true" } else { "false" },
            );
        }
        insert!("claudeDisableTelemetry", "true");
        if let Some(extra) = &binding.claude_extra_options {
            for (k, v) in extra {
                insert!(k, v);
            }
        }
    } else if group == "codex" {
        let provider = present(binding.provider_id.as_ref()).unwrap_or(vendor_id);
        insert!("codexModelProvider", provider);
        insert!("providerId", provider);
        insert!(
            "codexWireApi",
            present(binding.codex_wire_api.as_ref()).unwrap_or("responses"),
        );
        if let Some(light) = present(binding.default_subagent_model.as_ref()) {
            insert!("codexSubagentModel", light);
        }
        if !config_ids.is_empty() {
            if let Ok(raw) = model_config_entries_json(&config_ids, false) {
                opts.insert("codexModelConfigs".to_string(), raw);
            }
        }
    } else if group == "pi" {
        let provider = present(binding.provider_id.as_ref()).unwrap_or(vendor_id);
        insert!("piProviderId", provider);
        insert!("providerId", provider);
        let native = binding.pi_native_builtin == Some(true);
        // C675: native-builtin variants on the official default endpoint
        // (empty preset pi base_url) no longer force `piApiProtocol`;
        // Pi's builtin routing owns the protocol. Custom-endpoint pi
        // bindings (e.g. kimi coding-global) keep the explicit protocol.
        if !(native && binding.base_url.trim().is_empty()) {
            insert!("piApiProtocol", "openai-completions");
        }
        if native {
            insert!("piNativeBuiltin", "true");
        }
        if binding.pi_exclusive_provider == Some(true) {
            insert!("piExclusiveProvider", "true");
        } else if native {
            insert!("piExclusiveProvider", "false");
        }
        if let Some(name) = present(binding.pi_display_name.as_ref()) {
            insert!("piDisplayName", name);
        }
        if !models.is_empty() && !native {
            let joined = models.join(", ");
            insert!("piExtraModels", &joined);
        }
        if let Some(light) = present(binding.default_subagent_model.as_ref()) {
            insert!("subagentModel", light);
        }
        if !config_ids.is_empty() {
            if let Ok(raw) = model_config_entries_json(&config_ids, native) {
                opts.insert("piModelConfigs".to_string(), raw);
            }
        }
    } else {
        // generic 组（kimi / grok / copilot / muse 的 custom 条目）
        if agent == AgentKind::Kimi {
            insert!(
                "kimiProviderId",
                present(binding.provider_id.as_ref()).unwrap_or("moonshot"),
            );
            insert!("kimiProviderType", "openai_legacy");
        }
        if agent == AgentKind::Grok {
            if let Some(light) = present(binding.default_subagent_model.as_ref()) {
                insert!("grokSubagentModel", light);
            }
        }
        if !config_ids.is_empty() {
            let key = match agent {
                AgentKind::Kimi => Some("kimiModelConfigs"),
                AgentKind::Copilot => Some("copilotModelConfigs"),
                _ => None,
            };
            if let Some(key) = key {
                if let Ok(raw) = model_config_entries_json(&config_ids, false) {
                    opts.insert(key.to_string(), raw);
                }
            }
        }
    }
    if let Some(ov) = present(binding.models_url_override.as_ref()) {
        insert!("modelsUrlOverride", ov);
    }
    opts
}

#[allow(dead_code)]
pub(super) fn runtime_options_from_ids(ids: &[String]) -> Vec<RuntimeModelOption> {
    ids.iter()
        .map(|id| RuntimeModelOption {
            id: id.clone(),
            ..Default::default()
        })
        .collect()
}

/// 创建一张受管 API 卡（`AuthKind::ApiKey` + `managed-by` 标记），
/// 预填 providerOptions 与 cached_models，返回卡片摘要。
pub(super) async fn create_managed_card(
    state: &AppState,
    agent: AgentKind,
    entry: &ApiPoolRow,
    name_override: Option<&str>,
    presets: &[VendorPresetFile],
) -> Result<ProfileSummary, ApiError> {
    ensure_agent_supported_for_pool(agent)?;
    let resolved = resolve_entry_binding(entry, agent, presets)?;
    let api_key = decrypt_pool_key(state, entry)?;
    let name = name_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("API·{}", entry.name));
    let provider_options = build_preset_provider_options(
        agent,
        &entry.vendor_id,
        &resolved.binding,
        &resolved.default_model,
    );
    let model = if resolved.default_model.trim().is_empty() {
        entry_models(entry).into_iter().next()
    } else {
        Some(resolved.default_model.clone())
    };
    let req = CreateProfileRequest {
        agent,
        name,
        auth_kind: Some(AuthKind::ApiKey),
        api_key: Some(api_key),
        // C675: empty resolved base_url (Pi native builtin on the official
        // default endpoint) becomes None instead of a forced official URL.
        base_url: {
            let trimmed = resolved.base_url.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        },
        model,
        extra_env: None,
        tags: None,
        notes: Some(managed_marker(&entry.id)),
        files: None,
        provider_options: Some(provider_options),
    };
    let (_code, Json(mut summary)) =
        profiles::create_profile(State(state.clone()), Json(req)).await?;
    // 阶段 137 S2：受管卡首条自动挂载联动（create_profile 已联动，此处幂等
    // 复核：仅 claude/codex 且当前无挂载记录时才写入挂载表）。
    super::api_environment::try_auto_mount_first_api_card(
        state,
        agent,
        &summary.id,
        AuthKind::ApiKey,
        &summary.tags,
    );
    // 预填 cached_models：池条目已勾选模型优先，缺失时回退预设绑定模型清单。
    let mut cached_ids = entry_models(entry);
    if cached_ids.is_empty() {
        cached_ids = dedup_models(resolved.binding.models.clone().unwrap_or_default());
    }
    if !cached_ids.is_empty() {
        // 阶段 137 S1：cached_models 同步保留逐模型 reasoning_levels
        // （池条目已存明细优先，缺失时走 vendor 兜底表）。
        let entry_details: HashMap<String, Option<Vec<String>>> = entry_model_details(entry, presets)
            .into_iter()
            .map(|d| (d.id, d.reasoning_levels))
            .collect();
        let options: Vec<RuntimeModelOption> = cached_ids
            .iter()
            .map(|id| RuntimeModelOption {
                id: id.clone(),
                reasoning_levels: entry_details
                    .get(id)
                    .and_then(|levels| levels.clone())
                    .or_else(|| vendor_reasoning_levels(&entry.vendor_id, id, presets)),
                ..Default::default()
            })
            .collect();
        state
            .db
            .set_profile_cached_models(&summary.id, Some(&options))?;
        summary.cached_models = Some(options);
    }
    Ok(summary)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentEntryRequest {
    pub agent: AgentKind,
    pub pool_id: String,
    pub name: Option<String>,
}

/// `POST /api/v1/api-pool/agent-entries`：为单个 agent 逐条添加受管卡
/// （同一 agent 可添加多条不同或同池条目），返回 201 卡片摘要。
pub async fn create_agent_entry(
    State(state): State<AppState>,
    Json(req): Json<CreateAgentEntryRequest>,
) -> Result<(StatusCode, Json<ProfileSummary>), ApiError> {
    ensure_agent_supported_for_pool(req.agent)?;
    let entry = get_pool_entry_or_404(&state, &req.pool_id)?;
    let presets = load_vendor_presets(&state.config.data_dir);
    let summary = create_managed_card(
        &state,
        req.agent,
        &entry,
        req.name.as_deref(),
        &presets,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(summary)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BindApiPoolRequest {
    pub agent: AgentKind,
    #[serde(default)]
    pub pool_ids: Vec<String>,
}

pub(super) fn existing_managed_cards(
    state: &AppState,
    agent: AgentKind,
) -> Result<HashMap<String, Vec<ProfileSummary>>, ApiError> {
    let mut out: HashMap<String, Vec<ProfileSummary>> = HashMap::new();
    for profile in state.db.list_profiles(Some(agent))? {
        for pool_id in pool_ids_from_notes(profile.notes.as_deref()) {
            out.entry(pool_id).or_default().push(profile.clone());
        }
    }
    Ok(out)
}

/// `POST /api/v1/api-pool/bind`：`pi` 多选 attach/detach（新增走
/// `pi_attach_profile`，移除走 `pi_detach_profile` + 删除卡片）；单选
/// agent 传多个 poolId 400。单选 agent 便捷绑定：已存在受管卡时幂等复用。
pub async fn bind_api_pool(
    State(state): State<AppState>,
    Json(req): Json<BindApiPoolRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    ensure_agent_supported_for_pool(req.agent)?;
    let agent = req.agent;
    let mut pool_ids: Vec<String> = Vec::new();
    for p in &req.pool_ids {
        let p = p.trim().to_string();
        if !p.is_empty() && !pool_ids.contains(&p) {
            pool_ids.push(p);
        }
    }
    if agent != AgentKind::Pi && pool_ids.len() > 1 {
        return Err(ApiError::bad_request(
            "单选 agent 一次只能绑定一个 API 账号池条目",
        ));
    }
    let presets = load_vendor_presets(&state.config.data_dir);
    let mut entries: HashMap<String, ApiPoolRow> = HashMap::new();
    for pid in &pool_ids {
        entries.insert(pid.clone(), get_pool_entry_or_404(&state, pid)?);
    }
    let existing = existing_managed_cards(&state, agent)?;

    let mut attached: Vec<String> = Vec::new();
    let mut detached: Vec<String> = Vec::new();
    let mut result_profiles: Vec<ProfileSummary> = Vec::new();

    if agent == AgentKind::Pi {
        for pid in &pool_ids {
            if let Some(cards) = existing.get(pid) {
                if let Some(first) = cards.first() {
                    result_profiles.push(first.clone());
                }
                continue;
            }
            let entry = &entries[pid];
            let summary =
                create_managed_card(&state, agent, entry, None, &presets).await?;
            // 新增受管卡走 pi_attach_profile 接入宿主共存通道。
            let _ = profiles::pi_attach_profile(State(state.clone()), Path(summary.id.clone()))
                .await?;
            attached.push(summary.id.clone());
            result_profiles.push(summary);
        }
        let desired: BTreeSet<&str> = pool_ids.iter().map(String::as_str).collect();
        for (pid, cards) in &existing {
            if desired.contains(pid.as_str()) {
                continue;
            }
            for card in cards {
                let _ =
                    profiles::pi_detach_profile(State(state.clone()), Path(card.id.clone()))
                        .await?;
                state.db.delete_profile(&card.id)?;
                detached.push(card.id.clone());
            }
        }
    } else if !pool_ids.is_empty() {
        let pid = &pool_ids[0];
        if let Some(cards) = existing.get(pid) {
            if let Some(first) = cards.first() {
                result_profiles.push(first.clone());
            }
        } else {
            let entry = &entries[pid];
            let summary =
                create_managed_card(&state, agent, entry, None, &presets).await?;
            attached.push(summary.id.clone());
            result_profiles.push(summary);
        }
    }

    let status = if attached.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(json!({
            "agent": agent.as_str(),
            "profiles": result_profiles,
            "attached": attached,
            "detached": detached,
        })),
    ))
}
