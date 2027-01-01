use super::*;


/// STAGE-089 S1 / AT2: shared OpenCode local `opencode.json(c)` declaration
/// parser. Each entry keeps its provider id (`None` for the root `model`
/// field) so live `opencode models` rows can be enriched without ever
/// adding or removing entries. `host_config_models` upserts the bare ids to
/// preserve the original Claude/OpenCode/Grok merge contract.
pub(crate) fn opencode_host_model_declarations(
    user_home: &FsPath,
) -> Vec<(Option<String>, RuntimeModelOption)> {
    let mut declarations: Vec<(Option<String>, RuntimeModelOption)> = Vec::new();
    let dir = crate::providers::opencode::resolve_config_dir(user_home);
    for file in ["opencode.json", "opencode.jsonc"] {
        let Ok(raw) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        let cleaned = crate::providers::opencode::strip_json_comments(&raw);
        let Ok(val) = serde_json::from_str::<Value>(&cleaned) else {
            continue;
        };
        if let Some(model) = val.get("model").and_then(Value::as_str) {
            // `model` is provider-qualified ("zhipu/glm-5" or
            // "zhipu/glm-5#deep"); the bare id is the selectable option.
            let base = model.split_once('#').map(|(m, _)| m).unwrap_or(model);
            let bare = base.rsplit_once('/').map(|(_, name)| name).unwrap_or(base);
            if let Some(id) = trimmed(bare) {
                declarations.push((
                    None,
                    RuntimeModelOption {
                        id,
                        name: None,
                        context_window: None,
                        reasoning_levels: None,
                    },
                ));
            }
        }
        for key in ["provider", "providers"] {
            let providers = val.get(key).and_then(Value::as_object);
            for (pid, provider) in providers.into_iter().flat_map(|p| p.iter()) {
                let models = provider.get("models").and_then(Value::as_object);
                for (model_key, model_val) in models.into_iter().flatten() {
                    let Some(id) = trimmed(model_key) else {
                        continue;
                    };
                    let obj = model_val.as_object();
                    let name = obj
                        .and_then(|m| m.get("name"))
                        .and_then(Value::as_str)
                        .and_then(trimmed);
                    let context_window = obj
                        .and_then(|m| m.get("limit"))
                        .and_then(|l| l.get("context"))
                        .and_then(Value::as_u64)
                        .or_else(|| {
                            obj.and_then(|m| m.get("contextWindow"))
                                .and_then(Value::as_u64)
                        });
                    let variants = obj.and_then(opencode_extract_variants);
                    declarations.push((
                        Some(pid.clone()),
                        RuntimeModelOption {
                            id,
                            name,
                            context_window,
                            reasoning_levels: variants,
                        },
                    ));
                }
            }
        }
    }
    declarations
}


/// STAGE-089 S1 / AT2: fill missing live-model `reasoning_levels` from the
/// local OpenCode config without adding or deleting any live entry and
/// without rewriting live ids. Matching is provider-aware: exact qualified
/// (`fixture/demo`) or bare equality first, then a same-provider bare
/// fallback (`fixture/demo` live ↔ `demo` declared by `fixture`).
pub(super) fn enrich_opencode_live_models_with_host_variants(
    user_home: &FsPath,
    models: &mut [RuntimeModelOption],
) {
    if models.iter().all(|m| m.reasoning_levels.is_some()) {
        return;
    }
    let declarations = opencode_host_model_declarations(user_home);
    if declarations.is_empty() {
        return;
    }
    for live in models.iter_mut() {
        if live.reasoning_levels.is_some() {
            continue;
        }
        let live_id = live.id.trim();
        if live_id.is_empty() {
            continue;
        }
        let exact = declarations.iter().find(|(decl_pid, decl)| {
            decl_pid
                .as_deref()
                .is_some_and(|pid| format!("{pid}/{}", decl.id).eq_ignore_ascii_case(live_id))
                || decl.id.eq_ignore_ascii_case(live_id)
        });
        let matched = exact.or_else(|| {
            let (live_pid, live_bare) = live_id.split_once('/')?;
            declarations.iter().find(|(decl_pid, decl)| {
                decl.id.eq_ignore_ascii_case(live_bare)
                    && decl_pid
                        .as_deref()
                        .is_none_or(|pid| pid.eq_ignore_ascii_case(live_pid))
            })
        });
        if let Some((_, decl)) = matched {
            if let Some(levels) = decl.reasoning_levels.clone() {
                live.reasoning_levels = Some(levels);
            }
        }
    }
}


