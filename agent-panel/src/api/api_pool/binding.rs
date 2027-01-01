use super::*;

/// `GET /api/v1/system/vendor-presets` 已移至 `api::vendors`（合并读取 +
/// `userDefined` / `inUse`，见 `vendors::list_vendor_presets`）。

// ===========================================================================
// B. api_pool 视图与通用小工具
// ===========================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CustomUrls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<String>,
}

pub(super) fn normalize_custom_urls(mut urls: CustomUrls) -> CustomUrls {
    urls.anthropic = urls
        .anthropic
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    urls.openai = urls
        .openai
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    urls
}

pub(crate) fn parse_custom_urls_json(raw: &str) -> CustomUrls {
    let parsed: CustomUrls = serde_json::from_str(raw).unwrap_or_default();
    normalize_custom_urls(parsed)
}

pub(super) fn custom_urls_for_view(urls: &CustomUrls) -> Option<CustomUrls> {
    if urls.anthropic.is_none() && urls.openai.is_none() {
        None
    } else {
        Some(urls.clone())
    }
}

pub(super) fn dedup_models(models: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in models {
        let m = m.trim().to_string();
        if !m.is_empty() && !out.contains(&m) {
            out.push(m);
        }
    }
    out
}

pub(crate) const COMMANDCODE_CLAUDE_FORBIDDEN_MSG: &str = "Command Code 上不能用 Claude 模型，会耗尽额度";

pub(crate) fn is_commandcode_claude_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("claude-") || m.starts_with("anthropic/claude-")
}

pub(crate) fn validate_commandcode_profile(model: Option<&str>, opts: &HashMap<String, String>) -> Result<(), ApiError> {
    if !opts.get("presetId").is_some_and(|v| v.trim().eq_ignore_ascii_case("commandcode")) { return Ok(()); }
    let bad = model.is_some_and(is_commandcode_claude_model) || ["claudeOpusModel","claudeSonnetModel","claudeHaikuModel","claudeFableModel","claudeSmallFastModel","claudeSubagentModel","subagentModel"].iter().any(|k| opts.get(*k).is_some_and(|v| is_commandcode_claude_model(v)));
    if bad { return Err(ApiError::bad_request(COMMANDCODE_CLAUDE_FORBIDDEN_MSG)); }
    Ok(())
}

pub(crate) fn validate_commandcode_runtime(state: &AppState, row: &crate::db::ProfileRow, settings: &crate::models::ProfileRuntimeSettings) -> Result<(), ApiError> {
    if !matches!(row.summary.agent, AgentKind::Claude | AgentKind::Codex) || row.summary.auth_kind != AuthKind::ApiKey { return Ok(()); }
    let payload = profiles::decrypt_row_payload(state, row)?;
    if !payload.provider_options.get("presetId").is_some_and(|v| v.trim().eq_ignore_ascii_case("commandcode")) { return Ok(()); }
    let bad = settings.default_model.as_deref().is_some_and(is_commandcode_claude_model) || settings.subagent_model.as_deref().is_some_and(is_commandcode_claude_model) || settings.enabled_models.as_deref().is_some_and(|l| l.iter().any(|m| is_commandcode_claude_model(&m.id))) || settings.model_thinking_levels.keys().any(|k| is_commandcode_claude_model(k));
    if bad { return Err(ApiError::bad_request(COMMANDCODE_CLAUDE_FORBIDDEN_MSG)); }
    Ok(())
}

pub(super) fn is_commandcode_excluded_model(vendor_id: &str, model_id: &str) -> bool {
    vendor_id.trim().eq_ignore_ascii_case("commandcode") && is_commandcode_claude_model(model_id)
}

pub(super) fn entry_models(row: &ApiPoolRow) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&row.models_json)
        .unwrap_or_default()
        .into_iter()
        .filter(|id| !is_commandcode_excluded_model(&row.vendor_id, id))
        .collect()
}

