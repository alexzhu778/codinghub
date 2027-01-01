use super::*;

// --- fetch-models / test ---------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolProbeRequest {
    pub agent: Option<AgentKind>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub vendor_id: Option<String>,
    pub endpoint_id: Option<String>,
    pub custom_urls: Option<CustomUrls>,
    pub provider_options: Option<HashMap<String, String>>,
    pub models_url_override: Option<String>,
}

pub(super) fn synthetic_pool_entry(req: &PoolProbeRequest, presets: &[VendorPresetFile]) -> ApiPoolRow {
    let vendor_id = req
        .vendor_id
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let endpoint_id = req.endpoint_id.clone().unwrap_or_default();
    let custom = normalize_custom_urls(req.custom_urls.clone().unwrap_or_default());
    let base_url = compute_pool_base_url(&vendor_id, &endpoint_id, &custom, None, presets);
    ApiPoolRow {
        id: String::new(),
        name: String::new(),
        vendor_id,
        endpoint_id,
        provider: String::new(),
        base_url,
        custom_urls_json: serde_json::to_string(&custom).unwrap_or_else(|_| "{}".to_string()),
        encrypted_api_key: String::new(),
        models_json: "[]".to_string(),
        created_at: String::new(),
        updated_at: String::new(),
        quota_json: None,
        models_updated_at: None,
        models_stale: false,
        model_details_json: None,
    }
}

/// C676 #4: HTTP probe fallback for a Pi native-builtin card whose stored
/// `base_url` is empty — the variant's `generic` binding first, then the
/// provider's builtin default endpoint. Never the OpenAI fallback.
pub(super) fn builtin_probe_fallback_base_url(
    entry: &ApiPoolRow,
    agent: AgentKind,
    presets: &[VendorPresetFile],
    resolved: Option<&ResolvedBinding>,
) -> Option<String> {
    if agent != AgentKind::Pi {
        return None;
    }
    let resolved = resolved?;
    let provider_id = resolved.binding.provider_id.as_deref().map(str::trim).unwrap_or("");
    let is_native_builtin = resolved.binding.pi_native_builtin == Some(true)
        && crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&provider_id);
    if !is_native_builtin {
        return None;
    }
    if let Some(vendor) = find_vendor(presets, &entry.vendor_id) {
        if let Some(variant) = resolve_variant(vendor, &entry.endpoint_id) {
            if let Some(generic) = variant
                .generic
                .as_ref()
                .map(|b| b.base_url.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                return Some(generic);
            }
        }
    }
    crate::providers::pi::builtin_default_base_url(provider_id).map(str::to_string)
}

pub(super) fn build_probe_request(
    state: &AppState,
    entry: Option<&ApiPoolRow>,
    req: &PoolProbeRequest,
    presets: &[VendorPresetFile],
) -> Result<TestEndpointRequest, ApiError> {
    let agent = req.agent.unwrap_or(AgentKind::Codex);
    let api_key = req
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(match entry {
            Some(row) if !row.encrypted_api_key.is_empty() => {
                Some(decrypt_pool_key(state, row)?)
            }
            _ => None,
        });
    // 无池条目（POST /api-pool/fetch-models）时 apiKey 必填。
    if entry.is_none() && api_key.is_none() {
        return Err(ApiError::bad_request("apiKey 不能为空"));
    }
    let synthetic;
    let effective_entry: Option<&ApiPoolRow> = match entry {
        Some(row) => Some(row),
        None => {
            synthetic = synthetic_pool_entry(req, presets);
            Some(&synthetic)
        }
    };
    let resolved = effective_entry.and_then(|row| resolve_entry_binding(row, agent, presets).ok());
    // C676 #4: an empty resolved base_url (Pi native builtin default) must
    // fall back to the variant generic / builtin-default endpoint for HTTP
    // probes — never propagate "" (which downstream would turn into the
    // OpenAI default) and never fall back to the pool display URL first.
    let builtin_fallback = effective_entry.and_then(|row| {
        builtin_probe_fallback_base_url(row, agent, presets, resolved.as_ref())
    });
    let base_url = req
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            resolved
                .as_ref()
                .map(|r| r.base_url.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| builtin_fallback)
        .or_else(|| {
            effective_entry
                .and_then(|row| {
                    let b = row.base_url.trim();
                    (!b.is_empty()).then(|| b.to_string())
                })
        })
        .ok_or_else(|| ApiError::bad_request("baseUrl 不能为空"))?;
    let provider_options = match &req.provider_options {
        Some(opts) if !opts.is_empty() => opts.clone(),
        _ => match (&resolved, effective_entry) {
            (Some(r), Some(row)) => build_preset_provider_options(
                agent,
                &row.vendor_id,
                &r.binding,
                &r.default_model,
            ),
            _ => req.provider_options.clone().unwrap_or_default(),
        },
    };
    let models_url_override = req
        .models_url_override
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| resolved.and_then(|r| r.binding.models_url_override.clone()));
    Ok(TestEndpointRequest {
        agent,
        base_url: Some(base_url),
        api_key,
        profile_id: None,
        provider_options,
        models_url_override,
    })
}