/// Stage 165 (B2): 严格按指定 Grok 环境目录 `env_dir/config.toml` 读取模型列表，
/// 绝不回落宿主 `~/.grok`；目录无配置或无模型定义时返回空 `Vec`。
pub(crate) fn grok_dir_config_models(env_dir: &FsPath) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let push_unique = |options: &mut Vec<RuntimeModelOption>, raw: &str| {
        let Some(id) = trimmed(raw) else {
            return;
        };
        if !options.iter().any(|e| e.id.eq_ignore_ascii_case(&id)) {
            options.push(RuntimeModelOption {
                id,
                name: None,
                context_window: None,
                reasoning_levels: None,
            });
        }
    };
    let path = env_dir.join("config.toml");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return options;
    };
    let Ok(doc) = raw.parse::<toml_edit::DocumentMut>() else {
        return options;
    };
    if let Some(model) = doc.get("model").and_then(|v| v.as_str()) {
        push_unique(&mut options, model);
    }
    if let Some(model_tbl) = doc.get("model").and_then(|v| v.as_table_like()) {
        for (key, item) in model_tbl.iter() {
            if let Some(sub) = item.as_table_like() {
                if let Some(m) = sub.get("model").and_then(|v| v.as_str()) {
                    push_unique(&mut options, m);
                } else if let Some(m) = sub.get("id").and_then(|v| v.as_str()) {
                    push_unique(&mut options, m);
                } else {
                    push_unique(&mut options, key);
                }
            } else if let Some(m) = item.as_str() {
                push_unique(&mut options, m);
            }
        }
    }
    if let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table_like()) {
        for (key, item) in models_tbl.iter() {
            if let Some(sub) = item.as_table_like() {
                if let Some(m) = sub.get("model").and_then(|v| v.as_str()) {
                    push_unique(&mut options, m);
                } else {
                    push_unique(&mut options, key);
                }
            } else {
                push_unique(&mut options, key);
            }
        }
    }
    if let Some(explore) = doc
        .get("subagents")
        .and_then(|s| s.get("models"))
        .and_then(|m| m.get("explore"))
        .and_then(|e| e.as_str())
    {
        push_unique(&mut options, explore);
    }
    options
}

/// Grok `~/.grok/config.toml` (`model` + `subagents.models.explore`).
pub(crate) fn host_config_models(user_home: &FsPath, agent: AgentKind) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let upsert_option = |options: &mut Vec<RuntimeModelOption>,
                         raw_id: &str,
                         name: Option<String>,
                         context_window: Option<u64>,
                         reasoning_levels: Option<Vec<String>>| {
        let Some(id) = trimmed(raw_id) else {
            return;
        };
        if let Some(existing) = options
            .iter_mut()
            .find(|existing| existing.id.eq_ignore_ascii_case(&id))
        {
            if existing.name.is_none() && name.is_some() {
                existing.name = name;
            }
            if existing.context_window.is_none() && context_window.is_some() {
                existing.context_window = context_window;
            }
            if existing.reasoning_levels.is_none() && reasoning_levels.is_some() {
                existing.reasoning_levels = reasoning_levels;
            }
            return;
        }
        options.push(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        });
    };
    let push_id = |options: &mut Vec<RuntimeModelOption>, raw: &str| {
        upsert_option(options, raw, None, None, None);
    };
    match agent {
        AgentKind::Claude => {
            let path = user_home.join(".claude").join("settings.json");
            if let Ok(bytes) = std::fs::read(&path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(model) = val.get("model").and_then(Value::as_str) {
                        push_id(&mut options, model);
                    }
                    if let Some(settings) = val.get("modelSettings").and_then(Value::as_object) {
                        for key in settings.keys() {
                            push_id(&mut options, key);
                        }
                    }
                }
            }
        }
        AgentKind::Opencode => {
            for (_, option) in opencode_host_model_declarations(user_home) {
                upsert_option(
                    &mut options,
                    &option.id,
                    option.name,
                    option.context_window,
                    option.reasoning_levels,
                );
            }
        }
        AgentKind::Grok => {
            for opt in grok_dir_config_models(&user_home.join(".grok")) {
                upsert_option(
                    &mut options,
                    &opt.id,
                    opt.name,
                    opt.context_window,
                    opt.reasoning_levels,
                );
            }
        }
        _ => {}
    }
    options
}


/// 035 S2 测试隔离：此环境变量存在时，`agy models` 探测改用它指定的二进制
/// （指向临时 mock 脚本）；生产环境未设置 → PATH 上的原版 `agy`。保证单测
/// 永不真实拉起原版 agy / 真实网络。
pub(super) const AGY_MODELS_BIN_ENV: &str = "AGENT_PANEL_AGY_MODELS_BIN";

/// D2.3 test/product override for the `opencode models` binary. When set and
/// non-empty it replaces argv[0] of the TOML `live_command`; arguments stay
/// exactly as declared (never `sh -c`).
pub(super) const OPENCODE_MODELS_BIN_ENV: &str = "AGENT_PANEL_OPENCODE_MODELS_BIN";

/// `opencode models` 硬超时环境变量（秒，测试可调小）；缺省 10s（既有口径）。
pub(super) const OPENCODE_MODELS_TIMEOUT_ENV: &str = "AGENT_PANEL_OPENCODE_MODELS_TIMEOUT_SECS";


pub(super) fn opencode_models_timeout() -> Duration {
    std::env::var(OPENCODE_MODELS_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(10))
}

