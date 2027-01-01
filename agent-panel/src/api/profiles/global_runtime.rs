use super::*;


/// Stage-049: persisted global runtime settings file under `<data_dir>`,
/// keyed by agent id (`"pi"` / `"omp"`), atomically written 0600.
pub(super) const GLOBAL_PI_FAMILY_RUNTIME_SETTINGS_FILE: &str = "pi-family-runtime-settings.json";


pub(super) fn global_pi_family_runtime_settings_path(data_dir: &FsPath) -> std::path::PathBuf {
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
/// Stage 156 (S1c): 当某 Pi 厂商的活跃 API 卡模型集合更新（API 池保存/探测）时，
/// 级联清理 `<data_dir>/pi-family-runtime-settings.json["pi"]` 中该厂商下已下线的旧模型，
/// 刷新保留模型的显示名 `label`，若 `default_model` 指向已下线模型则回落首项或清空。
/// 若从未保存过全局 Pi 配置或有效模型集为空则零写入。
pub(crate) fn prune_stale_pi_models_for_provider(
    data_dir: &FsPath,
    provider_id: &str,
    valid_model_ids: &BTreeSet<String>,
    latest_labels: &HashMap<String, String>,
) -> anyhow::Result<bool> {
    let pid = provider_id.trim();
    if pid.is_empty() || valid_model_ids.is_empty() {
        return Ok(false);
    }
    let Some(mut global) = load_global_pi_family_runtime_settings(data_dir, AgentKind::Pi) else {
        return Ok(false);
    };
    let pid_lower = pid.to_ascii_lowercase();
    let mut valid_lower: BTreeSet<String> = BTreeSet::new();
    for raw in valid_model_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        valid_lower.insert(lower.clone());
        if let Some((_, bare)) = lower.split_once('/') {
            valid_lower.insert(bare.to_string());
        } else {
            valid_lower.insert(format!("{pid_lower}/{lower}"));
        }
    }
    let mut labels_lower: HashMap<String, String> = HashMap::new();
    for (k, v) in latest_labels {
        let kt = k.trim().to_ascii_lowercase();
        let vt = v.trim();
        if kt.is_empty() || vt.is_empty() {
            continue;
        }
        labels_lower.insert(kt.clone(), vt.to_string());
        if let Some((_, bare)) = kt.split_once('/') {
            labels_lower.entry(bare.to_string()).or_insert_with(|| vt.to_string());
        } else {
            labels_lower
                .entry(format!("{pid_lower}/{kt}"))
                .or_insert_with(|| vt.to_string());
        }
    }

    let belongs_to_pid = |id: &str| -> bool {
        id.split_once('/')
            .is_some_and(|(p, _)| p.trim().eq_ignore_ascii_case(pid))
    };
    let is_valid_id = |id: &str| -> bool {
        let lower = id.trim().to_ascii_lowercase();
        if valid_lower.contains(&lower) {
            return true;
        }
        lower
            .split_once('/')
            .is_some_and(|(_, bare)| valid_lower.contains(bare))
    };

    let mut changed = false;
    if let Some(enabled) = global.enabled_models.as_mut() {
        let before_len = enabled.len();
        enabled.retain(|opt| !belongs_to_pid(&opt.id) || is_valid_id(&opt.id));
        if enabled.len() != before_len {
            changed = true;
        }
        for opt in enabled.iter_mut() {
            if !belongs_to_pid(&opt.id) {
                continue;
            }
            let lower = opt.id.trim().to_ascii_lowercase();
            let bare_lower = lower
                .split_once('/')
                .map(|(_, b)| b.to_string())
                .unwrap_or_else(|| lower.clone());
            if let Some(fresh) = labels_lower
                .get(&lower)
                .or_else(|| labels_lower.get(&bare_lower))
            {
                if opt.name.as_deref() != Some(fresh.as_str()) {
                    opt.name = Some(fresh.clone());
                    changed = true;
                }
            }
        }
    }

    if let Some(dm) = global.default_model.as_deref() {
        if belongs_to_pid(dm) && !is_valid_id(dm) {
            global.default_model = global
                .enabled_models
                .as_ref()
                .and_then(|list| list.first().map(|m| m.id.clone()));
            changed = true;
        }
    }

    let before_tl = global.model_thinking_levels.len();
    global
        .model_thinking_levels
        .retain(|k, _| !belongs_to_pid(k) || is_valid_id(k));
    if global.model_thinking_levels.len() != before_tl {
        changed = true;
    }

    if changed {
        save_global_pi_family_runtime_settings(data_dir, AgentKind::Pi, &global)?;
    }
    Ok(changed)
}