/// Unified per-agent model filter (I-638 / I-641):
/// excludes Command Code `claude-` / `anthropic/claude-` models, filters by
/// `supported_endpoints` compatibility for `agent`, and falls back to
/// `fallback_default` if the filtered list is empty.
pub(crate) fn filter_models_for_agent(
    vendor_id: &str,
    agent: AgentKind,
    details: &[ModelDetailView],
    fallback_default: Option<&str>,
) -> Vec<ModelDetailView> {
    let mut out: Vec<ModelDetailView> = details
        .iter()
        .filter(|d| {
            !is_commandcode_excluded_model(vendor_id, &d.id)
                && crate::vendor_query::model_supports_agent(agent, &d.supported_endpoints)
        })
        .cloned()
        .collect();
    if out.is_empty() {
        if let Some(def) = fallback_default.map(str::trim).filter(|s| !s.is_empty()) {
            if !is_commandcode_excluded_model(vendor_id, def) {
                out.push(ModelDetailView {
                    id: def.to_string(),
                    reasoning_levels: None,
                    supported_endpoints: Vec::new(),
                });
            }
        }
    }
    out
}

/// 池条目逐模型思考等级明细视图（阶段 137 S1，I-284）：与 `models` 同序，
/// `reasoningLevels = null` 表示上游与兜底表均未提供。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ModelDetailView {
    pub id: String,
    pub reasoning_levels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_endpoints: Vec<String>,
}

/// 规范化思考等级列表：trim、lowercase、保序去重；全空返回 `None`。
pub(super) fn normalize_reasoning_levels(levels: &[String]) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for level in levels {
        let normalized = level.trim().to_ascii_lowercase();
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// 对应 vendor TOML `[reasoning_levels]` 兜底：先精确匹配模型 id，
/// 再剥离 `[1m]`/`[1M]` 一类上下文后缀后匹配（大小写不敏感）。
pub(super) fn vendor_reasoning_levels(
    vendor_id: &str,
    model_id: &str,
    presets: &[VendorPresetFile],
) -> Option<Vec<String>> {
    let table = find_vendor(presets, vendor_id)?.reasoning_levels.as_ref()?;
    let model_id = model_id.trim();
    if model_id.is_empty() {
        return None;
    }
    let stripped = model_id
        .split('[')
        .next()
        .map(str::trim)
        .unwrap_or(model_id);
    for candidate in [model_id, stripped] {
        if let Some(levels) = table.get(candidate) {
            return normalize_reasoning_levels(levels);
        }
        if let Some((_, levels)) = table
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(candidate))
        {
            return normalize_reasoning_levels(levels);
        }
    }
    None
}

/// 池条目模型明细：优先已落盘 `model_details_json`（老库无此列/未落盘时
/// 按 `models` + vendor 兜底表构造），与 `models`严格同序；
/// 上游/已存等级缺失（`null`/空）时用兜底表补齐，仍无则为 `null`。
pub(super) fn entry_model_details(row: &ApiPoolRow, presets: &[VendorPresetFile]) -> Vec<ModelDetailView> {
    let models = entry_models(row);
    let stored_vec: Vec<ModelDetailView> = row
        .model_details_json
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<ModelDetailView>>(raw).ok())
        .unwrap_or_default();
    let stored: std::collections::HashMap<String, (Option<Vec<String>>, Vec<String>)> = stored_vec
        .iter()
        .map(|d| (d.id.clone(), (d.reasoning_levels.clone(), d.supported_endpoints.clone())))
        .collect();
    let mut ids: Vec<String> = Vec::new();
    for id in stored_vec.into_iter().map(|d| d.id).chain(models.into_iter()) {
        if !id.is_empty() && !is_commandcode_excluded_model(&row.vendor_id, &id) && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids.into_iter()
        .map(|id| {
            let entry = stored.get(&id);
            let reasoning_levels = entry
                .and_then(|(levels, _)| levels.as_ref().and_then(|v| normalize_reasoning_levels(v)))
                .or_else(|| vendor_reasoning_levels(&row.vendor_id, &id, presets));
            let supported_endpoints = entry
                .map(|(_, eps)| eps.clone())
                .unwrap_or_default();
            ModelDetailView {
                id,
                reasoning_levels,
                supported_endpoints,
            }
        })
        .collect()
}