#[cfg(test)]
pub(crate) static AGY_MODELS_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) static OPENCODE_MODELS_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) const AGY_DISK_CACHE_FILE: &str = "agy-models-cache.json";

pub(super) const AGY_CACHE_TTL_SECS: i64 = 24 * 60 * 60;


#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgyModelsDiskCache {
    pub cached_at: String,
    pub models: Vec<RuntimeModelOption>,
}


#[derive(Debug, Clone)]
pub(super) struct AgyMemCacheEntry {
    pub(super) cached_at: String,
    pub(super) models: Vec<RuntimeModelOption>,
}


/// 039 S1 / I-135：Antigravity 基座模型进程内缓存（`profile_id` → 最近一次
/// `agy models` 非空聚合列表及时间戳）。
pub(super) static AGY_MODELS_CACHE: OnceLock<RwLock<HashMap<String, AgyMemCacheEntry>>> = OnceLock::new();

#[cfg_attr(test, allow(dead_code))]
pub(super) static AGY_STARTUP_REFRESH_RUNNING: AtomicBool = AtomicBool::new(false);


pub(super) fn agy_models_cache() -> &'static RwLock<HashMap<String, AgyMemCacheEntry>> {
    AGY_MODELS_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}


/// 写入该卡最近一次非空 `agy models` 聚合结果（锁中毒静默跳过，不影响主流程）。
pub(super) fn agy_models_cache_write(profile_id: &str, models: &[RuntimeModelOption]) {
    if let Ok(mut cache) = agy_models_cache().write() {
        cache.insert(
            profile_id.to_string(),
            AgyMemCacheEntry {
                cached_at: Utc::now().to_rfc3339(),
                models: models.to_vec(),
            },
        );
    }
}


/// 零网络读取该卡缓存；未命中（或锁中毒）返回空 Vec，由调用方回落兑底列表。
pub(super) fn agy_models_cache_read(profile_id: &str) -> Vec<RuntimeModelOption> {
    agy_models_cache()
        .read()
        .ok()
        .and_then(|cache| cache.get(profile_id).map(|e| e.models.clone()))
        .unwrap_or_default()
}


pub(super) fn agy_models_cache_read_entry(profile_id: &str) -> Option<(String, Vec<RuntimeModelOption>)> {
    agy_models_cache().read().ok().and_then(|cache| {
        cache
            .get(profile_id)
            .filter(|e| !e.models.is_empty())
            .map(|e| (e.cached_at.clone(), e.models.clone()))
    })
}


pub fn agy_disk_cache_path(data_dir: &FsPath) -> PathBuf {
    data_dir.join(AGY_DISK_CACHE_FILE)
}


pub fn agy_disk_cache_read(data_dir: &FsPath) -> Option<AgyModelsDiskCache> {
    let bytes = std::fs::read(agy_disk_cache_path(data_dir)).ok()?;
    let parsed: AgyModelsDiskCache = serde_json::from_slice(&bytes).ok()?;
    (!parsed.models.is_empty()).then_some(parsed)
}


pub fn agy_disk_cache_write(
    data_dir: &FsPath,
    models: &[RuntimeModelOption],
) -> anyhow::Result<String> {
    if models.is_empty() {
        anyhow::bail!("cannot write empty agy models disk cache");
    }
    let cached_at = Utc::now().to_rfc3339();
    let payload = AgyModelsDiskCache {
        cached_at: cached_at.clone(),
        models: models.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&payload)?;
    backup::atomic_write_file(&agy_disk_cache_path(data_dir), &bytes, false)?;
    Ok(cached_at)
}


pub fn agy_cache_is_stale(cached_at: Option<&str>) -> bool {
    let Some(raw) = cached_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) else {
        return true;
    };
    let age_secs = Utc::now()
        .signed_duration_since(parsed.with_timezone(&Utc))
        .num_seconds();
    age_secs >= AGY_CACHE_TTL_SECS
}


