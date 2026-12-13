use super::*;


pub(super) fn unsupported_runtime_capabilities(agent: AgentKind) -> AgentRuntimeCapabilities {
    AgentRuntimeCapabilities {
        supported: false,
        note: Some(format!(
            "{} 暂不支持纯配置运行调优（无对应的 settings/config 键位）",
            agent
        )),
        ..Default::default()
    }
}


/// Default `<data_dir>` used by helpers that are not handed an `AppState`
/// (tests / legacy call sites). Mirrors `AppConfig::resolve`.
pub(super) fn default_agent_data_dir(user_home: &FsPath) -> PathBuf {
    std::env::var_os("AGENT_PANEL_DATA_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".agent-panel"))
}


/// Stage-088 S8 / D2.2: read the authoritative `config/agents/<id>.toml`
/// (with the engines.rs-compatible fallback chain) and derive the capability
/// matrix from it. Explicit paths keep callers/tests independent of the
/// process environment (only the documented env overrides are consulted).
pub(crate) fn runtime_capabilities_for_paths(
    agent: AgentKind,
    auth_kind: Option<AuthKind>,
    pi_subagents_installed: Option<bool>,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> AgentRuntimeCapabilities {
    match load_agent_config_for_paths(agent, data_dir, user_home) {
        Some(config) => config.capabilities(auth_kind, pi_subagents_installed),
        None => unsupported_runtime_capabilities(agent),
    }
}


/// Stage-088 S8 / D2.2: capability matrix for an agent + card auth kind.
/// `pi_subagents_installed = Some(false)` greys out Pi's subagent settings.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn runtime_capabilities_for(
    agent: AgentKind,
    auth_kind: Option<AuthKind>,
    pi_subagents_installed: Option<bool>,
) -> AgentRuntimeCapabilities {
    let user_home = crate::config::resolve_user_home().unwrap_or_default();
    let data_dir = default_agent_data_dir(&user_home);
    runtime_capabilities_for_paths(
        agent,
        auth_kind,
        pi_subagents_installed,
        &data_dir,
        &user_home,
    )
}


/// Legacy wrapper kept for tests and call sites without card context.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn runtime_capabilities(agent: AgentKind) -> AgentRuntimeCapabilities {
    runtime_capabilities_for(agent, None, None)
}


/// 089 整改：能力裁剪共享 helper（读滤 / 存清同源）。完全以传入的能力矩阵
/// 字段为判据，不写死任何引擎名或鉴权名单；只改内存副本，调用方负责决定
/// 是否落库（读路径绝不落库）。
pub(crate) fn strip_unsupported_runtime_settings(
    settings: &mut ProfileRuntimeSettings,
    caps: &AgentRuntimeCapabilities,
) {
    if !caps.supports_default_model {
        settings.default_model = None;
    }
    if !caps.supports_global_thinking {
        settings.default_thinking_level = None;
    }
    if !caps.supports_per_model_thinking {
        settings.model_thinking_levels.clear();
    }
    if !caps.supports_subagent_model {
        settings.subagent_model = None;
        settings.subagent_model_force = None;
    }
    if !caps.supports_subagent_thinking {
        settings.subagent_thinking_level = None;
    }
    if !caps.supports_auto_compact_toggle {
        settings.auto_compact_enabled = None;
    }
    if !caps.supports_auto_compact_trigger {
        settings.auto_compact_trigger_tokens = None;
        settings.auto_compact_trigger_expr = None;
    }
    if !caps.supports_keep_recent_tokens {
        settings.auto_compact_keep_recent_tokens = None;
        settings.model_keep_recent_overrides.clear();
    }
    if !caps.supports_per_model_compact {
        settings.model_compact_overrides.clear();
    }
}


/// Curated official model lists for supported agents (no secrets involved).
/// Stage-088 S8 / D2.3: sourced from `[models.fallback]` in the agent TOML.
pub(crate) fn official_runtime_model_options(agent: AgentKind) -> Vec<RuntimeModelOption> {
    let user_home = crate::config::resolve_user_home().unwrap_or_default();
    let data_dir = default_agent_data_dir(&user_home);
    official_runtime_model_options_for_paths(agent, &data_dir, &user_home)
}