pub(super) fn managed_marker(pool_id: &str) -> String {
    format!("managed-by: api-pool:{pool_id}")
}

/// `notes` 是否引用指定池条目（标记后紧跟的字符不得为 id 合法字符，防前缀误配）。
pub(super) fn notes_references_pool(notes: Option<&str>, pool_id: &str) -> bool {
    let Some(notes) = notes else { return false };
    let marker = managed_marker(pool_id);
    let mut search_from = 0;
    while let Some(pos) = notes[search_from..].find(&marker) {
        let end = search_from + pos + marker.len();
        let next_ok = notes[end..]
            .chars()
            .next()
            .map(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(true);
        if next_ok {
            return true;
        }
        search_from = search_from + pos + 1;
    }
    false
}

/// 从 `notes` 中提取全部 `managed-by: api-pool:<id>` 引用的池 id。
pub(super) fn pool_ids_from_notes(notes: Option<&str>) -> Vec<String> {
    let Some(notes) = notes else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    for prefix in ["managed-by: api-pool:", "managed-by:api-pool:"] {
        let mut from = 0;
        while let Some(pos) = notes[from..].find(prefix) {
            let start = from + pos + prefix.len();
            let id: String = notes[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let id_len = id.len();
            if !id.is_empty() && !out.contains(&id) {
                out.push(id);
            }
            from = start + id_len;
        }
    }
    out
}

pub(super) fn pool_id_is_managed(notes: Option<&str>) -> bool {
    !pool_ids_from_notes(notes).is_empty()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiPoolEntryView {
    pub id: String,
    pub name: String,
    pub vendor_id: String,
    pub endpoint_id: String,
    pub provider: String,
    pub base_url: String,
    pub custom_urls: Option<CustomUrls>,
    pub key_masked: String,
    pub models: Vec<String>,
    /// 阶段 137 S1（I-284）：逐模型思考等级明细，与 `models` 同序。
    pub model_details: Vec<ModelDetailView>,
    pub models_updated_at: Option<String>,
    pub models_stale: bool,
    pub created_at: String,
    pub updated_at: String,
    pub bound_agents: Vec<String>,
    pub quota: Option<QuotaSnapshot>,
}

pub(super) fn decrypt_pool_key(state: &AppState, row: &ApiPoolRow) -> Result<String, ApiError> {
    let bytes = state
        .crypto
        .decrypt(&row.encrypted_api_key)
        .map_err(|e| ApiError::internal(format!("解密 API 账号池密钥失败: {e}")))?;
    String::from_utf8(bytes).map_err(|_| ApiError::internal("API 账号池密钥不是有效 UTF-8"))
}

pub(super) fn key_masked(state: &AppState, row: &ApiPoolRow) -> String {
    match decrypt_pool_key(state, row) {
        Ok(plain) => mask_secret(&plain),
        Err(_) => "****".to_string(),
    }
}

/// 阶段 137 S1（T575）：API 池支持范围 = 仅 `claude` / `codex` / `pi`。
/// 引用统计、编辑/删除校验、模型刷新同步、池更新同步全部统一走该判定，
/// `omp`/`kimi`/`copilot`/`muse`/`grok` 等其他 agent 的旧受管卡不删除、
/// 只是不再计入，也绝不再导致 409（I-287）。
pub fn is_agent_supported_for_pool(agent: AgentKind) -> bool {
    matches!(agent, AgentKind::Claude | AgentKind::Codex)
}

/// 受管卡共用过滤：`notes` 引用指定池条目且 agent 属于池支持范围。
pub(crate) fn managed_profiles_for_pool<'a>(
    profiles: &'a [ProfileSummary],
    pool_id: &str,
) -> Vec<&'a ProfileSummary> {
    profiles
        .iter()
        .filter(|p| {
            is_agent_supported_for_pool(p.agent)
                && notes_references_pool(p.notes.as_deref(), pool_id)
        })
        .collect()
}

pub(super) fn bound_agents_for(pool_id: &str, profiles: &[ProfileSummary]) -> Vec<String> {
    let mut agents = BTreeSet::new();
    for p in managed_profiles_for_pool(profiles, pool_id) {
        agents.insert(p.agent.as_str().to_string());
    }
    agents.into_iter().collect()
}

pub(super) fn build_entry_views(
    state: &AppState,
    entries: &[ApiPoolRow],
) -> Result<Vec<ApiPoolEntryView>, ApiError> {
    let profiles = state.db.list_profiles(None)?;
    let presets = load_vendor_presets(&state.config.data_dir);
    Ok(entries
        .iter()
        .map(|row| ApiPoolEntryView {
            id: row.id.clone(),
            name: row.name.clone(),
            vendor_id: row.vendor_id.clone(),
            endpoint_id: row.endpoint_id.clone(),
            provider: row.provider.clone(),
            base_url: row.base_url.clone(),
            custom_urls: custom_urls_for_view(&parse_custom_urls_json(&row.custom_urls_json)),
            key_masked: key_masked(state, row),
            models: entry_models(row),
            model_details: entry_model_details(row, &presets),
            models_updated_at: row.models_updated_at.clone(),
            models_stale: row.models_stale,
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
            bound_agents: bound_agents_for(&row.id, &profiles),
            quota: row
                .quota_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok()),
        })
        .collect())
}

