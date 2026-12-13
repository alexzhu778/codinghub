use super::*;

// ===========================================================================
// C. /api-pool 路由
// ===========================================================================

/// `GET /api/v1/api-pool`：按 `vendor_id` 分组、`created_at` 升序的列表
/// （排序口径由 `Db::list_api_pool_entries` 保证），动态汇总 `boundAgents`。
pub async fn list_api_pool(
    State(state): State<AppState>,
) -> Result<Json<Vec<ApiPoolEntryView>>, ApiError> {
    let entries = state.db.list_api_pool_entries()?;
    Ok(Json(build_entry_views(&state, &entries)?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateApiPoolEntryRequest {
    pub name: String,
    pub vendor_id: String,
    pub endpoint_id: Option<String>,
    pub provider: Option<String>,
    pub custom_urls: Option<CustomUrls>,
    pub api_key: String,
    pub models: Option<Vec<String>>,
    pub base_url: Option<String>,
}

/// `POST /api/v1/api-pool`：新建池条目（加密 key 入库），返回 201 条目视图。
/// 阶段 137 S1（I-286）：与既有条目去重键
/// `(vendor_id, endpoint_id, normalized_urls, 明文 key)` 完全一致时返回
/// 409 `{error, existingId, existingName}`，绝不回传明文 key。
pub async fn create_api_pool_entry(
    State(state): State<AppState>,
    Json(req): Json<CreateApiPoolEntryRequest>,
) -> Result<Response, ApiError> {
    let name = req.name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("名称不能为空"));
    }
    let api_key = req.api_key.trim().to_string();
    if api_key.is_empty() {
        return Err(ApiError::bad_request("apiKey 不能为空"));
    }
    let presets = load_vendor_presets(&state.config.data_dir);
    let vendor_id = req.vendor_id.trim().to_ascii_lowercase();
    let endpoint_id = validate_vendor_and_endpoint(
        &presets,
        &vendor_id,
        req.endpoint_id.as_deref().unwrap_or(""),
    )?;
    let provider = req
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| vendor_id.clone());
    let custom = normalize_custom_urls(req.custom_urls.unwrap_or_default());
    let models = match req.models {
        Some(models) => dedup_models(models),
        None => default_models_for(&vendor_id, &endpoint_id, &presets),
    };
    let base_url = compute_pool_base_url(
        &vendor_id,
        &endpoint_id,
        &custom,
        req.base_url.as_deref(),
        &presets,
    );
    // 统一去重键校验（不含 provider/name；明文 key 完全一致才算重复）。
    let candidate_key = pool_dedup_key(&vendor_id, &endpoint_id, &base_url, &api_key, &presets);
    for existing in state.db.list_api_pool_entries()? {
        if pool_dedup_key_for_entry(&state, &existing, &presets) == candidate_key {
            return Ok((
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "该 API 账号已存在于账号池中",
                    "existingId": existing.id,
                    "existingName": existing.name,
                })),
            )
                .into_response());
        }
    }
    let encrypted_api_key = state.crypto.encrypt(api_key.as_bytes())?;
    let now = chrono::Utc::now().to_rfc3339();
    // 阶段 136 S1a：手工新建条目不标记过期；带模型列表时记刷新时刻，
    // 无模型时仅创建时间在案（`modelsUpdatedAt` 为 null）。
    let models_updated_at = if models.is_empty() {
        None
    } else {
        Some(now.clone())
    };
    let row = ApiPoolRow {
        id: Uuid::new_v4().to_string(),
        name,
        vendor_id,
        endpoint_id,
        provider,
        base_url,
        custom_urls_json: serde_json::to_string(&custom)
            .map_err(|e| ApiError::internal(e.to_string()))?,
        encrypted_api_key,
        models_json: serde_json::to_string(&models)
            .map_err(|e| ApiError::internal(e.to_string()))?,
        created_at: now.clone(),
        updated_at: now,
        quota_json: None,
        models_updated_at,
        models_stale: false,
        model_details_json: None,
    };
    state.db.insert_api_pool_entry(&row)?;
    Ok((StatusCode::CREATED, Json(build_entry_view(&state, &row)?)).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateApiPoolEntryRequest {
    pub name: Option<String>,
    pub vendor_id: Option<String>,
    pub endpoint_id: Option<String>,
    pub provider: Option<String>,
    pub custom_urls: Option<CustomUrls>,
    pub api_key: Option<String>,
    pub models: Option<Vec<String>>,
    pub base_url: Option<String>,
}

/// 把池条目的最新 key / 解析地址 / 模型列表同步到一张受管卡；
/// `provider_options` 与 `runtime_settings` 列绝不触碰。
pub(crate) fn build_managed_card_sync_update(
    state: &AppState,
    profile_id: &str,
    entry: &ApiPoolRow,
    presets: &[VendorPresetFile],
) -> Result<Option<(crate::db::ProfileRow, Option<Vec<RuntimeModelOption>>)>, ApiError> {
    let Some(row) = state.db.get_profile(profile_id)? else {
        return Ok(None);
    };
    let agent = row.summary.agent;
    let mut payload = profiles::decrypt_row_payload(state, &row)?;
    let plain_key = decrypt_pool_key(state, entry)?;
    payload.api_key = Some(plain_key.clone());
    let mut summary = row.summary.clone();
    // C584 #2（R2）：resolve_entry_binding 失败不得忽略，必须中止并让整个事务回滚。
    let resolved = resolve_entry_binding(entry, agent, presets)?;
    // C676 #3: a Pi card on a native-builtin provider syncing the official
    // default endpoint (legacy preset/DB value) clears its stored
    // base_url to None; a user/custom relay address is never touched.
    let resolved_base = resolved.base_url.trim().to_string();
    let synced_base_url = if resolved_base.is_empty() {
        None
    } else if agent == AgentKind::Pi
        && resolved
            .binding
            .provider_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|pid| {
                crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&pid)
                    && crate::providers::pi::is_builtin_default_base_url(
                        pid,
                        Some(&resolved_base),
                    )
            })
    {
        None
    } else {
        Some(resolved_base)
    };
    payload.base_url = synced_base_url.clone();
    summary.base_url = synced_base_url;
    summary.credential_hint = Some(mask_secret(&plain_key));
    summary.updated_at = chrono::Utc::now().to_rfc3339();
    let encrypted = state.crypto.encrypt_json(&payload)?;
    let new_row = crate::db::ProfileRow {
        summary,
        encrypted_payload: encrypted.into_bytes(),
    };
    let models = entry_models(entry);
    // 阶段 137 S1：同步 cached_models 时保留逐模型 reasoning_levels。
    let options: Option<Vec<RuntimeModelOption>> = if models.is_empty() {
        None
    } else {
        Some(runtime_options_from_entry_details(entry, presets))
    };
    Ok(Some((new_row, options)))
}