/// D2.3/AT7: load the `[models]` owning definition. The documented stage
/// harness may point `AGENT_PANEL_AGENTS_DIR` at an explicit agents directory;
/// when unset (production) the shared `load_agent_config` resolution applies.
pub(super) fn load_agent_config_for_paths(
    agent: AgentKind,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> Option<crate::agent_config::AgentConfig> {
    let id = crate::agent_config::config_id_for_agent(agent)?;
    if let Some(raw) = std::env::var_os("AGENT_PANEL_AGENTS_DIR") {
        let text = raw.to_string_lossy();
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if let Ok(config) =
                crate::agent_config::load_agent_config_from_dir(FsPath::new(trimmed), id)
            {
                return Some(config);
            }
        }
    }
    Some(crate::agent_config::load_agent_config(
        id, data_dir, user_home,
    ))
}


pub(crate) fn official_runtime_model_options_for_paths(
    agent: AgentKind,
    data_dir: &FsPath,
    user_home: &FsPath,
) -> Vec<RuntimeModelOption> {
    let options = load_agent_config_for_paths(agent, data_dir, user_home)
        .map(|config| config.official_model_options())
        .unwrap_or_default();
    // S8a / I-204：Antigravity 的 3 个 Orchestrator 变体在面板侧合成为单条
    // 规范项（不做二级选单）；其余平台原样返回。
    if agent == AgentKind::Antigravity {
        return collapse_agy_orchestrator_options(options);
    }
    options
}


pub(super) fn codex_canonical_runtime_levels(raw_levels: &[Value]) -> Option<Vec<String>> {
    let levels: Vec<String> = raw_levels
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| CODEX_RUNTIME_EFFORT_LEVELS.contains(&s.as_str()))
        .collect();
    (!levels.is_empty()).then_some(levels)
}


// ============ 027 S2：单源双向同步（API 表单 ↔ runtime_settings） ============

pub(super) fn trimmed(value: &str) -> Option<String> {
    let t = value.trim();
    (!t.is_empty()).then(|| t.to_string())
}


/// Platforms whose API form shares ownership of `ProfileRuntimeSettings`
/// fields (main model / subagent model / Codex thinking levels). Only these
/// agents participate in the single-source bidirectional sync and lazy
/// back-fill of old API-key cards. D4（088 S2）：omp 退出配置体系，不再参与
/// 任何运行配置同步（仅历史档案只读展示）。
pub(crate) fn supports_runtime_settings_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Pi
            | AgentKind::Claude
            | AgentKind::Codex
            | AgentKind::Opencode
            | AgentKind::Grok
    )
}


/// Stage-028 S2: platforms whose API form owns a bidirectional enabled-model
/// list (`piModelConfigs` / `codexModelConfigs` / `opencodeModelConfigs`).
/// Claude is deliberately excluded: its API form is the four-slot mapping
/// (`claudeHaikuModel` / `claudeSonnetModel` / `claudeOpusModel` /
/// `claudeFableModel`), and runtime-side model additions must never touch
/// those slots.
pub(crate) fn supports_enabled_models_sync(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Pi | AgentKind::Omp | AgentKind::Codex | AgentKind::Opencode
    )
}