pub(super) fn build_entry_view(state: &AppState, row: &ApiPoolRow) -> Result<ApiPoolEntryView, ApiError> {
    Ok(build_entry_views(state, std::slice::from_ref(row))?
        .into_iter()
        .next()
        .expect("single entry view"))
}

pub(super) fn get_pool_entry_or_404(state: &AppState, id: &str) -> Result<ApiPoolRow, ApiError> {
    state
        .db
        .get_api_pool_entry(id)?
        .ok_or_else(|| ApiError::not_found(format!("api pool entry {id} not found")))
}

// ===========================================================================
// 预设解析：(vendor_id, endpoint_id) × agent → binding
// ===========================================================================

pub(super) fn trimmed_opt(value: &Option<String>) -> Option<String> {
    value
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn find_vendor<'a>(
    presets: &'a [VendorPresetFile],
    vendor_id: &str,
) -> Option<&'a VendorPresetFile> {
    let needle = vendor_id.trim().to_ascii_lowercase();
    presets.iter().find(|v| v.id == needle)
}

/// 端点为空取首个变体；非空须精确命中（大小写不敏感），否则 `None`。
pub(super) fn resolve_variant<'a>(
    vendor: &'a VendorPresetFile,
    endpoint_id: &str,
) -> Option<&'a VendorVariantFile> {
    let needle = endpoint_id.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return vendor.variants.first();
    }
    vendor
        .variants
        .iter()
        .find(|v| v.id.to_ascii_lowercase() == needle)
}

pub(super) fn binding_for_group<'a>(
    variant: &'a VendorVariantFile,
    group: &str,
) -> Option<&'a VendorBindingFile> {
    match group {
        "claude" => variant.claude.as_ref(),
        "codex" => variant.codex.as_ref(),
        "pi" => variant.pi.as_ref(),
        _ => variant.generic.as_ref(),
    }
}

pub(super) fn protocol_group_for_agent(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Pi => "pi",
        _ => "generic",
    }
}