/// `PUT /api/v1/api-pool/{id}`：修改池条目（`apiKey` 留空/不传保留原密文），
/// 并同步更新全部受管卡的 key / 解析后 base_url / cached_models。
pub async fn update_api_pool_entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateApiPoolEntryRequest>,
) -> Result<Response, ApiError> {
    let mut row = get_pool_entry_or_404(&state, &id)?;
    let presets = load_vendor_presets(&state.config.data_dir);

    if let Some(name) = req.name {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(ApiError::bad_request("名称不能为空"));
        }
        row.name = name;
    }
    if let Some(vendor_id) = req.vendor_id {
        if vendor_id.trim().is_empty() {
            return Err(ApiError::bad_request("vendorId 不能为空"));
        }
        row.vendor_id = vendor_id.trim().to_ascii_lowercase();
    }
    // 端点必须属于生效供应商（供应商变更而端点未传时重置为首变体）。
    if let Some(endpoint_id) = req.endpoint_id {
        row.endpoint_id = validate_vendor_and_endpoint(&presets, &row.vendor_id, &endpoint_id)?;
    } else {
        row.endpoint_id =
            validate_vendor_and_endpoint(&presets, &row.vendor_id, &row.endpoint_id)?;
    }
    if let Some(provider) = req.provider {
        let provider = provider.trim().to_string();
        row.provider = if provider.is_empty() {
            row.vendor_id.clone()
        } else {
            provider
        };
    }
    if let Some(custom_urls) = req.custom_urls {
        row.custom_urls_json = serde_json::to_string(&normalize_custom_urls(custom_urls))
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    if let Some(api_key) = req.api_key {
        let api_key = api_key.trim();
        if !api_key.is_empty() {
            row.encrypted_api_key = state.crypto.encrypt(api_key.as_bytes())?;
        }
    }
    if let Some(models) = req.models {
        row.models_json = serde_json::to_string(&dedup_models(models))
            .map_err(|e| ApiError::internal(e.to_string()))?;
    }
    let custom = parse_custom_urls_json(&row.custom_urls_json);
    row.base_url = compute_pool_base_url(
        &row.vendor_id,
        &row.endpoint_id,
        &custom,
        req.base_url.as_deref(),
        &presets,
    );
    row.updated_at = chrono::Utc::now().to_rfc3339();

    // C584 #2（R2）：改供应商或端点前先对所有已绑定 agent 逐一做绑定校验；
    // 只要任一不兼容，整个请求返回 409 并列出不兼容 agent，绝不写库。
    let profiles_list = state.db.list_profiles(None)?;
    // 阶段 137 S1：编辑校验只看池支持范围内的受管卡，`omp` 等旧卡绝不 409。
    let mut incompatible_agents: Vec<String> = Vec::new();
    for profile in managed_profiles_for_pool(&profiles_list, &row.id) {
        if resolve_entry_binding(&row, profile.agent, &presets).is_err() {
            let name = profile.agent.as_str().to_string();
            if !incompatible_agents.contains(&name) {
                incompatible_agents.push(name);
            }
        }
    }
    if !incompatible_agents.is_empty() {
        incompatible_agents.sort();
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "以下 agent 的 API 条目不支持该端点：{}，请先在 Agent 页删除这些条目",
                    incompatible_agents.join("、")
                ),
                "id": row.id,
                "incompatibleAgents": incompatible_agents,
            })),
        )
            .into_response());
    }

    // C681: pool edits must reach already-attached Pi cards on the host
    // exactly like single-card edits: sample `was_live` under the Pi
    // switch lock before the DB transaction, then — after that
    // transaction commits — re-sync each live Pi card whose sensitive
    // fields actually changed through the coexist channel (settings.json
    // is never touched). Non-live Pi cards never write to
    // `~/.pi/agent/`; a sync failure surfaces as an explicit 500.
    let pi_managed_ids: Vec<String> = managed_profiles_for_pool(&profiles_list, &row.id)
        .iter()
        .filter(|p| p.agent == AgentKind::Pi && p.auth_kind == AuthKind::ApiKey)
        .map(|p| p.id.clone())
        .collect();
    let pi_switch_lock = if pi_managed_ids.is_empty() {
        None
    } else {
        Some(crate::quota::agent_switch_lock(AgentKind::Pi))
    };
    let _pi_guard = match &pi_switch_lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    let mut pi_pre_sync: HashMap<String, (bool, SecretPayload)> = HashMap::new();
    for profile_id in &pi_managed_ids {
        let Some(old_row) = state.db.get_profile(profile_id)? else {
            continue;
        };
        let old_payload = profiles::decrypt_row_payload(&state, &old_row)?;
        let mut pre_summary = old_row.summary.clone();
        profiles::annotate_pi_live_status_one(&state, &mut pre_summary);
        let was_live = pre_summary.pi_live_enabled == Some(true);
        pi_pre_sync.insert(profile_id.clone(), (was_live, old_payload));
    }

    // C582 #3（R1）：先在内存中构建全部受管卡更新，再与池条目放入单个 SQLite 事务原子提交，
    // 任一受管卡写入失败则池条目与全部受管卡一起回滚。
    let mut managed_updates = Vec::new();
    for profile in managed_profiles_for_pool(&profiles_list, &row.id) {
        if let Some(upd) = build_managed_card_sync_update(&state, &profile.id, &row, &presets)? {
            managed_updates.push(upd);
        }
    }
    let mut pi_sync_payloads: Vec<SecretPayload> = Vec::new();
    for (new_row, _options) in &managed_updates {
        let Some((was_live, old_payload)) = pi_pre_sync.get(&new_row.summary.id) else {
            continue;
        };
        if !was_live {
            continue;
        }
        let new_payload = profiles::decrypt_row_payload(&state, new_row)?;
        let sensitive_changed = new_payload.api_key != old_payload.api_key
            || new_payload.base_url != old_payload.base_url
            || new_payload.provider_options != old_payload.provider_options;
        if sensitive_changed {
            pi_sync_payloads.push(new_payload);
        }
    }
    state
        .db
        .update_api_pool_and_managed_profiles_tx(&row, &managed_updates)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if cfg!(test) || crate::config::is_agent_cli_installed(AgentKind::Pi) {
        for new_payload in pi_sync_payloads {
            profiles::sync_pi_family_coexist_to_host(&state, AgentKind::Pi, new_payload).await?;
        }
    }

    Ok(Json(build_entry_view(&state, &row)?).into_response())
}

/// `DELETE /api/v1/api-pool/{id}`：被受管卡引用时 409 并列出 `boundAgents`；
/// 无引用时删除。
pub async fn delete_api_pool_entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let row = get_pool_entry_or_404(&state, &id)?;
    let profiles_list = state.db.list_profiles(None)?;
    // 阶段 137 S1：删除校验只看池支持范围内的受管卡。
    let bound: Vec<&ProfileSummary> = managed_profiles_for_pool(&profiles_list, &row.id);
    if !bound.is_empty() {
        let bound_agents = bound_agents_for(&row.id, &profiles_list);
        let bound_profiles: Vec<String> = bound.iter().map(|p| p.id.clone()).collect();
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "API 账号池条目 {} 仍被受管卡引用，无法删除",
                    row.id
                ),
                "id": row.id,
                "boundAgents": bound_agents,
                "boundProfiles": bound_profiles,
            })),
        )
            .into_response());
    }
    state.db.delete_api_pool_entry(&row.id)?;
    Ok((
        StatusCode::OK,
        Json(json!({ "deleted": true, "id": row.id })),
    )
        .into_response())
}