/// Extract the fields an agent's API form owns from a decrypted payload into
/// `ProfileRuntimeSettings`. Read-only over the payload. Fields outside the
/// API form's ownership (`auto_compact_enabled`, `auto_compact_keep_recent_tokens`,
/// `model_compact_overrides`, and Pi/OMP/Claude/OpenCode thinking levels)
/// stay at their defaults.
pub(crate) fn extract_runtime_settings_from_payload(
    agent: AgentKind,
    payload: &SecretPayload,
) -> ProfileRuntimeSettings {
    let opts = &payload.provider_options;
    let opt = |key: &str| opts.get(key).and_then(|s| trimmed(s));
    let flag_true = |key: &str| opts.get(key).map(|s| s.trim()).is_some_and(|s| s == "true");
    let default_model = payload.model.as_deref().and_then(trimmed);
    let mut settings = match agent {
        AgentKind::Codex => {
            let subagent_clear = opts
                .get("codexSubagentModelClear")
                .or_else(|| opts.get("subagentModelClear"))
                .map(|s| s.trim())
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
            let subagent_model = if subagent_clear {
                None
            } else {
                opt("codexSubagentModel").or_else(|| opt("subagentModel"))
            };
            // Any of the three clear flags also wipes the subagent effort.
            let subagent_effort_clear =
                subagent_clear || flag_true("codexSubagentReasoningEffortClear");
            let subagent_thinking_level = if subagent_effort_clear {
                None
            } else {
                opt("codexSubagentReasoningEffort")
            };
            let mut model_thinking_levels = HashMap::new();
            // `codexModelConfigs` JSON array: collect each item's id (`id`/
            // `model`/`slug`) with its whitelisted per-model reasoning level.
            if let Some(raw) = opts
                .get("codexModelConfigs")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
                    for item in items {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let Some(id) = ["id", "model", "slug"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                            .and_then(trimmed)
                        else {
                            continue;
                        };
                        let Some(level) = ["defaultReasoningLevel", "default_reasoning_level"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                        else {
                            continue;
                        };
                        let level = level.trim().to_ascii_lowercase();
                        if CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str()) {
                            model_thinking_levels.insert(id, level);
                        }
                    }
                }
            }
            ProfileRuntimeSettings {
                default_model,
                default_thinking_level: opt("codexReasoningEffort"),
                model_thinking_levels,
                subagent_model,
                subagent_thinking_level,
                ..ProfileRuntimeSettings::default()
            }
        }
        AgentKind::Claude => ProfileRuntimeSettings {
            default_model,
            subagent_model: opt("claudeSubagentModel").or_else(|| opt("subagentModel")),
            // `claudeAutoCompactWindow`: valid integer at/above the floor.
            auto_compact_trigger_tokens: opts
                .get("claudeAutoCompactWindow")
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|n| *n >= crate::providers::claude::CLAUDE_MIN_COMPACT_WINDOW),
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Pi | AgentKind::Omp => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                // Y6: 标准键 `subagentModel` 优先，旧别名 `piSubagentModel`
                // 仅兜底（与 overlay 写入顺序、前端 `subagentFieldFor` 读键一致）。
                opt("subagentModel").or_else(|| opt("piSubagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Opencode => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                opt("opencodeSubagentModel").or_else(|| opt("subagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        AgentKind::Grok => ProfileRuntimeSettings {
            default_model,
            subagent_model: if flag_true("subagentModelClear") {
                None
            } else {
                opt("grokSubagentModel").or_else(|| opt("subagentModel"))
            },
            ..ProfileRuntimeSettings::default()
        },
        _ => ProfileRuntimeSettings {
            default_model,
            ..ProfileRuntimeSettings::default()
        },
    };
    // Stage-028 S2: on form-owned platforms the extracted model list doubles
    // as the `enabled_models` snapshot (configs first, then the profile's own
    // default model), so add/remove in the form reaches the runtime-side
    // catalog sync without a second write. Empty extraction stays `None`
    // (stage-027 providers keep their `None` behavior untouched).
    if supports_enabled_models_sync(agent) {
        let opts = runtime_model_options_from_payload(agent, payload);
        settings.enabled_models = (!opts.is_empty()).then_some(opts);
    }
    settings
}


/// Merge an API-form payload into the persisted runtime settings: the payload
/// overwrites only the fields its platform's form owns; everything else
/// (auto-compact toggles, per-model compact overrides, non-Codex thinking
/// levels, ...) is preserved verbatim from `existing`.
pub(crate) fn merge_api_payload_into_runtime_settings(
    agent: AgentKind,
    payload: &SecretPayload,
    existing: Option<ProfileRuntimeSettings>,
) -> ProfileRuntimeSettings {
    let mut merged = existing.unwrap_or_default();
    let extracted = extract_runtime_settings_from_payload(agent, payload);
    // All supported platforms: the form owns the main model + subagent model.
    merged.default_model = extracted.default_model;
    merged.subagent_model = extracted.subagent_model;
    // Stage-028 S2: the form's model list is the enabled-model source of
    // truth — add/remove a model in the form and the runtime snapshot (and
    // with it the third-party provider catalogs) follows immediately.
    if supports_enabled_models_sync(agent) {
        merged.enabled_models = extracted.enabled_models;
    }
    match agent {
        AgentKind::Codex => {
            merged.default_thinking_level = extracted.default_thinking_level;
            merged.model_thinking_levels = extracted.model_thinking_levels;
            merged.subagent_thinking_level = extracted.subagent_thinking_level;
        }
        AgentKind::Claude => {
            // Only sync the Compact window when the form explicitly carries
            // `claudeAutoCompactWindow`; an absent key keeps the existing
            // value so runtime-configured windows are never wiped by a form
            // that simply doesn't render the field.
            if payload
                .provider_options
                .contains_key("claudeAutoCompactWindow")
            {
                merged.auto_compact_trigger_tokens = extracted.auto_compact_trigger_tokens;
            }
            // R3: 显式清除标记 `claudeAutoCompactWindowClear == "true"` 清空
            // 持久化窗口（后置判定：与窗口值同时出现时清除优先）；该临时键
            // 由调用方在落盘前剔除，密文中永不出现。
            if payload
                .provider_options
                .get("claudeAutoCompactWindowClear")
                .map(|s| s.trim())
                == Some("true")
            {
                merged.auto_compact_trigger_tokens = None;
            }
        }
        _ => {}
    }
    merged
}


/// Project persisted runtime settings onto the API view (summary.model +
/// provider_options). Purely a read-only view transformation over an
/// already-decrypted in-memory payload — callers never persist the mutated
/// copy, so the encrypted payload stays byte-identical (AT2).
pub(crate) fn apply_runtime_settings_overlay_to_api_view(
    agent: AgentKind,
    rt: &ProfileRuntimeSettings,
    model: &mut Option<String>,
    provider_options: &mut HashMap<String, String>,
) {
    // Authoritative main-model sync: only when a configurable agent supports
    // runtime default_model does runtime_settings project onto `model`;
    // supported agents with default_model=no (e.g. Grok) keep the card's own
    // `profiles.model`. (`!caps.supported` retains legacy helper behavior for
    // deactivated/unsupported unit-test fixtures.)
    let view_caps = runtime_capabilities_for(agent, Some(AuthKind::ApiKey), None);
    if !view_caps.supported || view_caps.supports_default_model {
        *model = rt.default_model.clone();
    }

    let subagent_key = match agent {
        AgentKind::Claude => "claudeSubagentModel",
        AgentKind::Codex => "codexSubagentModel",
        // Pi/OMP: the frontend `ProfileFormModal.subagentFieldFor` reads the
        // generic `subagentModel` key — the legacy `piSubagentModel` alias
        // must only ever be cleaned up, never written.
        AgentKind::Pi | AgentKind::Omp => "subagentModel",
        AgentKind::Opencode => "opencodeSubagentModel",
        AgentKind::Grok => "grokSubagentModel",
        _ => "",
    };
    if !subagent_key.is_empty() {
        match rt
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(m) => {
                provider_options.insert(subagent_key.to_string(), m.to_string());
                // A concrete value supersedes the clear flags and stale
                // aliases so the form round-trips without conflicts. For
                // Pi/OMP the platform key IS the generic `subagentModel`,
                // so only the legacy `piSubagentModel` alias is cleared —
                // never the value just written.
                provider_options.remove("codexSubagentModelClear");
                provider_options.remove("subagentModelClear");
                if subagent_key == "subagentModel" {
                    provider_options.remove("piSubagentModel");
                } else {
                    provider_options.remove("subagentModel");
                }
            }
            None => {
                provider_options.remove(subagent_key);
                provider_options.remove("subagentModel");
                provider_options.remove("piSubagentModel");
            }
        }
    }

    if agent == AgentKind::Codex {
        match rt
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) => {
                provider_options.insert("codexReasoningEffort".to_string(), level.to_string());
            }
            None => {
                provider_options.remove("codexReasoningEffort");
            }
        }
        match rt
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) => {
                provider_options.insert(
                    "codexSubagentReasoningEffort".to_string(),
                    level.to_string(),
                );
                provider_options.remove("codexSubagentReasoningEffortClear");
                provider_options.remove("codexSubagentModelClear");
                provider_options.remove("subagentModelClear");
            }
            None => {
                provider_options.remove("codexSubagentReasoningEffort");
            }
        }
        // Per-entry sync inside the existing `codexModelConfigs` JSON array:
        // a configured level is written, an unconfigured one removes both key
        // spellings. Entries without a recognizable id are left untouched, and
        // the array is only re-serialized when something actually changed.
        if let Some(raw) = provider_options
            .get("codexModelConfigs")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
                let mut changed = false;
                let mut updated = Vec::with_capacity(items.len());
                for item in items {
                    let mut item = item;
                    if let Some(obj) = item.as_object_mut() {
                        let id = ["id", "model", "slug"]
                            .iter()
                            .find_map(|k| obj.get(*k).and_then(Value::as_str))
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(id) = id {
                            let hit = rt
                                .model_thinking_levels
                                .iter()
                                .find(|(m, _)| m.trim() == id)
                                .map(|(_, level)| level.trim().to_ascii_lowercase())
                                .filter(|level| {
                                    CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str())
                                });
                            match hit {
                                Some(level) => {
                                    obj.insert(
                                        "defaultReasoningLevel".to_string(),
                                        Value::String(level),
                                    );
                                    changed = true;
                                }
                                None => {
                                    if obj.remove("defaultReasoningLevel").is_some()
                                        || obj.remove("default_reasoning_level").is_some()
                                    {
                                        changed = true;
                                    }
                                }
                            }
                        }
                    }
                    updated.push(item);
                }
                if changed {
                    provider_options.insert(
                        "codexModelConfigs".to_string(),
                        Value::Array(updated).to_string(),
                    );
                }
            }
        }
    }

    if agent == AgentKind::Claude {
        match rt.auto_compact_trigger_tokens {
            Some(n) => {
                provider_options.insert("claudeAutoCompactWindow".to_string(), n.to_string());
            }
            None => {
                provider_options.remove("claudeAutoCompactWindow");
            }
        }
        // R3: 临时清除标记只服务于 merge 判定，视图永不回显，防表单回环
        // 把标记带回下一次提交。
        provider_options.remove("claudeAutoCompactWindowClear");
    }

    // Stage-028 S2: authoritative enabled-models projection. A non-empty
    // `enabled_models` snapshot rebuilds the form's JSON array key in
    // snapshot order: ids already present keep their full original JSON
    // object (`compat` / `input` / `maxTokens` / `reasoning` / … survive),
    // new ids get the platform's standard entry, ids missing from the
    // snapshot are removed. Codex additionally carries
    // `defaultReasoningLevel` from `model_thinking_levels` on new entries
    // (existing entries were already synced above). Claude never reaches
    // this branch (`supports_enabled_models_sync` == false), so its four
    // mapping slots are structurally untouched.
    if supports_enabled_models_sync(agent) {
        // I-064: Pi native builtin cards (`piNativeBuiltin == "true"`) never
        // project `enabled_models` into `piModelConfigs` — the disk
        // models.json must stay an empty shell (zero-write invariant), so the
        // form-side rebuild is skipped entirely for them.
        let pi_native_builtin_skip = agent == AgentKind::Pi
            && provider_options
                .get("piNativeBuiltin")
                .map(|s| s.trim())
                .is_some_and(|s| s.eq_ignore_ascii_case("true"));
        if !pi_native_builtin_skip {
            if let Some(enabled) = rt
                .enabled_models
                .as_ref()
                .filter(|models| !models.is_empty())
            {
                let key = match agent {
                    AgentKind::Pi | AgentKind::Omp => "piModelConfigs",
                    AgentKind::Codex => "codexModelConfigs",
                    AgentKind::Opencode => "opencodeModelConfigs",
                    _ => "",
                };
                if !key.is_empty() {
                    let id_keys: &[&str] = if agent == AgentKind::Codex {
                        &["id", "model", "slug"]
                    } else {
                        &["id"]
                    };
                    let original = provider_options
                        .get(key)
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                        .and_then(|val| val.as_array().cloned())
                        .unwrap_or_default();
                    fn entry_id<'a>(item: &'a Value, id_keys: &[&str]) -> Option<&'a str> {
                        item.as_object().and_then(|obj| {
                            id_keys.iter().find_map(|k| {
                                obj.get(*k)
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|id| !id.is_empty())
                            })
                        })
                    }
                    let mut rebuilt: Vec<Value> = Vec::with_capacity(enabled.len());
                    let mut seen: Vec<&str> = Vec::with_capacity(enabled.len());
                    for option in enabled {
                        let id = option.id.trim();
                        if id.is_empty() || seen.contains(&id) {
                            continue;
                        }
                        seen.push(id);
                        if let Some(existing) = original
                            .iter()
                            .find(|item| entry_id(item, id_keys) == Some(id))
                        {
                            rebuilt.push(existing.clone());
                            continue;
                        }
                        rebuilt.push(enabled_models_standard_entry(agent, option, rt));
                    }
                    let rebuilt_raw = Value::Array(rebuilt).to_string();
                    if provider_options.get(key).map(|s: &String| s.trim())
                        != Some(rebuilt_raw.as_str())
                    {
                        provider_options.insert(key.to_string(), rebuilt_raw);
                    }
                }
            }
        }
    }
}