pub(super) async fn proxy_fetch_models(
    state: AppState,
    entry: Option<&ApiPoolRow>,
    req: &PoolProbeRequest,
) -> Result<Json<Value>, ApiError> {
    let presets = load_vendor_presets(&state.config.data_dir);
    let probe = build_probe_request(&state, entry, req, &presets)?;
    let Json(resp) = profiles::fetch_models_unfiltered(State(state), Json(probe)).await?;
    let value = serde_json::to_value(resp).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(value))
}

/// `POST /api/v1/api-pool/{id}/fetch-models`：解密已存 key（或用传入 apiKey）
/// 复用 `profiles::fetch_models`。
pub async fn fetch_models_for_entry(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PoolProbeRequest>>,
) -> Result<Json<Value>, ApiError> {
    let row = get_pool_entry_or_404(&state, &id)?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    proxy_fetch_models(state, Some(&row), &req).await
}

/// `POST /api/v1/api-pool/{id}/refresh-models`（阶段 136 S1a / C587 #3）：
/// 解密已存 key 复用 `profiles::fetch_models` 拉上游真实模型列表，去重后
/// 经 [`crate::db::Db::refresh_api_pool_models_tx`] 单事务落盘池行并同步
/// 全部受管卡的 `cached_models_json`。只更新缓存列，绝不改动受管卡的
/// `providerOptions` 映射、`runtime_settings` 或 `model` 字段。
/// C810 / M6：上游探测失败（`Err(...)` 或 `resp.ok == false`，含网络/TLS/
/// 非 2xx/空解析）统一返回 HTTP 502 与明确错误信息，绝不覆盖既有缓存，
/// 原 `modelsStale` 保持不变；仅 `resp.ok == true` 时才落盘新缓存并清除
/// 陈旧标记。
pub async fn refresh_pool_entry_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PoolProbeRequest>>,
) -> Result<Json<Value>, ApiError> {
    let row = get_pool_entry_or_404(&state, &id)?;
    // 先解密校验已存 key（明文绝不回传、绝不落盘到响应）；后续探测复用
    // `build_probe_request` 的同一解密通道。
    let _plain_key = decrypt_pool_key(&state, &row)?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let presets = load_vendor_presets(&state.config.data_dir);
    let probe = build_probe_request(&state, Some(&row), &req, &presets)?;
    let resp = match profiles::fetch_models_unfiltered(State(state.clone()), Json(probe)).await {
        Ok(Json(resp)) => resp,
        Err(err) => {
            return Err(ApiError::bare(
                StatusCode::BAD_GATEWAY,
                format!("上游模型探测失败：{}", err.message),
            ));
        }
    };
    if !resp.ok {
        let detail = resp.message.trim();
        let message = if detail.is_empty() {
            "上游模型探测失败".to_string()
        } else {
            format!("上游模型探测失败：{detail}")
        };
        return Err(ApiError::bare(StatusCode::BAD_GATEWAY, message));
    }
    // 阶段 137 S1（I-284）：保留上游 `resp.model_details` 的逐模型思考
    // 等级；上游未给等级（None/空）的模型用对应 vendor TOML 的
    // `[reasoning_levels]` 兜底，仍无则为 null。`models` 与明细同序去重。
    let mut upstream_levels: HashMap<String, Option<Vec<String>>> = HashMap::new();
    let mut upstream_endpoints: HashMap<String, Vec<String>> = HashMap::new();
    for detail in &resp.model_details {
        upstream_levels
            .entry(detail.id.clone())
            .or_insert_with(|| {
                detail
                    .reasoning_levels
                    .as_ref()
                    .and_then(|levels| normalize_reasoning_levels(levels))
            });
        if !detail.supported_endpoints.is_empty() {
            upstream_endpoints
                .entry(detail.id.clone())
                .or_insert_with(|| detail.supported_endpoints.clone());
        }
    }
    let mut probed_models: Vec<String> = Vec::new();
    for id in resp
        .models
        .iter()
        .chain(resp.model_details.iter().map(|d| &d.id))
    {
        let id = id.trim().to_string();
        if !id.is_empty()
            && !is_commandcode_excluded_model(&row.vendor_id, &id)
            && !probed_models.contains(&id)
        {
            probed_models.push(id);
        }
    }
    let model_details: Vec<ModelDetailView> = probed_models
        .iter()
        .map(|id| ModelDetailView {
            id: id.clone(),
            reasoning_levels: upstream_levels
                .get(id)
                .and_then(|levels| levels.clone())
                .or_else(|| vendor_reasoning_levels(&row.vendor_id, id, &presets)),
            supported_endpoints: upstream_endpoints.get(id).cloned().unwrap_or_default(),
        })
        .collect();
    // Erratum 7: preserve existing checked models in `models_json` if non-empty,
    // while always updating `model_details_json` with the full newly probed upstream list.
    let saved_models = entry_models(&row);
    let models = if !saved_models.is_empty() {
        saved_models
    } else {
        probed_models.clone()
    };
    let detail_map: HashMap<String, ModelDetailView> = model_details
        .iter()
        .map(|d| (d.id.clone(), d.clone()))
        .collect();
    let selected_details: Vec<ModelDetailView> = models
        .iter()
        .map(|id| {
            detail_map.get(id).cloned().unwrap_or_else(|| ModelDetailView {
                id: id.clone(),
                reasoning_levels: vendor_reasoning_levels(&row.vendor_id, id, &presets),
                supported_endpoints: Vec::new(),
            })
        })
        .collect();
    let model_details_json =
        serde_json::to_string(&model_details).map_err(|e| ApiError::internal(e.to_string()))?;
    let models_json = serde_json::to_string(&models)
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let profiles_list = state.db.list_profiles(None)?;
    let mut managed_cached_updates: Vec<(String, Option<String>)> = Vec::new();
    for profile in managed_profiles_for_pool(&profiles_list, &row.id) {
        let fallback_default = resolve_entry_binding(&row, profile.agent, &presets)
            .ok()
            .map(|r| r.default_model);
        let filtered: Vec<RuntimeModelOption> = filter_models_for_agent(
            &row.vendor_id,
            profile.agent,
            &selected_details,
            fallback_default.as_deref(),
        )
        .into_iter()
        .map(|d| RuntimeModelOption {
            id: d.id,
            reasoning_levels: d.reasoning_levels,
            ..Default::default()
        })
        .collect();
        let profile_cached_json =
            serde_json::to_string(&filtered).map_err(|e| ApiError::internal(e.to_string()))?;
        managed_cached_updates.push((profile.id.clone(), Some(profile_cached_json)));
    }
    let synced_profiles = managed_cached_updates.len();
    let now = chrono::Utc::now().to_rfc3339();
    let outcome = state
        .db
        .refresh_api_pool_models_with_details_tx(
            &row.id,
            &row.vendor_id,
            &row.endpoint_id,
            &row.custom_urls_json,
            &row.updated_at,
            &models_json,
            Some(&model_details_json),
            &now,
            &now,
            &managed_cached_updates,
        )
        .map_err(|e| ApiError::internal(e.to_string()))?;
    match outcome {
        crate::db::RefreshPoolModelsOutcome::Updated => {}
        crate::db::RefreshPoolModelsOutcome::NotFound => {
            return Err(ApiError::not_found(format!(
                "api pool entry {id} not found"
            )));
        }
        crate::db::RefreshPoolModelsOutcome::Conflict => {
            return Err(ApiError::conflict("条目已被修改，请重新刷新"));
        }
    }
    if !models.is_empty() {
        // Stage 166 (M1-3): 按 api_environment 挂载指针优先（无挂载时回落 is_active_default）
        // 同步重写 Claude/Codex 专用 `account-api/`，并级联刷新所有命中该池条目的
        // env_models / env_providers 与 rotate-capabilities.json（M3-3）。
        let shared_api_profiles: Vec<ProfileSummary> = managed_profiles_for_pool(&profiles_list, &row.id)
            .into_iter()
            .filter(|p| {
                if !crate::account_dirs::uses_shared_api_replica(p.agent, p.auth_kind) {
                    return false;
                }
                let mounted_id = state
                    .db
                    .get_api_environment(p.agent.as_str())
                    .ok()
                    .flatten();
                mounted_id.as_deref() == Some(p.id.as_str())
                    || (mounted_id.is_none() && p.is_active_default)
            })
            .cloned()
            .collect();
        for summary in &shared_api_profiles {
            if let Ok(Some(prow)) = state.db.get_profile(&summary.id) {
                if let Err(err) =
                    profiles::sync_shared_api_replica_for_row(&state, &prow).await
                {
                    tracing::warn!(
                        profile_id = %summary.id,
                        error = ?err,
                        "failed to sync shared account-api replica after api-pool probe"
                    );
                }
            }
        }
        crate::api::system::cascade_refresh_envs_for_pool_entry(&state, &row.id).await;
    }
    Ok(Json(json!({
        "id": row.id,
        "models": models,
        "modelDetails": model_details,
        "modelsUpdatedAt": now,
        "modelsStale": false,
        "syncedProfiles": synced_profiles,
    })))
}

