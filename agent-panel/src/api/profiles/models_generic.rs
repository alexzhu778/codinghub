use super::*;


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
        // Stage 165 (B2): 严格按 `(agent, env_dir)` 读模型，彻底移除向宿主
        // `~/.kimi-code` 的回落分支；空副本目录必须返回 `[]`，严禁填充推荐表。
        if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
            if let Some(resolved) = resolve_account_dir(AgentKind::Kimi, &payload, user_home) {
            let (dir, is_host_default) = resolved.unwrap_or_else(|_| {
                (
                    crate::providers::kimi::KimiProvider::resolve_live_dir(user_home),
                    true,
                )
            });
            let dir_models = std::fs::read_to_string(
                dir.join(crate::providers::kimi::CONFIG_FILE_KEY),
            )
            .ok()
            .map(|toml_str| {
                kimi_models_from_config_toml(&toml_str)
                    .into_iter()
                    .map(|cfg| cfg.option)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
            if !is_host_default {
                // 非原生副本目录严格隔离：只认该目录自身 config.toml，绝不回落宿主或内置表。
                return Ok(dir_models);
            }
            if !dir_models.is_empty() {
                return Ok(dir_models);
            }
                return Ok(Vec::new());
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
    if agent == AgentKind::Grok {
        // Stage 165 (B2): 严格按 `(agent, env_dir)` 读取 Grok 目录自身
        // `config.toml`，非原生空副本必须返回 `[]`，严禁回落宿主 `~/.grok` 或内置表。
        if let Ok(payload) = decrypt_row_payload_with(crypto, row) {
            if let Some(resolved) = resolve_account_dir(AgentKind::Grok, &payload, user_home) {
            let (dir, is_host_default) = resolved.unwrap_or_else(|_| (user_home.join(".grok"), true));
            let dir_models = grok_dir_config_models(&dir);
            if !is_host_default {
                return Ok(dir_models);
            }
            if !dir_models.is_empty() {
                return Ok(dir_models);
            }
            if !crate::providers::grok::GrokProvider::account_dir_is_configured(&dir) {
                return Ok(Vec::new());
            }
                return Ok(persisted.unwrap_or_default());
            }
        }
        let from_host = grok_dir_config_models(&user_home.join(".grok"));
        if !from_host.is_empty() {
            return Ok(from_host);
        }
        return Ok(persisted.unwrap_or_default());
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
#[allow(dead_code)]
pub(super) fn kimi_account_dir_models(
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> Option<Vec<RuntimeModelOption>> {
    let payload = decrypt_row_payload_with(crypto, row).ok()?;
    let resolved = resolve_account_dir(AgentKind::Kimi, &payload, user_home)?;
    let (dir, _is_host_default) = resolved.ok()?;
    let Ok(toml_str) =
        std::fs::read_to_string(dir.join(crate::providers::kimi::CONFIG_FILE_KEY))
    else {
        return Some(Vec::new());
    };
    Some(
        kimi_models_from_config_toml(&toml_str)
            .into_iter()
            .map(|cfg| cfg.option)
            .collect(),
    )
}


/// 零网络读取宿主 Kimi CLI `config.toml` 的 `[models]` 表（缺文件/坏 TOML
/// 返回空 Vec，由调用方回落下一来源）。
pub(super) fn kimi_host_config_models(user_home: &FsPath) -> Vec<RuntimeModelOption> {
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


pub(super) fn refresh_rotate_snapshot_best_effort(state: &AppState) {
    if let Err(err) = crate::api::system::write_rotate_capabilities_snapshot(state) {
        tracing::warn!("rotate-capabilities snapshot refresh failed: {err}");
    }
}


// ==================== Stage-049: Pi/OMP 全局运行配置 ====================

/// Stage-049: hard cap for the Pi-family global `enabledModels` list. The
/// editor must surface `已启用模型（X / 10）`; over-limit PUTs are rejected
/// with a "先移除再添加" hint.
pub const MAX_GLOBAL_ENABLED_MODELS: usize = 10;


pub fn decrypt_row_payload(state: &AppState, row: &ProfileRow) -> Result<SecretPayload, ApiError> {
    decrypt_row_payload_with(&state.crypto, row)
}


/// Crypto-only decryption (no `AppState` needed) shared by
/// `decrypt_row_payload` and the I-051 model resolution chain.
pub(crate) fn decrypt_row_payload_with(
    crypto: &CryptoService,
    row: &ProfileRow,
) -> Result<SecretPayload, ApiError> {
    let encoded = std::str::from_utf8(&row.encrypted_payload)
        .map_err(|e| ApiError::internal(format!("corrupted encrypted payload utf8: {e}")))?;
    crypto
        .decrypt_json::<SecretPayload>(encoded)
        .map_err(|e| ApiError::internal(format!("failed to decrypt profile payload: {e}")))
}


pub(super) fn validate_probe_base_url(raw: &str) -> Result<String, ApiError> {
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


pub(super) fn redact_secret(text: &str, api_key: Option<&str>) -> String {
    let Some(key) = api_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return text.to_string();
    };
    text.replace(key, "***")
}


pub(super) struct ResolvedProbeInput {
    pub(super) api_key: Option<String>,
    pub(super) provider_options: HashMap<String, String>,
    pub(super) validated_base: String,
}


/// `(scheme, host, port)` origin triple for probe URL comparisons; the port
/// falls back to the scheme's known default so `https://h` and
/// `https://h:443` compare equal.
pub(super) fn probe_url_origin(raw: &str) -> Option<(String, String, Option<u16>)> {
    let parsed = url::Url::parse(raw).ok()?;
    Some((
        parsed.scheme().to_ascii_lowercase(),
        parsed.host_str()?.to_ascii_lowercase(),
        parsed.port_or_known_default(),
    ))
}


pub(super) fn same_probe_origin(a: &str, b: &str) -> bool {
    match (probe_url_origin(a), probe_url_origin(b)) {
        (Some(oa), Some(ob)) => oa == ob,
        _ => false,
    }
}


/// B5-04 same-origin guard for probes that reuse a stored profile key: the
/// probe targets must share an origin with the profile's stored `base_url`
/// or the platform's official default endpoint. Supplying a fresh key in
/// the request bypasses the guard entirely.
pub(super) fn guard_reused_key_probe_origin(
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
pub(super) const MAX_PROBE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;


pub(super) fn push_probe_body_chunk(buf: &mut Vec<u8>, chunk: &[u8]) -> Result<(), ApiError> {
    if buf.len() + chunk.len() > MAX_PROBE_RESPONSE_BYTES {
        return Err(ApiError::bad_request(format!(
            "探测响应体超过 4 MiB 上限（{MAX_PROBE_RESPONSE_BYTES} bytes），已中止读取"
        )));
    }
    buf.extend_from_slice(chunk);
    Ok(())
}


pub(super) async fn read_probe_body_limited(mut resp: reqwest::Response) -> Result<Vec<u8>, ApiError> {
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
pub(super) fn build_probe_http_client(timeout: Duration) -> Result<reqwest::Client, ApiError> {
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


pub(super) fn resolve_probe_input(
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


pub(crate) async fn fetch_models_unfiltered(State(state): State<AppState>, Json(req): Json<TestEndpointRequest>) -> Result<Json<FetchModelsResponse>, ApiError> { fetch_models_inner(state, req, false).await }
pub async fn fetch_models(State(state): State<AppState>, Json(req): Json<TestEndpointRequest>) -> Result<Json<FetchModelsResponse>, ApiError> { fetch_models_inner(state, req, true).await }
async fn fetch_models_inner(state: AppState, req: TestEndpointRequest, filter_by_agent: bool) -> Result<Json<FetchModelsResponse>, ApiError> {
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
                    let (raw_models, raw_details) = extract_all_models_with_details(&body_bytes, true);
                    let (models, model_details): (Vec<String>, Vec<FetchedModelDetail>) = if filter_by_agent { raw_models.into_iter().zip(raw_details).filter(|(_, d)| crate::vendor_query::model_supports_agent(req.agent, &d.supported_endpoints)).unzip() } else { (raw_models, raw_details) };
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
                    let message = if crate::vendor_query::is_model_not_in_plan_error(code, &body_bytes) { crate::vendor_query::MODEL_NOT_IN_PLAN_MESSAGE } else { "鉴权被拒绝（HTTP 401/403），请检查 API Key 或鉴权方式" }.to_string();
                    return Ok(Json(FetchModelsResponse { ok: false, status_code: Some(code), latency_ms, endpoint_url: safe_url, message, models: Vec::new(), model_details: Vec::new() }));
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
        let message = if crate::vendor_query::is_model_not_in_plan_error(code, &body_bytes) { crate::vendor_query::MODEL_NOT_IN_PLAN_MESSAGE } else { "端点可达但鉴权被拒绝（HTTP 401/403），请检查 API Key 或鉴权模式" }.to_string();
        TestEndpointResponse { ok: false, status_code: Some(code), latency_ms, endpoint_url: safe_endpoint_url, message, models_sample: Vec::new(), models: Vec::new() }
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