/// Standard JSON entry the enabled-models projection synthesizes for a model
/// id that has no existing entry in the form's array (stage-028 S2):
/// Pi/OMP `{ id, name, reasoning: true, input: ["text"], contextWindow? }`,
/// Codex `{ id, displayName?, contextWindow?, reasoningLevels?,
/// defaultReasoningLevel? }`, OpenCode `{ id, name?, contextWindow? }`.
pub(super) fn enabled_models_standard_entry(
    agent: AgentKind,
    option: &RuntimeModelOption,
    rt: &ProfileRuntimeSettings,
) -> Value {
    let id = option.id.trim();
    let name = option
        .name
        .clone()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    let mut entry = serde_json::Map::new();
    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            entry.insert(
                "name".to_string(),
                Value::String(name.unwrap_or_else(|| id.to_string())),
            );
            entry.insert("reasoning".to_string(), Value::Bool(true));
            entry.insert("input".to_string(), json!(["text"]));
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
        }
        AgentKind::Codex => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            if let Some(name) = name {
                entry.insert("displayName".to_string(), Value::String(name));
            }
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
            if let Some(levels) = option
                .reasoning_levels
                .as_ref()
                .filter(|levels| !levels.is_empty())
            {
                entry.insert("reasoningLevels".to_string(), json!(levels));
            }
            let level = rt
                .model_thinking_levels
                .iter()
                .find(|(model, _)| model.trim() == id)
                .map(|(_, level)| level.trim().to_ascii_lowercase())
                .filter(|level| CODEX_RUNTIME_EFFORT_LEVELS.contains(&level.as_str()));
            if let Some(level) = level {
                entry.insert("defaultReasoningLevel".to_string(), Value::String(level));
            }
        }
        _ => {
            entry.insert("id".to_string(), Value::String(id.to_string()));
            if let Some(name) = name {
                entry.insert("name".to_string(), Value::String(name));
            }
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
        }
    }
    Value::Object(entry)
}