/// `POST /api/v1/api-pool/fetch-models`：以传入 apiKey（+ baseUrl 或
/// vendorId/endpointId 解析地址）复用 `profiles::fetch_models`。
pub async fn fetch_models_for_pool(
    State(state): State<AppState>,
    body: Option<Json<PoolProbeRequest>>,
) -> Result<Json<Value>, ApiError> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    proxy_fetch_models(state, None, &req).await
}

/// `POST /api/v1/api-pool/{id}/test`：解密已存 key 复用 `profiles::test_endpoint`。
pub async fn test_entry_endpoint(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<PoolProbeRequest>>,
) -> Result<Json<Value>, ApiError> {
    let row = get_pool_entry_or_404(&state, &id)?;
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let presets = load_vendor_presets(&state.config.data_dir);
    let probe = build_probe_request(&state, Some(&row), &req, &presets)?;
    let Json(resp) = profiles::test_endpoint(State(state), Json(probe)).await?;
    let value = serde_json::to_value(resp).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(value))
}

// --- quota ------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshEntryQuotaRequest {
    #[serde(default, alias = "urlOverride")]
    pub quota_url_override: Option<String>,
}

pub(super) const QUOTA_URL_OVERRIDE_ENV: &str = "CODINGHUB_API_POOL_QUOTA_URL_OVERRIDE";