pub(super) fn ensure_agent_supported_for_pool(agent: AgentKind) -> Result<(), ApiError> {
    if !is_agent_supported_for_pool(agent) {
        return Err(ApiError::bad_request(format!(
            "{agent} 不支持第三方 API 注入"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedBinding {
    pub(super) base_url: String,
    pub(super) default_model: String,
    pub(super) binding: VendorBindingFile,
}

pub(crate) fn resolve_entry_binding(
    entry: &ApiPoolRow,
    agent: AgentKind,
    presets: &[VendorPresetFile],
) -> Result<ResolvedBinding, ApiError> {
    ensure_agent_supported_for_pool(agent)?;
    let vendor_id = entry.vendor_id.trim().to_ascii_lowercase();
    let vendor = find_vendor(presets, &vendor_id)
        .ok_or_else(|| ApiError::bad_request(format!("未知供应商 {vendor_id}")))?;
    let custom = parse_custom_urls_json(&entry.custom_urls_json);

    // C568-reply：kimi/grok/copilot/muse 对预设供应商无预设地址，只有 custom 可选。
    if matches!(
        agent,
        AgentKind::Kimi | AgentKind::Grok | AgentKind::Copilot | AgentKind::Muse
    ) {
        if vendor_id != "custom" {
            return Err(ApiError::bad_request(
                "该供应商未预设此 agent 的接入地址",
            ));
        }
        let base_url = custom
            .openai
            .clone()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ApiError::bad_request("该供应商未预设此 agent 的接入地址（customUrls.openai 为空）")
            })?;
        let variant = resolve_variant(vendor, &entry.endpoint_id)
            .ok_or_else(|| ApiError::bad_request("该供应商未预设此 agent 的接入地址"))?;
        let binding = variant.generic.clone().unwrap_or_default();
        let default_model = trimmed_opt(&Some(binding.default_model.clone()))
            .or_else(|| entry_models(entry).into_iter().next())
            .unwrap_or_default();
        return Ok(ResolvedBinding {
            base_url: base_url.trim().to_string(),
            default_model,
            binding,
        });
    }

    let group = protocol_group_for_agent(agent);
    let variant = resolve_variant(vendor, &entry.endpoint_id).ok_or_else(|| {
        ApiError::bad_request(format!(
            "供应商 {vendor_id} 不存在端点 {}",
            entry.endpoint_id
        ))
    })?;
    let binding = binding_for_group(variant, group)
        .cloned()
        .ok_or_else(|| ApiError::bad_request("该供应商未预设此 agent 的接入地址"))?;

    let base_url = if vendor_id == "custom" {
        let required = if group == "claude" {
            custom.anthropic.clone()
        } else {
            custom.openai.clone()
        };
        required
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "自定义供应商缺少 {}，无法为该 agent 生成接入地址",
                    if group == "claude" {
                        "customUrls.anthropic"
                    } else {
                        "customUrls.openai"
                    }
                ))
            })?
    } else {
        binding.base_url.trim().to_string()
    };
    // C675: Pi native-builtin variants legitimately carry an empty pi
    // base_url (Pi's builtin catalog owns the official endpoint). A user
    // custom address (customUrls.openai, or an entry base_url matching no
    // preset binding) still passes through verbatim.
    let is_pi_native_builtin = agent == AgentKind::Pi
        && binding.pi_native_builtin == Some(true)
        && binding
            .provider_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|pid| {
                crate::providers::pi::NATIVE_BUILTIN_PROVIDERS.contains(&pid)
            });
    let mut base_url = base_url;
    if base_url.is_empty() && is_pi_native_builtin {
        if let Some(custom_url) = custom
            .openai
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            base_url = custom_url.to_string();
        } else {
            let entry_url = entry.base_url.trim();
            if !entry_url.is_empty() {
                let matches_preset = [
                    variant.claude.as_ref(),
                    variant.codex.as_ref(),
                    variant.pi.as_ref(),
                    variant.generic.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|b| {
                    !b.base_url.trim().is_empty()
                        && normalize_url_for_compare(&b.base_url)
                            == normalize_url_for_compare(entry_url)
                });
                if !matches_preset {
                    base_url = entry_url.to_string();
                }
            }
        }
    }
    if base_url.is_empty() && !is_pi_native_builtin {
        return Err(ApiError::bad_request(
            "该供应商未预设此 agent 的接入地址",
        ));
    }
    let default_model = if !binding.default_model.trim().is_empty() {
        binding.default_model.trim().to_string()
    } else {
        entry_models(entry).into_iter().next().unwrap_or_default()
    };
    Ok(ResolvedBinding {
        base_url,
        default_model,
        binding,
    })
}