/// 老 API 卡惰性迁移：ApiKey 卡缺 `runtime_settings` 时解密提取一次并回填
/// `runtime_settings_json`（用原 `updated_at`，不改变卡片新鲜度），返回提取值；
/// 官方鉴权卡原样返回现有值（首次为 None）。回填一次后，列表/详情查询零解密。
pub(crate) fn ensure_api_runtime_settings_seeded(
    state: &AppState,
    row: &ProfileRow,
) -> Result<Option<ProfileRuntimeSettings>, ApiError> {
    if row.summary.runtime_settings.is_none()
        && row.summary.auth_kind == AuthKind::ApiKey
        && supports_runtime_settings_agent(row.summary.agent)
    {
        let payload = decrypt_row_payload(state, row)?;
        let extracted = extract_runtime_settings_from_payload(row.summary.agent, &payload);
        if !extracted.is_empty() {
            state.db.update_runtime_settings(
                &row.summary.id,
                Some(&extracted),
                &row.summary.updated_at,
            )?;
            return Ok(Some(extracted));
        }
    }
    Ok(row.summary.runtime_settings.clone())
}


/// One `[models."<alias>"]` entry extracted from a Kimi Code `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KimiConfigModel {
    /// Editor-facing model option (id/name/context window/effort levels).
    pub option: RuntimeModelOption,
    /// The model's own default effort level, when declared.
    pub default_effort: Option<String>,
}