pub(super) fn quota_provider_hint(entry: &ApiPoolRow, presets: &[VendorPresetFile]) -> Option<String> {
    if let Some(vendor) = find_vendor(presets, &entry.vendor_id) {
        if let Some(variant) = resolve_variant(vendor, &entry.endpoint_id) {
            for binding in [variant.pi.as_ref(), variant.codex.as_ref()] {
                if let Some(pid) = binding.and_then(|b| b.provider_id.clone()) {
                    let pid = pid.trim().to_string();
                    if !pid.is_empty() {
                        return Some(pid);
                    }
                }
            }
        }
    }
    let provider = entry.provider.trim();
    (!provider.is_empty()).then(|| provider.to_string())
}

/// 阶段 137 契约 5：池条目查额核心（调用方须已持有该条目的 `in_flight`
/// 守卫，与批量刷新共享同一去重集合）。两种失败形态（`Err` 与
/// `Ok{error, windows:[]}`）统一经
/// [`crate::quota::merge_quota_result_preserving_old`] 保旧：旧快照有非空
/// windows 时保留旧 windows 与旧 updatedAt、仅更新 error 后落盘。
fn validate_loopback_quota_url_override(raw: &str) -> Result<String, ApiError> {
    let parsed = url::Url::parse(raw)
        .map_err(|_| ApiError::bad_request("quotaUrlOverride 必须是有效的本机 http(s) 地址"))?;
    let host_ok = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1" | "[::1]"));
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !host_ok
    {
        return Err(ApiError::bad_request("quotaUrlOverride 仅允许无凭据的本机地址 (127.0.0.1 / ::1 / localhost)"));
    }
    Ok(raw.to_string())
}