/// D3 (C158): build the `base/level -> official display label` map applied by
/// the agy write path. TOML `[models.fallback.*]` labels are the static base;
/// live sources overlay them in priority order: per-profile memory cache ->
/// shared disk cache -> the profile's persisted `cached_models` snapshot.
pub(crate) fn build_agy_model_labels(
    data_dir: &FsPath,
    user_home: &FsPath,
    profile_id: Option<&str>,
    cached_models: Option<&[RuntimeModelOption]>,
) -> HashMap<String, String> {
    let mut labels: HashMap<String, String> = HashMap::new();
    if let Some(config) = load_agent_config_for_paths(AgentKind::Antigravity, data_dir, user_home) {
        for model in &config.models.fallback {
            labels.insert(
                crate::providers::agy_label_lookup_key(&model.id, None),
                model.display.clone(),
            );
            for (level, label) in &model.labels {
                labels.insert(
                    crate::providers::agy_label_lookup_key(&model.id, Some(level)),
                    label.clone(),
                );
            }
        }
    }

    let live_models: Vec<RuntimeModelOption> = profile_id
        .map(agy_models_cache_read)
        .filter(|models| !models.is_empty())
        .or_else(|| {
            agy_disk_cache_read(data_dir)
                .map(|cache| cache.models)
                .filter(|models| !models.is_empty())
        })
        .or_else(|| {
            cached_models
                .filter(|models| !models.is_empty())
                .map(|models| models.to_vec())
        })
        .unwrap_or_default();

    for option in live_models {
        // S8a / I-204：Orchestrator 变体已在面板侧合成为单条规范项。内存/磁盘
        // 缓存的变体展示名（Neon/Carbon/Argon）或裸名 `Orchestrator` 绝不能
        // 覆盖 TOML/内建兜底表里 `agy models` 实际认的规范展示名
        // `Orchestrator (Carbon)`（决定 settings.json `model` 写入值）。
        if is_agy_orchestrator_model_id(&option.id) {
            continue;
        }
        let Some(base_name) = option
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        labels.insert(
            crate::providers::agy_label_lookup_key(&option.id, None),
            base_name.to_string(),
        );
        let Some(levels) = option.reasoning_levels.as_ref() else {
            continue;
        };
        for level in levels {
            let Some(title) = agy_label_title(level) else {
                continue;
            };
            let suffix = format!("({title})");
            let label = if base_name.ends_with(&suffix) {
                base_name.to_string()
            } else {
                format!("{base_name} ({title})")
            };
            labels.insert(
                crate::providers::agy_label_lookup_key(&option.id, Some(level)),
                label,
            );
        }
    }
    labels
}


/// D3: title-cased agy thinking level used inside official display labels.
pub(super) fn agy_label_title(level: &str) -> Option<&'static str> {
    let canonical = AGY_RUNTIME_THINKING_LEVELS
        .iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(level.trim()))?;
    Some(match *canonical {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "XHigh",
        "max" => "Max",
        _ => return None,
    })
}


/// Resolve Antigravity models with fallback & staleness metadata:
/// `(models, is_fallback, cached_at, is_stale)`.
/// Priority: per-profile memory cache -> `<data_dir>/agy-models-cache.json` ->
/// per-profile `cached_models_json` -> `official_runtime_model_options`.
pub fn resolve_agy_models_with_meta(
    data_dir: Option<&FsPath>,
    summary: &ProfileSummary,
    persisted: Option<Vec<RuntimeModelOption>>,
) -> (Vec<RuntimeModelOption>, bool, Option<String>, bool) {
    let disk_cache = data_dir.and_then(agy_disk_cache_read);
    if let Some((mem_ts, mem_models)) = agy_models_cache_read_entry(&summary.id) {
        let cached_at = Some(mem_ts);
        let is_stale = agy_cache_is_stale(cached_at.as_deref());
        // S8a / I-204：旧内存缓存里的 3 个 Orchestrator 变体读时归一。
        return (
            collapse_agy_orchestrator_options(mem_models),
            false,
            cached_at,
            is_stale,
        );
    }
    if let Some(disk) = disk_cache {
        let is_stale = agy_cache_is_stale(Some(&disk.cached_at));
        // S8a / I-204：升级前落盘的旧磁盘缓存自动归一，无残留 3 项。
        return (
            collapse_agy_orchestrator_options(disk.models),
            false,
            Some(disk.cached_at),
            is_stale,
        );
    }
    if let Some(models) = persisted.filter(|m| !m.is_empty()) {
        return (
            collapse_agy_orchestrator_options(models),
            false,
            None,
            true,
        );
    }
    (
        official_runtime_model_options(AgentKind::Antigravity),
        true,
        None,
        true,
    )
}


pub fn detect_stale_agy_model(
    configured_model: Option<&str>,
    available_models: &[RuntimeModelOption],
    is_fallback: bool,
) -> (Option<String>, Vec<String>) {
    let Some(model) = configured_model.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, Vec::new());
    };
    // S8a / I-204：历史已落盘的 Orchestrator 变体（`Orchestrator (Neon)` /
    // `gemini-pro-orchestrator-argon` 等）经归一后与规范项比较，绝不误报过时。
    let canonical_model = canonicalize_agy_model_id(model);
    let present = available_models.iter().any(|opt| {
        canonicalize_agy_model_id(&opt.id).eq_ignore_ascii_case(canonical_model)
            || opt
                .name
                .as_deref()
                .is_some_and(|name| canonicalize_agy_model_id(name).eq_ignore_ascii_case(canonical_model))
    });
    if present {
        return (None, Vec::new());
    }
    let suggested: Vec<String> = available_models
        .iter()
        .take(5)
        .map(|o| o.id.clone())
        .collect();
    let warning = if is_fallback {
        format!(
            "当前默认模型「{model}」不在当前兜底模型列表中，建议点击「读取可用模型」刷新或切换推荐模型"
        )
    } else {
        format!("当前默认模型「{model}」已不在实机可用模型列表中（可能已过时或下线），请切换以下推荐模型")
    };
    (Some(warning), suggested)
}