pub(super) fn prune_pi_family_provider_cascade(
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
        if crate::providers::pi::prune_pi_provider_from_runtime_settings(&mut global, provider_id) {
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
/// routes — D4（088 S2）起 strictly `pi`; every other agent (including the
/// retired `omp`, known or unknown) is a 400.
pub(super) fn global_runtime_settings_agent(raw: &str) -> Result<AgentKind, ApiError> {
    let parsed = AgentKind::from_str(raw)
        .map_err(|_| ApiError::bad_request(format!("未知 agent '{raw}'：全局运行配置仅支持 pi")))?;
    guard_omp_config_entry(parsed)?;
    if parsed != AgentKind::Pi {
        return Err(ApiError::bad_request(format!(
            "{parsed} 不支持全局运行配置：仅 pi"
        )));
    }
    Ok(parsed)
}


/// Stage-049: provider ids currently live in the agent dir's `auth.json`
/// (entries whose key shape yields a comparable plaintext key — the same
/// `Some(key)` criterion as the live-status mutex judgment), sorted for
/// deterministic responses.
/// I-164: host OAuth subscription providers (`type == "oauth"` with a
/// non-empty `access`/`refresh`, read-only via
/// [`crate::providers::pi::read_pi_auth_oauth_providers_in`]) merge into the
/// same active set — the API-key mutex reader above is unchanged (it stays
/// the sole source for plaintext `api_key` comparison).
pub(crate) fn pi_family_active_providers(user_home: &FsPath, agent: AgentKind) -> Vec<String> {
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let mut providers: BTreeSet<String> = BTreeSet::new();
    for (pid, key) in crate::providers::pi::read_pi_auth_provider_keys_in(&dir) {
        if key.is_some() {
            providers.insert(pid);
        }
    }
    for pid in crate::providers::pi::read_pi_auth_oauth_providers_in(&dir) {
        providers.insert(pid);
    }
    providers.into_iter().collect()
}


/// I-238: fill the metadata a live card left blank (`name` /
/// `context_window` / `reasoning_levels`) from the matching catalog row,
/// always keeping the card's own id and any non-empty card-side value.
pub(super) fn merge_runtime_model_option(
    card_opt: &RuntimeModelOption,
    fallback: &RuntimeModelOption,
) -> RuntimeModelOption {
    RuntimeModelOption {
        id: card_opt.id.clone(),
        name: card_opt
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| fallback.name.clone()),
        context_window: card_opt
            .context_window
            .filter(|w| *w > 0)
            .or(fallback.context_window),
        reasoning_levels: card_opt
            .reasoning_levels
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| fallback.reasoning_levels.clone()),
    }
}


/// I-238: per-provider model lists explicitly configured on the currently
/// live Pi-family cards, judged with the exact same
/// [`annotate_pi_live_status_with`] source of truth as the card list
/// (`agent` + `ApiKey` + `pi_live_enabled == Some(true)`). Each card's
/// configured models come from [`runtime_model_options_from_payload`]
/// (`piModelConfigs` plus the card's own `model`) with the legacy
/// `piExtraModels` option merged in as bare ids. Every id is normalized
/// to `<provider_id>/<model_id>` (an already-qualified id is kept as-is)
/// and deduped case-insensitively in card-config order. A provider whose
/// live cards configure zero models is deliberately absent from the map
/// so callers keep the full catalog fallback for it; unreadable cards
/// are skipped, never fatal.
pub(crate) fn pi_live_card_configured_models_by_provider(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    agent: AgentKind,
) -> HashMap<String, Vec<RuntimeModelOption>> {
    let mut out: HashMap<String, Vec<RuntimeModelOption>> = HashMap::new();
    let mut summaries = db.list_profiles(Some(agent)).unwrap_or_default();
    annotate_pi_live_status_with(db, crypto, user_home, &mut summaries);
    for summary in &summaries {
        if summary.agent != agent
            || summary.auth_kind != AuthKind::ApiKey
            || summary.pi_live_enabled != Some(true)
        {
            continue;
        }
        let Some(row) = db.get_profile(&summary.id).ok().flatten() else {
            continue;
        };
        let Ok(payload) = decrypt_row_payload_with(crypto, &row) else {
            continue;
        };
        let (pid, _) = crate::providers::pi::resolve_provider_and_api(&payload);
        let mut options = runtime_model_options_from_payload(agent, &payload);
        if let Some(extra) = payload.provider_options.get("piExtraModels") {
            for part in extra.split([',', ';', '\n', '\r']) {
                let id = part.trim();
                if id.is_empty() {
                    continue;
                }
                let already_present = options.iter().any(|existing| {
                    existing.id.eq_ignore_ascii_case(id)
                        || existing
                            .id
                            .rsplit_once('/')
                            .map_or(existing.id.as_str(), |(_, bare)| bare)
                            .eq_ignore_ascii_case(id)
                });
                if !already_present {
                    options.push(RuntimeModelOption {
                        id: id.to_string(),
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    });
                }
            }
        }
        let mut normalized: Vec<RuntimeModelOption> = Vec::new();
        for mut option in options {
            let id = option.id.trim().to_string();
            if id.is_empty() {
                continue;
            }
            if !id.contains('/') {
                option.id = format!("{pid}/{id}");
            } else {
                option.id = id;
            }
            if normalized
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            normalized.push(option);
        }
        if normalized.is_empty() {
            continue;
        }
        let entry = out.entry(pid).or_default();
        for option in normalized {
            if entry
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&option.id))
            {
                continue;
            }
            entry.push(option);
        }
    }
    out
}