/// 池条目摘要 `base_url`（列表展示用）：显式值优先；custom 取 openai→anthropic；
/// 预设供应商按 codex → pi → generic → claude 首个非空绑定地址。
pub(crate) fn compute_pool_base_url(
    vendor_id: &str,
    endpoint_id: &str,
    custom: &CustomUrls,
    explicit: Option<&str>,
    presets: &[VendorPresetFile],
) -> String {
    if let Some(v) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return v.to_string();
    }
    let vendor_id_l = vendor_id.trim().to_ascii_lowercase();
    if vendor_id_l == "custom" {
        if let Some(v) = custom.openai.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return v.to_string();
        }
        if let Some(v) = custom
            .anthropic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return v.to_string();
        }
        return String::new();
    }
    let Some(vendor) = find_vendor(presets, &vendor_id_l) else {
        return String::new();
    };
    let Some(variant) = resolve_variant(vendor, endpoint_id) else {
        return String::new();
    };
    for group in ["codex", "pi", "generic", "claude"] {
        if let Some(base) = binding_for_group(variant, group)
            .map(|b| b.base_url.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return base;
        }
    }
    String::new()
}

pub(super) fn default_models_for(vendor_id: &str, endpoint_id: &str, presets: &[VendorPresetFile]) -> Vec<String> {
    let Some(vendor) = find_vendor(presets, vendor_id) else {
        return Vec::new();
    };
    let Some(variant) = resolve_variant(vendor, endpoint_id) else {
        return Vec::new();
    };
    for group in ["codex", "pi", "generic", "claude"] {
        if let Some(models) = binding_for_group(variant, group).and_then(|b| b.models.clone()) {
            let models = dedup_models(models);
            if !models.is_empty() {
                return models;
            }
        }
    }
    Vec::new()
}

pub(super) fn validate_vendor_and_endpoint(
    presets: &[VendorPresetFile],
    vendor_id: &str,
    endpoint_id: &str,
) -> Result<String, ApiError> {
    let vendor_id_l = vendor_id.trim().to_ascii_lowercase();
    let vendor = find_vendor(presets, &vendor_id_l)
        .ok_or_else(|| ApiError::bad_request(format!("未知供应商 {vendor_id_l}")))?;
    if endpoint_id.trim().is_empty() {
        return Ok(vendor
            .variants
            .first()
            .map(|v| v.id.clone())
            .unwrap_or_default());
    }
    resolve_variant(vendor, endpoint_id)
        .map(|v| v.id.clone())
        .ok_or_else(|| ApiError::bad_request(format!("供应商 {vendor_id_l} 不存在端点 {endpoint_id}")))
}

#[cfg(test)]
mod c1962_commandcode_filter_tests {
    use super::*;

    #[test]
    fn commandcode_excludes_claude_prefix_models_only_for_commandcode() {
        assert!(is_commandcode_excluded_model("commandcode", "claude-sonnet-4-5"));
        assert!(is_commandcode_excluded_model("CommandCode", "CLAUDE-haiku-4-5"));
        assert!(!is_commandcode_excluded_model("commandcode", "deepseek/deepseek-v4.1-flash"));
        assert!(!is_commandcode_excluded_model("commandcode", "gpt-5.4"));
        assert!(!is_commandcode_excluded_model("custom", "claude-sonnet-4-5"));
    }
}