/// Check whether `model_id` is valid against any available Antigravity cache
/// (memory -> disk -> per-profile DB cache). If zero cache exists anywhere,
/// fail-open (`true`) so uncached installations never lose explicit models.
pub fn is_agy_model_valid_in_cache(
    data_dir: Option<&FsPath>,
    profile_id: &str,
    cached_models: Option<&[RuntimeModelOption]>,
    model_id: &str,
) -> bool {
    let canonical_id = canonicalize_agy_model_id(model_id);
    if canonical_id.is_empty() {
        return false;
    }
    // S8a / I-204：Orchestrator 变体 id / 展示名统一归一后比较，历史落盘的
    // `gemini-pro-orchestrator-neon` 等值不会被静默判为无效。
    let matches = |models: &[RuntimeModelOption]| {
        models.iter().any(|m| {
            canonicalize_agy_model_id(&m.id).eq_ignore_ascii_case(canonical_id)
                || m.name
                    .as_deref()
                    .is_some_and(|name| canonicalize_agy_model_id(name).eq_ignore_ascii_case(canonical_id))
        })
    };
    let mem = agy_models_cache_read(profile_id);
    if !mem.is_empty() {
        return matches(&mem);
    }
    if let Some(disk) = data_dir.and_then(agy_disk_cache_read) {
        return matches(&disk.models);
    }
    if let Some(persisted) = cached_models.filter(|m| !m.is_empty()) {
        return matches(persisted);
    }
    true
}


pub async fn refresh_agy_models_into_caches(
    state: AppState,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let profiles = state.db.list_profiles(Some(AgentKind::Antigravity))?;
    let mut target: Option<(PathBuf, bool)> = None;
    let mut ordered: Vec<&ProfileSummary> = profiles.iter().collect();
    ordered.sort_by_key(|p| !p.is_active_default);
    for summary in ordered {
        if let Ok(Some(row)) = state.db.get_profile(&summary.id) {
            if let Ok(payload) = decrypt_row_payload(&state, &row) {
                if let Ok(resolved) = resolve_account_home(&payload, &state.config.user_home) {
                    target = Some(resolved);
                    break;
                }
            }
        }
    }
    let (target_home, is_host_default) =
        target.unwrap_or_else(|| (state.config.user_home.clone(), true));

    let models = agy_cli_models(&target_home, is_host_default).await?;
    if models.is_empty() {
        anyhow::bail!("`agy models` returned no model rows");
    }
    agy_disk_cache_write(&state.config.data_dir, &models)?;
    for p in &profiles {
        agy_models_cache_write(&p.id, &models);
        let _ = state.db.set_profile_cached_models(&p.id, Some(&models));
    }
    refresh_rotate_snapshot_best_effort(&state);
    Ok(models)
}


#[cfg_attr(test, allow(dead_code))]
pub fn spawn_agy_models_startup_refresh(state: AppState) {
    if AGY_STARTUP_REFRESH_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            AGY_STARTUP_REFRESH_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    tokio::spawn(async move {
        let _guard = ResetGuard;
        let has_override = std::env::var_os(AGY_MODELS_BIN_ENV)
            .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
        if !has_override && !crate::config::is_agent_cli_installed(AgentKind::Antigravity) {
            return;
        }
        if let Err(err) = refresh_agy_models_into_caches(state).await {
            tracing::warn!("I-135 background agy models refresh failed: {err}");
        }
    });
}


/// S8a / I-204：面板侧 Orchestrator 规范 id（3 个 agy 变体 Neon / Carbon /
/// Argon 合成后的唯一选项）。写入 `agy` 时仍使用其实际认的展示名
/// `Orchestrator (Carbon)`（由 TOML 兜底表 / `AGY_FALLBACK_MODEL_LABELS` 提供）。
pub(super) const AGY_ORCHESTRATOR_CANONICAL_ID: &str = "gemini-pro-orchestrator";


/// 忽略大小写判断 `id` 是否属于 Orchestrator 家族：规范 id、任意
/// `gemini-pro-orchestrator-*` 变体 id，或展示名 `Orchestrator` /
/// `Orchestrator (...)`。仅做字符串判断，绝不联网。
pub(super) fn is_agy_orchestrator_model_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower == AGY_ORCHESTRATOR_CANONICAL_ID
        || lower.starts_with("gemini-pro-orchestrator-")
        || lower == "orchestrator"
        || lower.starts_with("orchestrator (")
}


/// S8a / I-204：把 Orchestrator 变体 id / 展示名归一为规范 id；其余 id 仅
/// 去除首尾空白后原样返回。
pub(super) fn canonicalize_agy_model_id(id: &str) -> &str {
    if is_agy_orchestrator_model_id(id) {
        AGY_ORCHESTRATOR_CANONICAL_ID
    } else {
        id.trim()
    }
}