/// Extract Kimi Code `[models."<alias>"]` entries from a `config.toml`:
/// `display_name` / `support_efforts` (string array; explicit empty AND
/// absent key both stay `Some(vec![])` = 明确无思考档位，对齐真实
/// `K2.7 Code Highspeed` 行为；键存在但非数组维持 `None` 未知) /
/// `default_effort` / `max_context_size`.
/// Zero network, zero secrets.
pub fn kimi_models_from_config_toml(toml_str: &str) -> Vec<KimiConfigModel> {
    let Ok(doc) = toml_str.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let Some(models_tbl) = doc.get("models").and_then(|v| v.as_table()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (alias, item) in models_tbl.iter() {
        let Some(tbl) = item.as_table() else {
            continue;
        };
        let display_name = tbl
            .get("display_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let support_efforts = match tbl.get("support_efforts") {
            // C022-c：`support_efforts` 键缺失 = 明确「无思考档位」
            // （`Some(vec![])`，对齐真实 `K2.7 Code Highspeed` 行为；`None`
            // 会让 rotate 快照回落平台档位）；键存在但非数组（legacy bool）
            // 维持 `None`（未知）。
            None => Some(Vec::new()),
            Some(v) => v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<String>>()
            }),
        };
        let default_effort = tbl
            .get("default_effort")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context_window = tbl
            .get("max_context_size")
            .and_then(|v| v.as_integer())
            .map(|v| v.max(0) as u64);
        out.push(KimiConfigModel {
            option: RuntimeModelOption {
                id: alias.to_string(),
                name: display_name,
                context_window,
                reasoning_levels: support_efforts,
            },
            default_effort,
        });
    }
    out
}