pub(crate) async fn refresh_entry_quota_locked(
    state: &AppState,
    id: &str,
    url_override: Option<String>,
) -> Result<Json<QuotaSnapshot>, ApiError> {
    let row = get_pool_entry_or_404(state, id)?;
    let previous: Option<QuotaSnapshot> = row
        .quota_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());
    let api_key = decrypt_pool_key(state, &row)?;
    let presets = load_vendor_presets(&state.config.data_dir);
    let provider_hint = quota_provider_hint(&row, &presets);
    let raw_override = url_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            non_empty_env_path(QUOTA_URL_OVERRIDE_ENV)
                .map(|p| p.to_string_lossy().trim().to_string())
                .filter(|s| !s.is_empty())
        });
    let override_url = match raw_override {
        Some(u) => Some(validate_loopback_quota_url_override(&u)?),
        None => None,
    };
    let result = crate::quota::fetch_api_pool_entry_quota(
        state.oauth.quota_http_client(),
        &api_key,
        Some(&row.base_url),
        provider_hint.as_deref(),
        override_url.as_deref(),
        chrono::Utc::now().to_rfc3339(),
    )
    .await;
    let snapshot = crate::quota::merge_quota_result_preserving_old(previous.as_ref(), result);
    let quota_json =
        serde_json::to_string(&snapshot).map_err(|e| ApiError::internal(e.to_string()))?;
    state.db.set_api_pool_quota_json(&row.id, Some(&quota_json))?;
    Ok(Json(snapshot))
}

pub(super) async fn refresh_entry_quota_inner(
    state: &AppState,
    id: &str,
    url_override: Option<String>,
) -> Result<Json<QuotaSnapshot>, ApiError> {
    // 阶段 137 契约 5：与批量刷新共享 `in_flight` 去重——同一条目正在被批量
    // 或单项查询时，单项不再重复发外部请求，等在途轮次落盘后直接回读现态
    // 快照（在途轮次把旧值保住了的，现态即保旧后的快照）。
    let runtime = super::usage::usage_runtime_for(state);
    let in_flight_key = format!("pool:{id}");
    let Some(_in_flight_guard) = runtime.try_acquire_in_flight_guard(&in_flight_key) else {
        super::usage::wait_for_in_flight_release(&runtime, &in_flight_key).await;
        let row = get_pool_entry_or_404(state, id)?;
        if let Some(snapshot) = row
            .quota_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<QuotaSnapshot>(s).ok())
        {
            return Ok(Json(snapshot));
        }
        return Ok(Json(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("额度正在刷新中，请稍后重试".to_string()),
            updated_at: chrono::Utc::now().to_rfc3339(),
        }));
    };
    // 单项尝试同样计入上次尝试时间（不论成败）：紧随其后的自动刷新据此跳过。
    runtime.record_attempt(&in_flight_key);
    refresh_entry_quota_locked(state, id, url_override).await
}