/// S8a / I-204：遍历列表，遇到首个 Orchestrator 项时在原位置插入单条规范项
/// `{ id: "gemini-pro-orchestrator", name: Some("Orchestrator"),
/// context_window: None, reasoning_levels: Some([]) }`，跳过后续重复变体；
/// 其余模型顺序与字段完全不变。幂等（对已归一列表再次调用结果不变）。
pub(super) fn collapse_agy_orchestrator_options(options: Vec<RuntimeModelOption>) -> Vec<RuntimeModelOption> {
    let mut collapsed: Vec<RuntimeModelOption> = Vec::with_capacity(options.len());
    let mut inserted = false;
    for option in options {
        let is_orchestrator = is_agy_orchestrator_model_id(&option.id)
            || option
                .name
                .as_deref()
                .is_some_and(is_agy_orchestrator_model_id);
        if is_orchestrator {
            if inserted {
                continue;
            }
            inserted = true;
            collapsed.push(RuntimeModelOption {
                id: AGY_ORCHESTRATOR_CANONICAL_ID.to_string(),
                name: Some("Orchestrator".to_string()),
                context_window: None,
                reasoning_levels: Some(Vec::new()),
            });
            continue;
        }
        collapsed.push(option);
    }
    collapsed
}


/// 解析 `agy models` stdout 为**基座模型聚合**列表（039 S1 / C015）：逐行取
/// `<slug>\t<Display Name>`（跳过空行、`Fetching available models` 提示行与
/// 无 `\t` 行）。`Display Name` 行尾形如 ` (<Effort>)` 且 `Effort` 忽略大小写
/// 命中 [`AGY_RUNTIME_THINKING_LEVELS`] 时：`effort` 取规范小写、`base_name`
/// 去尾并 `trim()`、`base_id` 在 slug 忽略大小写以 `-{effort}` 结尾时剥离该
/// 尾缀（否则保留 slug）；未命中（如 `Orchestrator (Neon)`）或无括号 →
/// `effort=None`、`base_id=slug`、`base_name=display_name`。按 `base_id`
/// 忽略大小写归并并保留首次出现顺序：已有基座补齐缺失 `name`、去重加入
/// `effort`；新基座 `reasoning_levels` 初始化为 `Some([effort])` 或显式
/// `Some([])`（无思考档位的模型**必须**是 `Some(vec![])` 而非 `None`：前端
/// `Array.isArray(declared) && declared.length===0` 据此显「无可用档位」，
/// `None` 会回落平台全集档位）。最终每个基座的 `reasoning_levels` 按阶梯序
/// `low→medium→high→xhigh→max` 排序。
pub(super) fn parse_agy_models_table(stdout: &str) -> Vec<RuntimeModelOption> {
    let mut bases: Vec<RuntimeModelOption> = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.contains("Fetching available models") {
            continue;
        }
        let Some((id, name)) = trimmed.split_once('\t') else {
            continue;
        };
        let slug = id.trim();
        if slug.is_empty() {
            continue;
        }
        let display = name.trim();

        // 行尾 ` (<Effort>)` 且 Effort 命中思考档位阶梯 → 拆出基座与档位。
        let mut effort: Option<&str> = None;
        let mut base_name = display;
        if display.ends_with(')') {
            if let Some(open) = display.rfind('(') {
                let inner = display[open + 1..display.len() - 1].trim();
                if let Some(hit) = AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .find(|level| inner.eq_ignore_ascii_case(level))
                {
                    effort = Some(hit);
                    base_name = display[..open].trim();
                }
            }
        }
        // slug 忽略大小写以 `-{effort}` 结尾 → 剥离该尾缀得到干净基座 id。
        let base_id = match effort {
            Some(eff) => strip_case_insensitive_suffix(slug, eff).unwrap_or(slug),
            None => slug,
        };

        if let Some(existing) = bases
            .iter_mut()
            .find(|base| base.id.eq_ignore_ascii_case(base_id))
        {
            // 已有基座：补齐缺失 name；本次有 effort 则去重加入档位。
            if existing.name.is_none() && !base_name.is_empty() {
                existing.name = Some(base_name.to_string());
            }
            if let Some(eff) = effort {
                let levels = existing.reasoning_levels.get_or_insert_with(Vec::new);
                if !levels.iter().any(|level| level.eq_ignore_ascii_case(eff)) {
                    levels.push(eff.to_string());
                }
            }
            continue;
        }
        bases.push(RuntimeModelOption {
            id: base_id.to_string(),
            name: (!base_name.is_empty()).then(|| base_name.to_string()),
            context_window: None,
            reasoning_levels: Some(match effort {
                Some(eff) => vec![eff.to_string()],
                // 无思考档位的基座显式 `Some([])`，绝不 `None`。
                None => Vec::new(),
            }),
        });
    }
    // 每个基座的档位按固定阶梯序排序（low→medium→high→xhigh→max）。
    for base in &mut bases {
        if let Some(levels) = base.reasoning_levels.as_mut() {
            levels.sort_by_key(|level| {
                AGY_RUNTIME_THINKING_LEVELS
                    .iter()
                    .position(|known| known.eq_ignore_ascii_case(level))
                    .unwrap_or(usize::MAX)
            });
        }
    }
    // S8a / I-204：3 个 Orchestrator 变体合成单条规范项（27 行样本 11 → 9 条）。
    collapse_agy_orchestrator_options(bases)
}