/// Stage-049: merged candidate catalog for the Pi-family global editor —
/// `models-store.json` + host `models.json` + the engine builtin catalog,
/// strictly filtered to `active_providers` and every id qualified
/// `<provider_id>/<model_id>` (zero un-active vendor models, zero bare ids).
/// The GET path never probes the CLI (fast read path); refresh-models layers
/// provider-tagged CLI rows on top separately.
///
/// I-238: when `card_restricted` carries a non-empty list for a provider,
/// that list is the strict allowlist — only its models are returned (each
/// completed from this provider's metadata pool of store/host/builtin/CLI
/// rows), and no other catalog model is ever appended. Providers without
/// a restriction (no live card, or a live card configuring zero models)
/// keep the original full fallback catalog.
/// I-164: OAuth-only providers (no API card, hence no `card_restricted`
/// entry) therefore automatically walk the full fallback catalog
/// (store + host + builtin + CLI rows) while card-backed providers keep
/// the I-238 strict allowlist — both coexist in one response.
pub(crate) fn pi_family_active_provider_models(
    user_home: &FsPath,
    agent: AgentKind,
    active_providers: &[String],
    card_restricted: &HashMap<String, Vec<RuntimeModelOption>>,
    cli_rows: &[(Option<String>, RuntimeModelOption)],
) -> Vec<RuntimeModelOption> {
    if active_providers.is_empty() {
        return Vec::new();
    }
    let dir = crate::providers::pi::pi_family_dir(user_home, agent);
    let store_rows = pi_models_store_rows_in(&dir);
    let host_rows = pi_host_models_rows_in(&dir);
    let mut out: Vec<RuntimeModelOption> = Vec::new();
    for pid in active_providers {
        // This provider's metadata pool, normalized to `<pid>/<model_id>`
        // and kept in store → host → builtin → CLI order so the first
        // match wins during metadata completion.
        let mut pool: Vec<RuntimeModelOption> = Vec::new();
        for (row_pid, option) in store_rows.iter().chain(host_rows.iter()) {
            if row_pid != pid {
                continue;
            }
            let mut qualified = option.clone();
            if !qualified.id.contains('/') {
                qualified.id = format!("{pid}/{}", qualified.id);
            }
            pool.push(qualified);
        }
        for mut option in pi_builtin_catalog_models(user_home, Some(pid)) {
            if !option.id.contains('/') {
                option.id = format!("{pid}/{}", option.id);
            }
            pool.push(option);
        }
        for (provider, option) in cli_rows {
            if provider.as_deref() != Some(pid.as_str()) {
                continue;
            }
            let mut qualified = option.clone();
            if !qualified.id.contains('/') {
                qualified.id = format!("{pid}/{}", qualified.id);
            }
            pool.push(qualified);
        }

        if let Some(restricted) = card_restricted.get(pid).filter(|list| !list.is_empty()) {
            // I-238 strict mode: iterate only the live card's configured
            // models, completing blank metadata from the pool. Nothing
            // outside the restriction is ever appended for this provider.
            for card_opt in restricted {
                let qualified_id = card_opt.id.clone();
                let bare_id = qualified_id
                    .rsplit_once('/')
                    .map_or(qualified_id.as_str(), |(_, bare)| bare);
                let mut merged = card_opt.clone();
                for candidate in pool.iter().filter(|candidate| {
                    candidate.id.eq_ignore_ascii_case(&qualified_id)
                        || candidate
                            .id
                            .rsplit_once('/')
                            .map_or(candidate.id.as_str(), |(_, bare)| bare)
                            .eq_ignore_ascii_case(bare_id)
                }) {
                    merged = merge_runtime_model_option(&merged, candidate);
                }
                if out
                    .iter()
                    .any(|existing| existing.id.eq_ignore_ascii_case(&merged.id))
                {
                    continue;
                }
                out.push(merged);
            }
            continue;
        }

        // Fallback mode (no restriction): the original full catalog —
        // store/host rows, then the builtin catalog, then CLI rows.
        for qualified in pool {
            if out
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(&qualified.id))
            {
                continue;
            }
            out.push(qualified);
        }
    }
    out
}


/// Shared response assembly for the GET and PUT global runtime-settings
/// handlers: saved global config wins; without one, the agent dir's
/// `settings.json` is echoed read-only (its `enabledModels` stays `None` —
/// the enabled list is never auto-populated from disk). `availableModels`
/// only ever contains candidates of currently-active providers.
pub(super) fn build_global_runtime_settings_response(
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
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let available_models = if agent == AgentKind::Pi { resolve_pi_scoped_models(&user_home) } else { pi_family_active_provider_models(&user_home, agent, &active_providers, &card_restricted, &[]) };
    let pi_subagents_installed = (agent == AgentKind::Pi)
        .then(|| crate::providers::pi::detect_pi_subagents_in_agent_dir(&dir).installed);
    GlobalRuntimeSettingsResponse {
        runtime_settings,
        available_models,
        capabilities: runtime_capabilities_for_paths(
            agent,
            None,
            pi_subagents_installed,
            &state.config.data_dir,
            &state.config.user_home,
        ),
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

    // D3 (C158): probe the extension before validation so `pi-subagents`
    // settings are gated by the real install state on both the capability
    // matrix and the apply context.
    let pi_subagents_installed =
        crate::providers::pi::detect_pi_subagents_in_agent_dir(&dir).installed;
    let capabilities = runtime_capabilities_for_paths(
        agent,
        None,
        Some(pi_subagents_installed),
        &data_dir,
        &user_home,
    );
    let active_providers = pi_family_active_providers(&user_home, agent);
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let available_models = pi_family_active_provider_models(
        &user_home,
        agent,
        &active_providers,
        &card_restricted,
        &[],
    );

    // P12 / C158: a non-empty global enabled list stays the authority, but the
    // configured default model must be present in it. Empty `[]` / absent
    // `null` keep the I-071 clearing behavior (never insert the default).
    let mut settings = settings;
    if let Some(list) = settings.enabled_models.as_mut() {
        if !list.is_empty() {
            let default_model = settings
                .default_model
                .as_deref()
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_string);
            if let Some(default_model) = default_model {
                if !list
                    .iter()
                    .any(|model| model.id.eq_ignore_ascii_case(&default_model))
                {
                    if list.len() >= MAX_GLOBAL_ENABLED_MODELS {
                        return Err(ApiError::bad_request(format!(
                            "全局启用模型已达上限 {}（当前 {}），请先移除再添加",
                            MAX_GLOBAL_ENABLED_MODELS,
                            list.len()
                        )));
                    }
                    let metadata = available_models.iter().find(|option| {
                        option.id.eq_ignore_ascii_case(&default_model)
                            || option
                                .id
                                .rsplit_once('/')
                                .map(|(_, bare)| bare.eq_ignore_ascii_case(&default_model))
                                .unwrap_or(false)
                    });
                    let mut appended = metadata.cloned().unwrap_or_default();
                    appended.id = default_model;
                    list.push(appended);
                }
            }
        }
    }
    validate_runtime_settings(agent, &capabilities, &settings)?;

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
    let mut model_windows: HashMap<String, u64> = HashMap::new();
    for option in available_models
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
        pi_subagents_installed: Some(pi_subagents_installed),
        ..Default::default()
    };
    // T890 invariant: preserve `enabledModels` for Pi; OMP keeps exact baseline clearing behavior.
    let mut apply_settings = settings.clone();
    if agent == AgentKind::Pi { apply_settings.enabled_models = None; } else if apply_settings.enabled_models.is_none() { apply_settings.enabled_models = Some(Vec::new()); }
    tokio::task::spawn_blocking(move || if agent == AgentKind::Pi {
        crate::providers::pi::apply_pi_runtime_settings_to_settings_path(&settings_path, &apply_settings, &ctx)
    } else {
        crate::providers::pi::apply_runtime_settings_to_settings_path(&settings_path, &apply_settings, &ctx)
    })
    .await
    .map_err(|e| ApiError::internal(format!("global runtime-settings apply task failed: {e}")))?
    .map_err(|e| ApiError::internal(format!("global runtime-settings apply failed: {e}")))?;

    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(build_global_runtime_settings_response(&state, agent)))
}