/// `GET /api/v1/api-pool/{id}/quota`：单条目单次查额、落盘快照并返回。
pub async fn get_entry_quota(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<QuotaSnapshot>, ApiError> {
    refresh_entry_quota_inner(&state, &id, None).await
}

/// `POST /api/v1/api-pool/{id}/quota`：刷新单条目查额、落盘快照并返回。
pub async fn refresh_entry_quota(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<RefreshEntryQuotaRequest>>,
) -> Result<Json<QuotaSnapshot>, ApiError> {
    let url_override = body.and_then(|Json(r)| r.quota_url_override);
    refresh_entry_quota_inner(&state, &id, url_override).await
}

#[cfg(test)]
mod c2080_tests {
    use super::*;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

    #[test]
    fn quota_url_override_rejects_external_lookalike_and_credentialed_urls() {
        for ok in ["http://127.0.0.1:8080/q", "http://localhost:9000/q", "http://[::1]:8080/q"] { assert!(validate_loopback_quota_url_override(ok).is_ok(), "expected ok: {ok}"); }
        for bad in ["https://evil.example/q", "http://127.0.0.1.evil.com/q", "http://user:pass@127.0.0.1:8080/q", "http://user@localhost:8080/q", "ftp://127.0.0.1/q"] {
            assert!(validate_loopback_quota_url_override(bad).is_err(), "expected err: {bad}");
        }
    }

    #[tokio::test]
    async fn refresh_entry_quota_rejects_bad_override_with_zero_requests_and_persists_no_leaks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::AppConfig::resolve(Some(dir.path().to_path_buf()), None, "127.0.0.1".into(), 0, None, Vec::new()).unwrap();
        let state = crate::init_panel_state(cfg, false).unwrap();
        let key = "user_Test+Key/99";
        let enc = state.crypto.encrypt(key.as_bytes()).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let row = ApiPoolRow {
            id: "cc-c2080".into(), name: "cc".into(), vendor_id: "commandcode".into(),
            endpoint_id: "goat".into(), provider: "commandcode".into(),
            base_url: "https://api.commandcode.ai/provider".into(), custom_urls_json: "{}".into(),
            encrypted_api_key: enc, models_json: "[]".into(), created_at: now.clone(), updated_at: now,
            quota_json: None, models_updated_at: None, models_stale: false, model_details_json: None,
        };
        state.db.insert_api_pool_entry(&row).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = axum::Router::new().fallback(axum::routing::any(move || {
            let h = Arc::clone(&hits_c);
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                (axum::http::StatusCode::UNAUTHORIZED, r#"{"error":"user_Test%2BKey%2F99 user_Test+Key\/99 user_Test leak@example.com","userId":"usr_99"}"#)
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

        for bad in [
            "https://evil.example/x".to_string(),
            "http://127.0.0.1.evil.com/x".to_string(),
            format!("http://user:pass@{addr}/x"),
        ] {
            let err = refresh_entry_quota_locked(&state, "cc-c2080", Some(bad)).await;
            assert!(err.is_err());
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0, "rejected override must send 0 requests");

        let resp = refresh_entry_quota_locked(&state, "cc-c2080", Some(format!("http://{addr}"))).await.unwrap().0;
        let stored = state.db.get_api_pool_entry("cc-c2080").unwrap().unwrap().quota_json.unwrap_or_default();
        let combined = format!("{} | {}", resp.error.as_deref().unwrap_or(""), stored);
        for forbidden in ["user_Test", "leak@example.com", "usr_99", "%2B", "\\/"] {
            assert!(!combined.contains(forbidden), "leaked {forbidden} in {combined}");
        }
        assert!(combined.contains("HTTP 401"));
        srv.abort();
    }

    #[tokio::test]
    async fn c2080_vendor_errors_kimi_used_fallback_and_strict_cc_host() {
        use axum::{http::StatusCode, routing::get, Router};
        use crate::vendor_query::{fetch_commandcode_vendor_quota, fetch_kimi_coding_vendor_quota_at, is_commandcode_base_url, parse_deepseek_balance_quota, parse_moonshot_balance_quota};
        assert!(is_commandcode_base_url("https://api.commandcode.ai/provider") && is_commandcode_base_url("https://api.commandcode.ai:443/provider"));
        for bad in ["http://api.commandcode.ai/provider", "https://api.commandcode.ai:8443/provider", "https://u:p@api.commandcode.ai/provider", "https://api.commandcode.ai.evil.com/provider"] {
            assert!(!is_commandcode_base_url(bad), "should reject {bad}");
        }
        let su = crate::vendor_query::parse_kimi_code_usage_quota(&serde_json::json!({"usage":{"limit":"100","used":"35","resetTime":"2026-12-30T00:00:00.000Z"}}), None, "t".into());
        assert_eq!((su.windows.len(), su.windows[0].remaining_percent), (1, 65));
        let sl = crate::vendor_query::parse_kimi_code_usage_quota(&serde_json::json!({"usage":{"limit":"100","resetTime":"2026-12-30T00:00:00.000Z"}}), None, "t".into());
        assert!(sl.windows.is_empty() && sl.error.as_deref() == Some("读不到额度（接口返回为空）"));
        let merged = crate::quota::merge_quota_snapshot_preserving_old(Some(&su), crate::vendor_query::parse_kimi_code_usage_quota(&serde_json::json!({}), None, "t1".into()));
        assert_eq!((merged.windows.len(), merged.windows[0].remaining_percent, merged.error.as_deref()), (1, 65, Some("读不到额度（接口返回为空）")));
        let leak = r#"user_Test%2BKey%2F99 user_Test+Key\/99 user_Test leak@example.com userId=usr_99"#;
        assert_eq!(parse_deepseek_balance_quota(&serde_json::json!({"error":{"message":leak}}), "t".into()).error.as_deref(), Some("余额接口返回错误"));
        assert_eq!(parse_moonshot_balance_quota(&serde_json::json!({"error":{"message":leak}}), "t".into()).error.as_deref(), Some("余额接口返回错误"));
        let app = Router::new()
            .route("/cc/v1/billing/credits", get(|| async { (StatusCode::UNAUTHORIZED, r#"{"error":"user_Test%2BKey%2F99 user_Test+Key\/99 user_Test leak@example.com","userId":"usr_99"}"#) }))
            .route("/cc/v1/billing/subscriptions", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, r#"{"email":"leak@example.com","userId":"usr_99"}"#) }))
            .route("/k401", get(|| async { (StatusCode::UNAUTHORIZED, r#"{"error":"user_Test%2BKey%2F99 user_Test+Key\/99 user_Test leak@example.com","userId":"usr_99"}"#) }))
            .route("/k500", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, r#"{"email":"leak@example.com","userId":"usr_99"}"#) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let http = reqwest::Client::new();
        let snaps = [
            fetch_commandcode_vendor_quota(&http, "user_Test+Key/99", Some(&format!("http://{addr}/cc")), "t".into()).await.unwrap(),
            fetch_kimi_coding_vendor_quota_at(&http, &format!("http://{addr}/k401"), "user_Test+Key/99", "t".into()).await.unwrap(),
            fetch_kimi_coding_vendor_quota_at(&http, &format!("http://{addr}/k500"), "user_Test+Key/99", "t".into()).await.unwrap(),
        ];
        for (snap, want) in snaps.iter().zip(["HTTP 401", "HTTP 401", "HTTP 500"]) {
            let err = snap.error.as_deref().unwrap_or("");
            assert!(err.contains(want), "err={err}");
            for bad in ["user_Test", "leak@example.com", "usr_99", "%2B", "\\/"] { assert!(!err.contains(bad), "leaked {bad} in {err}"); }
        }
        srv.abort();
    }
}