/// 忽略大小写剥离 `-{suffix}` 尾缀（须有前置 `-` 且剥离后非空），返回剥后前缀。
pub(super) fn strip_case_insensitive_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    if value.len() > suffix.len() + 1 {
        let (head, tail) = value.split_at(value.len() - suffix.len());
        if tail.eq_ignore_ascii_case(suffix) && head.ends_with('-') {
            return Some(&head[..head.len() - 1]);
        }
    }
    None
}


/// D2.3: strip ANSI CSI escape sequences from CLI output before parsing.
pub(super) fn strip_ansi_escape_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            // CSI: consume parameter/intermediate bytes up to the final byte.
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        }
    }
    out
}


/// D2.3 / R1-3: parse `opencode models` stdout. Supports:
/// - full JSON (`[...]` / `{"models":[...]}`) or per-line JSON objects;
/// - verbose text blocks (`<provider/model>` followed by a `{ ... "variants": ... }` block);
/// - plain one-per-line `provider/model` (plus optional `#v1,v2` variant suffix).
/// ANSI colors are stripped first, banners skipped, and ids deduped case-insensitively.
pub(super) fn parse_opencode_models_output(stdout: &str) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let upsert_option = |options: &mut Vec<RuntimeModelOption>, next: RuntimeModelOption| {
        if let Some(existing) = options
            .iter_mut()
            .find(|existing| existing.id.eq_ignore_ascii_case(&next.id))
        {
            if existing.name.is_none() && next.name.is_some() {
                existing.name = next.name;
            }
            if existing.context_window.is_none() && next.context_window.is_some() {
                existing.context_window = next.context_window;
            }
            if existing.reasoning_levels.is_none() && next.reasoning_levels.is_some() {
                existing.reasoning_levels = next.reasoning_levels;
            }
            return;
        }
        options.push(next);
    };
    let option_from_obj = |obj: &serde_json::Map<String, Value>| -> Option<RuntimeModelOption> {
        let id = ["id", "slug", "model"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(Value::as_str))
            .and_then(trimmed)?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .and_then(trimmed);
        let context_window = obj
            .get("limit")
            .and_then(|l| l.get("context"))
            .and_then(Value::as_u64)
            .or_else(|| obj.get("contextWindow").and_then(Value::as_u64));
        let reasoning_levels = opencode_extract_variants(obj);
        Some(RuntimeModelOption {
            id,
            name,
            context_window,
            reasoning_levels,
        })
    };

    let stripped_all = strip_ansi_escape_codes(stdout);
    let doc_trimmed = stripped_all.trim();
    if doc_trimmed.starts_with('[') || doc_trimmed.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(doc_trimmed) {
            if let Some(arr) = parsed
                .as_array()
                .or_else(|| parsed.get("models").and_then(Value::as_array))
            {
                for item in arr {
                    if let Some(opt) = item.as_object().and_then(&option_from_obj) {
                        upsert_option(&mut options, opt);
                    }
                }
                if !options.is_empty() {
                    return options;
                }
            } else if let Some(obj) = parsed.as_object() {
                if let Some(opt) = option_from_obj(obj) {
                    upsert_option(&mut options, opt);
                    return options;
                }
            }
        }
    }

    let lines: Vec<&str> = stripped_all.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx].trim();
        idx += 1;
        if line.is_empty() {
            continue;
        }
        // Single-line JSON object `{...}` (JSONL shape).
        if line.starts_with('{') && line.ends_with('}') {
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) {
                if let Some(opt) = option_from_obj(&obj) {
                    upsert_option(&mut options, opt);
                    continue;
                }
            }
        }
        // Verbose output: JSON metadata block attached to the last pushed model.
        if line.starts_with('{') {
            let mut depth = 0isize;
            let mut block = String::from(line);
            for ch in line.chars() {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth -= 1;
                }
            }
            while depth > 0 && idx < lines.len() {
                let next_line = lines[idx];
                idx += 1;
                block.push('\n');
                block.push_str(next_line);
                for ch in next_line.chars() {
                    if ch == '{' {
                        depth += 1;
                    } else if ch == '}' {
                        depth -= 1;
                    }
                }
            }
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&block) {
                if let Some(last) = options.last_mut() {
                    if last.name.is_none() {
                        last.name = obj.get("name").and_then(Value::as_str).and_then(trimmed);
                    }
                    if last.context_window.is_none() {
                        last.context_window = obj
                            .get("limit")
                            .and_then(|l| l.get("context"))
                            .and_then(Value::as_u64)
                            .or_else(|| obj.get("contextWindow").and_then(Value::as_u64));
                    }
                    if last.reasoning_levels.is_none() {
                        last.reasoning_levels = opencode_extract_variants(&obj);
                    }
                }
            }
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            continue;
        }
        // Multi-column rows are banners/headers unless one cell already looks
        // like a provider-qualified model id.
        let candidate = if line.split_whitespace().count() == 1 {
            line
        } else if let Some(token) = line.split_whitespace().find(|token| token.contains('/')) {
            token
        } else {
            continue;
        };
        if candidate.chars().any(char::is_whitespace)
            || !candidate.chars().any(|ch| ch.is_ascii_alphanumeric())
            || !candidate
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "/_.-:@#+,".contains(ch))
        {
            continue;
        }
        let (clean_id, inline_variants) = if let Some((id_part, variant_part)) =
            candidate.split_once('#')
        {
            let parsed_variants: Vec<String> = variant_part
                .split(',')
                .filter_map(trimmed)
                .collect();
            (
                id_part,
                (!parsed_variants.is_empty()).then_some(parsed_variants),
            )
        } else {
            (candidate, None)
        };
        if clean_id.is_empty() || clean_id.contains(',') {
            continue;
        }
        let header = clean_id.trim_end_matches(':').to_ascii_lowercase();
        if matches!(
            header.as_str(),
            "model"
                | "models"
                | "model-list"
                | "model_list"
                | "provider"
                | "providers"
                | "id"
                | "name"
                | "provider/model"
                | "provider/models"
                | "provider-model"
        ) {
            continue;
        }
        upsert_option(
            &mut options,
            RuntimeModelOption {
                id: clean_id.to_string(),
                name: None,
                context_window: None,
                reasoning_levels: inline_variants,
            },
        );
    }
    options
}