/// Extract model options for an API-key card from its `provider_options`
/// (`*ModelConfigs` declarations or Claude model slots). Never returns keys,
/// base URLs, or any other secret — ids/names/windows/effort levels only.
pub(super) fn runtime_model_options_from_payload(
    agent: AgentKind,
    payload: &SecretPayload,
) -> Vec<RuntimeModelOption> {
    let mut options: Vec<RuntimeModelOption> = Vec::new();
    let parse_json_array = |raw: Option<&String>| -> Vec<Value> {
        let Some(raw) = raw.map(|s: &String| s.trim()).filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Array(items)) => items,
            _ => Vec::new(),
        }
    };
    let push_option = |options: &mut Vec<RuntimeModelOption>,
                       id: &str,
                       name: Option<String>,
                       context_window: Option<u64>,
                       reasoning_levels: Option<Vec<String>>| {
        let id = id.trim();
        if id.is_empty()
            || options
                .iter()
                .any(|existing| existing.id.eq_ignore_ascii_case(id))
        {
            return;
        }
        options.push(RuntimeModelOption {
            id: id.to_string(),
            name: name.filter(|n| !n.trim().is_empty()),
            context_window,
            reasoning_levels,
        });
    };

    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            for cfg in crate::providers::pi::parse_pi_model_configs(
                payload.provider_options.get("piModelConfigs"),
            ) {
                push_option(&mut options, &cfg.id, cfg.name, cfg.context_window, None);
            }
        }
        AgentKind::Codex => {
            for item in parse_json_array(payload.provider_options.get("codexModelConfigs")) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let id = ["id", "model", "slug"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_str));
                let Some(id) = id else { continue };
                let name = ["displayName", "name"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_str))
                    .map(str::to_string);
                let window = ["contextWindow", "context_window"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_u64));
                let levels = ["reasoningLevels", "reasoning_levels"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_array))
                    .and_then(|arr| codex_canonical_runtime_levels(arr));
                push_option(&mut options, id, name, window, levels);
            }
        }
        AgentKind::Opencode => {
            for item in parse_json_array(payload.provider_options.get("opencodeModelConfigs")) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(id) = obj.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let name = obj.get("name").and_then(Value::as_str).map(str::to_string);
                let window = ["contextWindow", "context_window"]
                    .iter()
                    .find_map(|k| obj.get(*k).and_then(Value::as_u64));
                let variants = opencode_extract_variants(obj);
                push_option(&mut options, id, name, window, variants);
            }
        }
        AgentKind::Claude => {
            // Claude slots: each configured tier model is a selectable option.
            for slot in [
                "claudeHaikuModel",
                "claudeSonnetModel",
                "claudeOpusModel",
                "claudeFableModel",
            ] {
                if let Some(id) = payload.provider_options.get(slot) {
                    push_option(&mut options, id, None, None, None);
                }
            }
        }
        AgentKind::Kimi => {
            // Kimi Code cards: model catalog lives in the captured
            // `config.toml` `[models]` table (zero network, zero secrets).
            for cfg in kimi_models_from_config_toml(
                payload
                    .files
                    .get(crate::providers::kimi::CONFIG_FILE_KEY)
                    .map(String::as_str)
                    .unwrap_or(""),
            ) {
                push_option(
                    &mut options,
                    &cfg.option.id,
                    cfg.option.name,
                    cfg.option.context_window,
                    cfg.option.reasoning_levels,
                );
            }
        }
        _ => {}
    }

    // Fallback: the profile's own default model is always selectable.
    if let Some(model) = payload
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        push_option(&mut options, model, None, None, None);
    }
    options
}