/// T582/I-305：pi 全局运行设置补丁写（`default-runtime-settings` 转调专用）。
/// 只合并掩码命中的字段：未提交字段保留已保存全局配置（无已保存配置时以
/// 磁盘 `settings.json` 只读回显为基底）；`enabledModels` /
/// `modelThinkingLevels` 未提交整键保留，提交时整键替换；「默认模型不在
/// 启用列表则自动补入」仅在本次提交了 `defaultModel` 或 `enabledModels`
/// 且合并后列表非空时执行。空掩码零写盘、零备份（直接回 GET 形态）。
/// C626 #4：写 `settings.json` 前快照存档文件与 `settings.json` 原始字节，
/// 后一步失败时完整还原两边（备份 DB 记录改为两边写成功后落库），绝不留半途态。
pub(crate) async fn update_global_runtime_settings_patch(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    patch: ProfileRuntimeSettings,
    mask: crate::providers::RuntimeFieldMask,
) -> Result<Json<GlobalRuntimeSettingsResponse>, ApiError> {
    let agent = global_runtime_settings_agent(&agent_raw)?;
    if !mask.any() {
        return Ok(Json(build_global_runtime_settings_response(&state, agent)));
    }

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _guard = switch_lock.lock().await;

    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    let dir = crate::providers::pi::pi_family_dir(&user_home, agent);

    let pi_subagents_installed =
        crate::providers::pi::detect_pi_subagents_in_agent_dir(&dir).installed;
    let capabilities = runtime_capabilities_for_paths(
        agent,
        None,
        Some(pi_subagents_installed),
        &data_dir,
        &user_home,
    );
    let active_providers = pi_family_active_providers(&user_home, agent);
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let available_models = pi_family_active_provider_models(
        &user_home,
        agent,
        &active_providers,
        &card_restricted,
        &[],
    );

    // 合并基底：已保存全局配置优先，否则磁盘只读回显。
    let mut merged = load_global_pi_family_runtime_settings(&state.config.data_dir, agent)
        .unwrap_or_else(|| {
            crate::providers::pi::read_runtime_settings_from_settings_path(
                &dir.join("settings.json"),
            )
        });
    fn norm_patch(value: &Option<String>) -> Option<String> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    if mask.default_model {
        merged.default_model = norm_patch(&patch.default_model);
    }
    if mask.default_thinking_level {
        merged.default_thinking_level = norm_patch(&patch.default_thinking_level);
    }
    if mask.subagent_model {
        merged.subagent_model = norm_patch(&patch.subagent_model);
    }
    if mask.subagent_thinking_level {
        merged.subagent_thinking_level = norm_patch(&patch.subagent_thinking_level);
    }
    if mask.auto_compact_enabled {
        merged.auto_compact_enabled = patch.auto_compact_enabled;
    }
    if mask.auto_compact_trigger_tokens {
        merged.auto_compact_trigger_tokens = patch.auto_compact_trigger_tokens;
    }
    if mask.model_thinking_levels {
        merged.model_thinking_levels = patch.model_thinking_levels.clone();
    }
    if mask.enabled_models {
        merged.enabled_models = patch.enabled_models.clone();
    }

    let enabled_count = merged
        .enabled_models
        .as_ref()
        .map_or(0, |models| models.len());
    if enabled_count > MAX_GLOBAL_ENABLED_MODELS {
        return Err(ApiError::bad_request(format!(
            "全局启用模型最多 {} 个（当前 {enabled_count}），请先移除再添加",
            MAX_GLOBAL_ENABLED_MODELS
        )));
    }

    // 自动补入仅在本这次提交了 defaultModel / enabledModels 且列表非空时。
    if mask.default_model || mask.enabled_models {
        if let Some(list) = merged.enabled_models.as_mut() {
            if !list.is_empty() {
                let default_model = merged
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_string);
                if let Some(default_model) = default_model {
                    if !list
                        .iter()
                        .any(|model| model.id.eq_ignore_ascii_case(&default_model))
                    {
                        if list.len() >= MAX_GLOBAL_ENABLED_MODELS {
                            return Err(ApiError::bad_request(format!(
                                "全局启用模型已达上限 {}（当前 {}），请先移除再添加",
                                MAX_GLOBAL_ENABLED_MODELS,
                                list.len()
                            )));
                        }
                        let metadata = available_models.iter().find(|option| {
                            option.id.eq_ignore_ascii_case(&default_model)
                                || option
                                    .id
                                    .rsplit_once('/')
                                    .map(|(_, bare)| bare.eq_ignore_ascii_case(&default_model))
                                    .unwrap_or(false)
                        });
                        let mut appended = metadata.cloned().unwrap_or_default();
                        appended.id = default_model;
                        list.push(appended);
                    }
                }
            }
        }
    }
    validate_runtime_settings(agent, &capabilities, &merged)?;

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

    // C626 #4：先写全局存档（pi-family-runtime-settings.json）再写
    // settings.json 时，后一步失败必须把存档完整还原到写前快照，两边不可
    // 不一致。快照取原始字节逐字还原（存档不存在则删除新建文件）。
    // settings.json 一并快照：其写通道走 atomic_write_file 本应全有全无，
    // 这里兜底逐字还原保证失败零留痕。备份 DB 记录随之改为两边都写成功后
    // 才落库（下方），使失败时 DB 亦保持写前原样。
    let archive_path = global_pi_family_runtime_settings_path(&state.config.data_dir);
    let archive_snapshot: Option<Vec<u8>> = match std::fs::read(&archive_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(ApiError::internal(format!(
                "failed to snapshot global runtime settings archive {}: {e}",
                archive_path.display()
            )))
        }
    };
    let settings_snapshot: Option<Vec<u8>> = std::fs::read(&settings_path).ok();
    let restore_snapshots = |errors: &mut Vec<String>| {
        match &archive_snapshot {
            Some(bytes) => {
                if let Err(e) = backup::atomic_write_file(&archive_path, bytes, true) {
                    errors.push(format!(
                        "failed to restore archive {}: {e:#}",
                        archive_path.display()
                    ));
                }
            }
            None => match std::fs::remove_file(&archive_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!(
                    "failed to remove created archive {}: {e}",
                    archive_path.display()
                )),
            },
        }
        match &settings_snapshot {
            Some(bytes) => {
                if let Err(e) = backup::atomic_write_file(&settings_path, bytes, true) {
                    errors.push(format!(
                        "failed to restore {}: {e:#}",
                        settings_path.display()
                    ));
                }
            }
            // 写前不存在（或不可读的既有对象）：尽力删掉写盘通道可能的新文件；
            // 不可读的既有对象（如目录）本就不会被写通道改动，失败忽略即可。
            None => {
                let _ = std::fs::remove_file(&settings_path);
            }
        }
    };

    if let Err(e) = save_global_pi_family_runtime_settings(&state.config.data_dir, agent, &merged)
    {
        let mut restore_errors = Vec::new();
        restore_snapshots(&mut restore_errors);
        let mut message = format!("global runtime-settings archive save failed: {e:#}");
        if !restore_errors.is_empty() {
            message.push_str(&format!(
                "；回滚全局存档/settings.json 失败: {}",
                restore_errors.join("; ")
            ));
        }
        return Err(ApiError::internal(message));
    }

    let mut model_windows: HashMap<String, u64> = HashMap::new();
    for option in available_models
        .iter()
        .chain(merged.enabled_models.iter().flatten())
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
        pi_subagents_installed: Some(pi_subagents_installed),
        field_mask: Some(mask),
        ..Default::default()
    };
    // T890 invariant: preserve `enabledModels` for Pi; OMP keeps exact baseline clearing behavior.
    let mut apply_settings = merged.clone();
    if agent == AgentKind::Pi { apply_settings.enabled_models = None; } else if mask.enabled_models && apply_settings.enabled_models.is_none() { apply_settings.enabled_models = Some(Vec::new()); }
    let settings_path_for_apply = settings_path.clone();
    let apply_outcome = tokio::task::spawn_blocking(move || if agent == AgentKind::Pi {
        crate::providers::pi::apply_pi_runtime_settings_to_settings_path(&settings_path_for_apply, &apply_settings, &ctx)
    } else {
        crate::providers::pi::apply_runtime_settings_to_settings_path(&settings_path_for_apply, &apply_settings, &ctx)
    })
    .await;
    let apply_result = apply_outcome
        .map_err(|e| ApiError::internal(format!("global runtime-settings apply task failed: {e}")))
        .and_then(|r| {
            r.map_err(|e| ApiError::internal(format!("global runtime-settings apply failed: {e}")))
        });
    if let Err(err) = apply_result {
        // C626 #4：settings.json 写失败 → 全局存档（与 settings.json 本身）
        // 逐字还原到写前快照，备份 DB 记录尚未落库，整体保持写前原样。
        let mut restore_errors = Vec::new();
        restore_snapshots(&mut restore_errors);
        if restore_errors.is_empty() {
            return Err(err);
        }
        return Err(ApiError::internal(format!(
            "{}；回滚全局存档/settings.json 失败: {}",
            err.message,
            restore_errors.join("; ")
        )));
    }

    // 两边都写成功后备份记录才落库；记录落库失败不回滚已生效的配置（备份
    // 记录只影响可还原性、不影响配置一致性），仅告警。
    if let Err(e) = state.db.insert_backup(&backup_record) {
        tracing::warn!(
            "global runtime-settings backup record insert failed after successful apply: {e:#}"
        );
    }

    refresh_rotate_snapshot_best_effort(&state);
    Ok(Json(build_global_runtime_settings_response(&state, agent)))
}