/// D2.3: run the TOML `live_command` directly (whitespace argv split, never
/// `sh -c`), with `HOME=user_home` and a hard 10s timeout. An empty
/// `AGENT_PANEL_OPENCODE_MODELS_BIN` override replaces argv[0] only.
/// `live_command == None` keeps the product default `opencode models`.
pub(crate) async fn opencode_cli_models(
    live_command: Option<&str>,
    user_home: &FsPath,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let command_line = live_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("opencode models");
    let mut parts = command_line.split_whitespace();
    let default_bin = parts.next().unwrap_or("opencode");
    let binary = std::env::var(OPENCODE_MODELS_BIN_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_bin.to_string());
    let mut command = tokio::process::Command::new(binary);
    for arg in parts {
        command.arg(arg);
    }
    command.env("HOME", user_home);
    let models_timeout = opencode_models_timeout();
    let output = tokio::time::timeout(models_timeout, command.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（{}s）", models_timeout.as_secs()))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    Ok(parse_opencode_models_output(&String::from_utf8_lossy(
        &output.stdout,
    )))
}


/// 在该账号隔离 env 下执行原版 `agy models`（零 `-p`、10s 硬超时、argv 逐项
/// 直传绝不经 `sh -c` 拼接）。二进制缺失 / 非零退出 / 超时 → Err。
pub(super) async fn agy_cli_models(
    target_home: &FsPath,
    is_host_default: bool,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    agy_cli_models_with_command(None, target_home, is_host_default).await
}


/// D2.3: same isolated-env `agy models` probe, but argv comes from the TOML
/// `live_command` when present (`None` keeps `agy models`). The
/// `AGENT_PANEL_AGY_MODELS_BIN` override still replaces argv[0].
pub(super) async fn agy_cli_models_with_command(
    live_command: Option<&str>,
    target_home: &FsPath,
    is_host_default: bool,
) -> anyhow::Result<Vec<RuntimeModelOption>> {
    let command_line = live_command
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .unwrap_or("agy models");
    let mut parts = command_line.split_whitespace();
    let default_bin = parts.next().unwrap_or("agy");
    let binary = std::env::var(AGY_MODELS_BIN_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default_bin.to_string());
    let mut command = tokio::process::Command::new(binary);
    for arg in parts {
        command.arg(arg);
    }
    for (key, value) in build_account_env(target_home, is_host_default) {
        command.env(key, value);
    }
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| anyhow::anyhow!("超时（10s）"))?
        .map_err(|e| anyhow::anyhow!("执行失败: {e}"))?;
    if !output.status.success() {
        anyhow::bail!("退出码 {:?}", output.status.code());
    }
    Ok(parse_agy_models_table(&String::from_utf8_lossy(
        &output.stdout,
    )))
}


/// `POST /profiles/{id}/runtime-settings/refresh-models` — 实时拉模。
/// API 卡：解密 payload 复用探测通道实时拉上游 `/models`，与卡片已配模型合并
/// 去重（保留卡片元数据，补入上游新模型；绝不返回任何密钥）；失败降级返回本地
/// 已知候选并附 warning。官方卡：Codex 读宿主 models_cache.json；Pi/OMP 读宿主
/// models.json + `--list-models`（5s 超时）；Claude/OpenCode/Grok 合并官方内置
/// 列表与宿主配置文件。其他平台绝无任何网络请求。
pub async fn refresh_profile_runtime_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<RefreshRuntimeModelsResponse>, ApiError> {
    let json = refresh_profile_runtime_models_inner(&state, &id).await?;
    // I-029: any successful model refresh also refreshes the read-only
    // rotate-capabilities snapshot file (best-effort, never blocks).
    refresh_rotate_snapshot_best_effort(&state);
    Ok(json)
}