/// Rich apply context for callers that already hold a decrypted payload
/// (activate / isolated-instance launch). The decryption itself belongs to the
/// auth channel; this function adds no additional decryption.
pub fn runtime_apply_context(agent: AgentKind, payload: &SecretPayload) -> RuntimeApplyContext {
    let is_third_party_api = payload
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || payload
            .base_url
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let provider_id = match agent {
        AgentKind::Pi | AgentKind::Omp => {
            Some(crate::providers::pi::resolve_provider_and_api(payload).0)
        }
        AgentKind::Opencode => Some(crate::providers::opencode::resolve_provider_id(payload)),
        _ => None,
    };
    let mut model_windows: HashMap<String, u64> = HashMap::new();
    match agent {
        AgentKind::Pi | AgentKind::Omp => {
            for cfg in crate::providers::pi::parse_pi_model_configs(
                payload.provider_options.get("piModelConfigs"),
            ) {
                if let Some(window) = cfg.context_window {
                    model_windows.insert(cfg.id, window);
                }
            }
        }
        AgentKind::Codex | AgentKind::Opencode => {
            let key = if agent == AgentKind::Codex {
                "codexModelConfigs"
            } else {
                "opencodeModelConfigs"
            };
            if let Some(raw) = payload.provider_options.get(key) {
                if let Ok(serde_json::Value::Array(items)) =
                    serde_json::from_str::<serde_json::Value>(raw)
                {
                    for item in items {
                        let Some(obj) = item.as_object() else {
                            continue;
                        };
                        let Some(id) = obj
                            .get("id")
                            .or_else(|| obj.get("model"))
                            .or_else(|| obj.get("slug"))
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        if let Some(window) = obj
                            .get("contextWindow")
                            .or_else(|| obj.get("context_window"))
                            .and_then(Value::as_u64)
                            .filter(|w| *w > 0)
                        {
                            model_windows.insert(id.trim().to_string(), window);
                        }
                    }
                }
            }
        }
        _ => {}
    }
    RuntimeApplyContext {
        is_third_party_api,
        provider_id,
        model_windows,
        ..Default::default()
    }
}


/// Secret-free apply context for the pure-config update path: built only from
/// the non-secret `ProfileSummary` (auth kind / base url / model). The PUT
/// handler never decrypts `encrypted_payload` (AT2 red line).
pub fn runtime_context_from_summary(
    agent: AgentKind,
    summary: &ProfileSummary,
) -> RuntimeApplyContext {
    let is_third_party_api = summary.auth_kind == AuthKind::ApiKey;
    let provider_id = match agent {
        AgentKind::Pi | AgentKind::Omp => Some(
            crate::providers::pi::infer_provider_and_api(
                summary.base_url.as_deref(),
                summary.model.as_deref(),
            )
            .0
            .to_string(),
        ),
        AgentKind::Opencode => Some(crate::providers::opencode::derive_provider_id(
            summary.base_url.as_deref(),
        )),
        _ => None,
    };
    // Model windows live in the encrypted payload's provider_options; the
    // pure-config channel reads no secrets, so compaction reserve derivation
    // falls back to the 1M default window inside the provider helpers.
    RuntimeApplyContext {
        is_third_party_api,
        provider_id,
        model_windows: HashMap::new(),
        ..Default::default()
    }
}


pub(crate) fn validate_runtime_settings(
    agent: AgentKind,
    capabilities: &AgentRuntimeCapabilities,
    settings: &ProfileRuntimeSettings,
) -> Result<(), ApiError> {
    validate_runtime_settings_with_models(agent, capabilities, &[], settings)
}