/// Stage-049: best-effort `<agent> --list-models` probe for the global
/// refresh path. Test builds never spawn the host binary (same hermetic
/// convention as `pi_cli_list_models_sync`).
pub(super) async fn pi_family_cli_rows_for_refresh(
    agent: AgentKind,
    user_home: &FsPath,
) -> (Vec<PiCliModelRow>, Option<String>) {
    if cfg!(test) || agent == AgentKind::Pi {
        return (Vec::new(), None);
    }
    let cmd_label = if agent == AgentKind::Omp {
        "omp models --json".to_string()
    } else {
        format!("{} --list-models", agent.default_binary())
    };
    match pi_cli_list_models(agent, user_home).await {
        Ok(rows) => (rows, None),
        Err(err) => (
            Vec::new(),
            Some(format!(
                "`{cmd_label}` 探测失败: {err}，已返回本地目录中的模型",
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
    if agent == AgentKind::Pi {
        let models = tokio::task::spawn_blocking(move || resolve_pi_scoped_models(&user_home)).await.map_err(|e| ApiError::internal(format!("pi scoped model scan task failed: {e}")))?;
        return Ok(Json(RefreshRuntimeModelsResponse { models, source: "pi-scoped-models".to_string(), warning: None, is_fallback: Some(false), cached_at: None }));
    }
    let active_providers = pi_family_active_providers(&user_home, agent);
    if active_providers.is_empty() {
        return Ok(Json(RefreshRuntimeModelsResponse {
            models: Vec::new(),
            source: "pi-family-global".to_string(),
            warning: Some(
                "当前无已接入厂商（auth.json 无生效 API Key），请先接入厂商卡再刷新".to_string(),
            ),
            is_fallback: Some(true),
            cached_at: None,
        }));
    }
    let (cli_rows, cli_warning) = pi_family_cli_rows_for_refresh(agent, &user_home).await;
    let mut warning = cli_warning;

    // I-238: CLI rows join the same per-provider metadata pool inside
    // `pi_family_active_provider_models`; there is deliberately no
    // unconditional append loop afterwards, or unconfigured CLI models
    // would leak back into a card-restricted provider.
    let card_restricted =
        pi_live_card_configured_models_by_provider(&state.db, &state.crypto, &user_home, agent);
    let active = active_providers.clone();
    let models = tokio::task::spawn_blocking(move || {
        pi_family_active_provider_models(
            &user_home,
            agent,
            &active,
            &card_restricted,
            &cli_rows,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("global model scan task failed: {e}")))?;
    if models.is_empty() && warning.is_none() {
        warning = Some("宿主机未发现任何可用模型".to_string());
    }
    let is_fallback = Some(warning.is_some());
    Ok(Json(RefreshRuntimeModelsResponse {
        models,
        source: "pi-family-global".to_string(),
        warning,
        is_fallback,
        cached_at: None,
    }))
}


pub(super) async fn refresh_profile_runtime_models_inner(
    state: &AppState,
    id: &str,
) -> Result<Json<RefreshRuntimeModelsResponse>, ApiError> {
    let row = state
        .db
        .get_profile(id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，模型刷新入口拒止。
    guard_omp_config_entry(agent)?;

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
                let is_fallback = Some(options.is_empty());
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: options,
                    source: "pi-local-chain".to_string(),
                    warning: None,
                    is_fallback,
                    cached_at: None,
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
        let client = build_probe_http_client(Duration::from_secs(10))?;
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
            let body_bytes = read_probe_body_limited(resp).await?;
            let (_models, details) = extract_all_models_with_details(&body_bytes, true);
            if details.is_empty() {
                continue;
            }
            merge_runtime_model_options(&mut options, runtime_options_from_details(&details));
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            if !options.is_empty() {
                state
                    .db
                    .set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            return Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "upstream".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }));
        }
        return Ok(Json(RefreshRuntimeModelsResponse {
            models: options,
            source: "local".to_string(),
            warning: Some(
                "上游 /models 拉取失败（网络/鉴权/无列表），已返回卡片当前已配置的模型".to_string(),
            ),
            is_fallback: Some(true),
            cached_at: None,
        }));
    }

    // D2.3: official/snapshot cards dispatch by the TOML `[models]` live
    // source + parser declaration instead of a hard-coded per-agent match.
    let (live_source, live_command, live_parser) =
        match load_agent_config_for_paths(agent, &state.config.data_dir, &state.config.user_home) {
            Some(config) => config.models.effective(Some(row.summary.auth_kind)),
            None => ("none".to_string(), None, "none".to_string()),
        };

    match (live_source.as_str(), live_parser.as_str()) {
        ("cli_cache", "codex-model-catalog") => {
            // Card account-dir cache first, then host `~/.codex`.
            let cached = codex_models_from_cache_for_row(
                &state.crypto,
                &row,
                &state.config.user_home,
            );
            if cached.is_empty() {
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: official_runtime_model_options_for_paths(
                        agent,
                        &state.config.data_dir,
                        &state.config.user_home,
                    ),
                    source: "builtin".to_string(),
                    warning: Some(
                        "models_cache.json 不存在或为空（卡片账号目录与宿主 ~/.codex 均未命中），已回落官方内置模型列表"
                            .to_string(),
                    ),
                    is_fallback: Some(true),
                    cached_at: None,
                }));
            }
            // I-029：非空模型列表持久化到 `cached_models_json`（跨重启保留）。
            state.db.set_profile_cached_models(&row.summary.id, Some(&cached))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models: cached,
                source: "codex-models-cache".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }))
        }
        ("cli_cache", "claude-catalog-cache") => {
            // 077 I-108：Claude 官方 OAuth 卡优先读本地真源模型目录
            // （零拷贝副号账号目录优先、宿主回落；零网络）。非空则持久化
            // `cached_models_json` 并返回 source="claude-model-catalog"；
            // 为空保持原 official+host 兑底（无缓存机器 100% 兼容）。
            let cached =
                claude_models_from_cache_for_row(&state.crypto, &row, &state.config.user_home);
            if !cached.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&cached))?;
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: cached,
                    source: "claude-model-catalog".to_string(),
                    warning: None,
                    is_fallback: Some(false),
                    cached_at: None,
                }));
            }
            let home = state.config.user_home.clone();
            let host_models =
                tokio::task::spawn_blocking(move || host_config_models(&home, agent))
                    .await
                    .map_err(|e| ApiError::internal(format!("host model scan task failed: {e}")))?;
            let mut options = official_runtime_model_options_for_paths(
                agent,
                &state.config.data_dir,
                &state.config.user_home,
            );
            merge_runtime_model_options(&mut options, host_models);
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "official+host".to_string(),
                warning: None,
                is_fallback: Some(true),
                cached_at: None,
            }))
        }
        ("cli_cache", "kimi-config-toml") => {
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
                            is_fallback: Some(true),
                            cached_at: None,
                        }));
                    }
                }
                return Ok(Json(RefreshRuntimeModelsResponse {
                    models: Vec::new(),
                    source: "kimi-config-toml".to_string(),
                    warning: Some("config.toml 无 [models] 段或不可读".to_string()),
                    is_fallback: Some(true),
                    cached_at: None,
                }));
            }
            state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
            Ok(Json(RefreshRuntimeModelsResponse {
                models,
                source: "kimi-config-toml".to_string(),
                warning: None,
                is_fallback: Some(false),
                cached_at: None,
            }))
        }
        ("command", "agy-models-text") => {
            // 035 S2 / I-135：在该账号隔离 env 下执行原版 `agy models`（零 `-p`，
            // 10s 超时）；成功时同时更新内存缓存、DB cached_models_json、磁盘共享缓存
            // `<data_dir>/agy-models-cache.json` 与 rotate-capabilities 快照。
            // 失败时优先保留已有磁盘/DB/内存缓存（绝不用过时内置表覆盖），仅在
            // 零缓存存在时才回落 TOML `[models.fallback]`。
            let payload = decrypt_row_payload(state, &row)?;
            let (target_home, is_host_default) = resolve_account_home(
                &payload,
                &state.config.user_home,
            )
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
            let command_label = live_command
                .as_deref()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .unwrap_or("agy models")
                .to_string();
            match agy_cli_models_with_command(
                live_command.as_deref(),
                &target_home,
                is_host_default,
            )
            .await
            {
                Ok(models) if !models.is_empty() => {
                    agy_models_cache_write(&row.summary.id, &models);
                    state.db.set_profile_cached_models(&row.summary.id, Some(&models))?;
                    let cached_at = agy_disk_cache_write(&state.config.data_dir, &models).ok();
                    refresh_rotate_snapshot_best_effort(state);
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models,
                        source: "agy-cli-models".to_string(),
                        warning: None,
                        is_fallback: Some(false),
                        cached_at,
                    }))
                }
                probe_res => {
                    let err_detail = match probe_res {
                        Ok(_) => format!("`{command_label}` 未解析到任何模型行"),
                        Err(err) => format!("`{command_label}` 探测失败: {err}"),
                    };
                    let persisted = row
                        .summary
                        .cached_models
                        .clone()
                        .filter(|m| !m.is_empty())
                        .or_else(|| {
                            state
                                .db
                                .get_profile_cached_models(&row.summary.id)
                                .ok()
                                .flatten()
                                .filter(|m| !m.is_empty())
                        });
                    let (models, is_fallback, cached_at, _is_stale) =
                        resolve_agy_models_with_meta(
                            Some(&state.config.data_dir),
                            &row.summary,
                            persisted,
                        );
                    if !is_fallback {
                        // C179 / R1-2: `agy models` failed or returned empty and fell
                        // back to the local disk cache with a warning -> mark `is_fallback = true`
                        // so the UI keeps the merge path instead of wiping candidates as live.
                        Ok(Json(RefreshRuntimeModelsResponse {
                            models,
                            source: "agy-disk-cache".to_string(),
                            warning: Some(format!("{err_detail}，已保留本地缓存模型列表")),
                            is_fallback: Some(true),
                            cached_at,
                        }))
                    } else {
                        Ok(Json(RefreshRuntimeModelsResponse {
                            models,
                            source: "builtin".to_string(),
                            warning: Some(format!(
                                "{err_detail}，已回落内置精选模型列表（兜底列表，可能过时）"
                            )),
                            is_fallback: Some(true),
                            cached_at: None,
                        }))
                    }
                }
            }
        }
        ("command", "opencode-models") => {
            let home = state.config.user_home.clone();
            match opencode_cli_models(live_command.as_deref(), &home).await {
                Ok(mut models) if !models.is_empty() => {
                    // STAGE-089 S1 / AT2: live `opencode models` success still
                    // must NOT merge local `opencode.json` host_model entries;
                    // only fill missing per-model variants from local declarations
                    // (never add/delete/rename live rows). Only failure/empty
                    // degrades to local config + TOML fallback.
                    let enrich_home = home.clone();
                    let models = tokio::task::spawn_blocking(move || {
                        enrich_opencode_live_models_with_host_variants(
                            &enrich_home,
                            &mut models,
                        );
                        models
                    })
                    .await
                    .map_err(|e| {
                        ApiError::internal(format!("opencode variant enrich task failed: {e}"))
                    })?;
                    state
                        .db
                        .set_profile_cached_models(&row.summary.id, Some(&models))?;
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models,
                        source: "opencode-models".to_string(),
                        warning: None,
                        is_fallback: Some(false),
                        cached_at: None,
                    }))
                }
                probe_res => {
                    let err_detail = match probe_res {
                        Ok(_) => "`opencode models` 未解析到任何模型行".to_string(),
                        Err(err) => format!("`opencode models` 探测失败: {err}"),
                    };
                    let host_home = home.clone();
                    let host_models =
                        tokio::task::spawn_blocking(move || host_config_models(&host_home, agent))
                            .await
                            .map_err(|e| {
                                ApiError::internal(format!("host model scan task failed: {e}"))
                            })?;
                    let mut options = official_runtime_model_options_for_paths(
                        agent,
                        &state.config.data_dir,
                        &state.config.user_home,
                    );
                    merge_runtime_model_options(&mut options, host_models);
                    if !options.is_empty() {
                        state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
                    }
                    Ok(Json(RefreshRuntimeModelsResponse {
                        models: options,
                        source: "official+host".to_string(),
                        warning: Some(format!(
                            "{err_detail}，已回落官方内置与宿主配置模型列表（兜底列表，可能过时）"
                        )),
                        is_fallback: Some(true),
                        cached_at: None,
                    }))
                }
            }
        }
        ("command", "pi-provider-models") => {
            let home = state.config.user_home.clone();
            let is_pi = agent == AgentKind::Pi;
            let mut cli_rows: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
            let mut warning: Option<String> = None;
            let cmd_label = if agent == AgentKind::Omp {
                "omp models --json".to_string()
            } else {
                format!("{} --list-models", agent.default_binary())
            };
            match pi_cli_list_models(agent, &home).await {
                Ok(rows) => cli_rows = rows,
                Err(err) => {
                    warning = Some(format!(
                        "`{cmd_label}` 探测失败: {err}，已返回宿主 models.json 中的模型",
                    ));
                }
            }
            // I-064 / I-116: snapshot/official Pi cards merge models-store.json +
            // host models.json + CLI rows; OMP merges models.json + `omp models --json`
            // (preserving provider qualification when multiple API providers are present).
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
                let mut distinct_providers: Vec<&str> = Vec::new();
                for (pid, _) in &cli_rows {
                    if let Some(p) = pid.as_deref() {
                        if !distinct_providers.iter().any(|d| d.eq_ignore_ascii_case(p)) {
                            distinct_providers.push(p);
                        }
                    }
                }
                let qualify = distinct_providers.len() > 1;
                let cli_opts: Vec<RuntimeModelOption> = cli_rows
                    .into_iter()
                    .map(|(pid, mut o)| {
                        if qualify {
                            if let Some(p) = pid.as_deref() {
                                if !o.id.contains('/') {
                                    o.id = format!("{p}/{}", o.id);
                                }
                            }
                        }
                        o
                    })
                    .collect();
                merge_runtime_model_options(&mut base, cli_opts);
                base
            };
            if options.is_empty() && warning.is_none() {
                warning = Some("宿主机未发现任何可用模型".to_string());
            }
            let is_fallback = Some(warning.is_some() || options.is_empty());
            // I-029：非空模型列表持久化到 `cached_models_json`。
            if !options.is_empty() {
                state.db.set_profile_cached_models(&row.summary.id, Some(&options))?;
            }
            Ok(Json(RefreshRuntimeModelsResponse {
                models: options,
                source: "host".to_string(),
                warning,
                is_fallback,
                cached_at: None,
            }))
        }
        ("none", _) | ("api", _) => {
            // No live source (Grok / Zcode / unknown): pure TOML fallback.
            Ok(Json(RefreshRuntimeModelsResponse {
                models: official_runtime_model_options_for_paths(
                    agent,
                    &state.config.data_dir,
                    &state.config.user_home,
                ),
                source: "builtin".to_string(),
                warning: None,
                is_fallback: Some(true),
                cached_at: None,
            }))
        }
        _ => Ok(Json(RefreshRuntimeModelsResponse {
            models: official_runtime_model_options_for_paths(
                agent,
                &state.config.data_dir,
                &state.config.user_home,
            ),
            source: "builtin".to_string(),
            warning: Some(format!(
                "{agent} 的 [models] 声明 {live_source}/{live_parser} 无匹配实现，已回落 TOML 兜底列表"
            )),
            is_fallback: Some(true),
            cached_at: None,
        })),
    }
}
