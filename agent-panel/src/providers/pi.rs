use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic,
    AgentProvider, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const AUTH_FILE_KEY: &str = "auth.json";
pub const MODELS_FILE_KEY: &str = "models.json";
pub const SETTINGS_FILE_KEY: &str = "settings.json";

/// Pi 1.6.0 native builtin provider ids. models.json may only *override*
/// baseUrl/apiKey/name for these and must never replace their builtin model
/// catalog entries with local definitions. Covers both the multi-protocol
/// aggregates (`opencode` / `opencode-go`, 4–5 protocol variants per id — a
/// single-protocol node would shadow Pi's builtin routing) and the
/// single-protocol coding vendors (zai/zai-coding-cn/deepseek/moonshotai*/
/// kimi-coding).
pub const NATIVE_BUILTIN_PROVIDERS: &[&str] = &[
    "zai-coding-cn",
    "zai",
    "deepseek",
    "moonshotai",
    "moonshotai-cn",
    "kimi-coding",
    "opencode",
    "opencode-go",
];

pub struct PiProvider;

/// Stage-049 Pi-family root directory: every Pi-engine CLI keeps its state in
/// `<home>/<engine-root>/agent` — `AgentKind::Pi` maps to `~/.pi/agent` and
/// `AgentKind::Omp` maps to `~/.omp/agent` (physically separate trees so the
/// two engines never share or overwrite each other's auth/models/settings
/// files). Any other agent must not call this; in release builds it falls
/// back to the Pi directory (documented seam), while debug builds assert.
pub fn pi_family_dir(user_home: &Path, agent: AgentKind) -> PathBuf {
    match agent {
        AgentKind::Omp => user_home.join(".omp").join("agent"),
        // Release-build fallback keeps the historical Pi behavior for any
        // stray caller; debug builds surface the misuse immediately.
        other => {
            debug_assert!(
                other == AgentKind::Pi,
                "pi_family_dir is Pi-family only (pi/omp), got {other}"
            );
            user_home.join(".pi").join("agent")
        }
    }
}

/// Read an existing file for a merge-and-rewrite write path: missing
/// file yields `None`, any other read failure aborts the write.
fn read_existing_file_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// Parse an existing JSON object for a merge-and-rewrite write path.
/// Missing or purely-whitespace content initializes an empty object;
/// any other non-empty content that fails to parse (or is not a JSON
/// object) is an error so a corrupt existing file is never silently
/// cleared and overwritten.
fn parse_existing_json_object(existing: Option<&[u8]>, context: &str) -> Result<Value> {
    let Some(bytes) = existing else {
        return Ok(json!({}));
    };
    if bytes.is_empty() || bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(bytes).with_context(|| context.to_string())?;
    if !value.is_object() {
        bail!("{context}: root must be a JSON object");
    }
    Ok(value)
}

/// Parse a snapshot JSON object carried inside a payload. Whitespace
/// snapshots merge nothing; corrupt or non-object snapshots abort the
/// write instead of being silently dropped.
fn parse_snapshot_json_object(bytes: &[u8], context: &str) -> Result<Value> {
    if bytes.is_empty() || bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_slice(bytes).with_context(|| context.to_string())?;
    if !value.is_object() {
        bail!("{context}: root must be a JSON object");
    }
    Ok(value)
}

/// Builtin catalog endpoint per native provider id. A profile whose baseUrl
/// matches (or omits) this counts as "no custom baseUrl" for the
/// multi-protocol models.json skip gate.
fn builtin_default_base_url(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "zai-coding-cn" => Some("https://open.bigmodel.cn/api/coding/paas/v4"),
        "zai" => Some("https://api.z.ai/api/coding/paas/v4"),
        "deepseek" => Some("https://api.deepseek.com"),
        "moonshotai" => Some("https://api.moonshot.ai/v1"),
        "moonshotai-cn" => Some("https://api.moonshot.cn/v1"),
        "kimi-coding" => Some("https://api.kimi.com/coding/v1"),
        "opencode" => Some("https://opencode.ai/zen/v1"),
        "opencode-go" => Some("https://opencode.ai/zen/go/v1"),
        _ => None,
    }
}

fn is_builtin_default_base_url(provider_id: &str, base_url: Option<&str>) -> bool {
    let Some(url) = base_url else {
        return true;
    };
    let normalize = |s: &str| s.trim().trim_end_matches('/').to_ascii_lowercase();
    let normalized = normalize(url);
    // opencode / opencode-go accept several official host endpoints; match by
    // exact equality against this explicit whitelist (never prefix contains,
    // so `/zen/go` cannot mismatch `/zen/goofy`).
    let multi_urls: &[&str] = match provider_id {
        "opencode-go" => &[
            "https://opencode.ai/zen/go",
            "https://opencode.ai/zen/go/v1",
            "https://opencode.ai/inference/go",
        ],
        "opencode" => &[
            "https://opencode.ai/zen",
            "https://opencode.ai/zen/v1",
            "https://opencode.ai/inference",
        ],
        _ => &[],
    };
    if !multi_urls.is_empty() {
        return multi_urls.iter().any(|d| normalize(d) == normalized);
    }
    let Some(default) = builtin_default_base_url(provider_id) else {
        return false;
    };
    normalize(default) == normalized
}

/// Pi 1.6.0 native builtin provider id, matched by endpoint host first so
/// profiles land on the exact builtin catalog id. An explicit `piApiProtocol`
/// still overrides the inferred protocol (see `resolve_provider_and_api`); ark
/// /api/plan, /api/coding and /api/compatible paths (without /v3) deliberately
/// fall back to generic protocol detection so the explicit option controls
/// them.
fn match_native_builtin_provider(url_lower: &str, anthropic_api: bool) -> Option<(&'static str, &'static str)> {
    if url_lower.contains("open.bigmodel.cn") && !url_lower.contains("/anthropic") {
        Some(("zai-coding-cn", "openai-completions"))
    } else if url_lower.contains("api.z.ai") && !url_lower.contains("/anthropic") {
        Some(("zai", "openai-completions"))
    } else if url_lower.contains("api.deepseek.com") && !url_lower.contains("/anthropic") {
        Some(("deepseek", "openai-completions"))
    } else if url_lower.contains("api.moonshot.cn") {
        Some(("moonshotai-cn", "openai-completions"))
    } else if url_lower.contains("api.moonshot.ai") {
        Some(("moonshotai", "openai-completions"))
    } else if url_lower.contains("api.kimi.com/coding") || url_lower.contains("api.kimi.ai/coding") {
        Some(("kimi-coding", "openai-completions"))
    } else if url_lower.contains("opencode.ai/zen/go") || url_lower.contains("opencode.ai/inference/go") {
        Some(("opencode-go", "openai-completions"))
    } else if url_lower.contains("opencode.ai/zen") || url_lower.contains("opencode.ai/inference") {
        Some(("opencode", "openai-completions"))
    } else if url_lower.contains("ark.cn-beijing.volces.com") {
        Some((
            "volcengine",
            if anthropic_api {
                "anthropic-messages"
            } else {
                "openai-completions"
            },
        ))
    } else {
        None
    }
}

pub fn infer_provider_and_api(base_url: Option<&str>, model: Option<&str>) -> (&'static str, &'static str) {
    let url_lower = base_url.unwrap_or("").trim().to_ascii_lowercase();
    let model_lower = model.unwrap_or("").trim().to_ascii_lowercase();
    let anthropic_api =
        url_lower.contains("anthropic") || (url_lower.is_empty() && model_lower.contains("claude"));

    if let Some((id, api)) = match_native_builtin_provider(&url_lower, anthropic_api) {
        return (id, api);
    }

    let api = if anthropic_api {
        "anthropic-messages"
    } else {
        "openai-completions"
    };

    let provider_id = if anthropic_api {
        "anthropic"
    } else if url_lower.contains("openrouter") {
        "openrouter"
    } else if url_lower.contains("deepseek") {
        "deepseek"
    } else if url_lower.contains("x.ai") {
        "xai"
    } else if url_lower.contains("openai") || url_lower.is_empty() {
        "openai"
    } else {
        "custom"
    };

    (provider_id, api)
}

pub fn resolve_provider_and_api(payload: &SecretPayload) -> (String, String) {
    let (inferred_id, inferred_api) =
        infer_provider_and_api(payload.base_url.as_deref(), payload.model.as_deref());

    let provider_id = payload
        .provider_options
        .get("piProviderId")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .unwrap_or(inferred_id)
        .to_string();

    let api = payload
        .provider_options
        .get("piApiProtocol")
        .map(|s| s.trim())
        .filter(|s| {
            matches!(
                *s,
                "openai-completions"
                    | "openai-responses"
                    | "anthropic-messages"
                    | "google-generative-ai"
            )
        })
        .unwrap_or(inferred_api)
        .to_string();

    (provider_id, api)
}

/// `piExclusiveProvider == "true"` (case-insensitive): the profile switches Pi
/// to this provider exclusively — merge helpers must wipe entries of previous
/// providers (e.g. stale zai-coding-cn) instead of accumulating alongside
/// them. Unset or any other value keeps the original merge behavior.
fn is_exclusive_provider(payload: &SecretPayload) -> bool {
    payload
        .provider_options
        .get("piExclusiveProvider")
        .map(|s| s.trim())
        .is_some_and(|s| s.eq_ignore_ascii_case("true"))
}

/// One entry of `provider_options["piModelConfigs"]` (JSON array). Unknown
/// fields stay in the existing models.json entry they came from.
#[derive(Debug, Clone, Default)]
pub struct PiModelConfig {
    pub id: String,
    pub name: Option<String>,
    pub reasoning: Option<bool>,
    pub input: Option<Vec<String>>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub thinking_level_map: Option<serde_json::Map<String, Value>>,
    pub compat: Option<serde_json::Map<String, Value>>,
    pub cost: Option<serde_json::Map<String, Value>>,
    pub builtin_inherit: bool,
}

/// Parse `provider_options["piModelConfigs"]` (camelCase JSON array; unknown
/// or malformed items are skipped).
pub fn parse_pi_model_configs(raw: Option<&String>) -> Vec<PiModelConfig> {
    let mut out = Vec::new();
    let Some(raw) = raw.map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    let Some(items) = val.as_array() else {
        return out;
    };
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let input = obj
            .get("input")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty());
        out.push(PiModelConfig {
            id: id.to_string(),
            name: obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            reasoning: obj.get("reasoning").and_then(Value::as_bool),
            input,
            context_window: obj.get("contextWindow").and_then(Value::as_u64),
            max_tokens: obj.get("maxTokens").and_then(Value::as_u64),
            thinking_level_map: obj.get("thinkingLevelMap").and_then(Value::as_object).cloned(),
            compat: obj.get("compat").and_then(Value::as_object).cloned(),
            cost: obj.get("cost").and_then(Value::as_object).cloned(),
            builtin_inherit: obj
                .get("builtinInherit")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
    }
    out
}

/// Build the models.json entry for one model: preserve unknown fields from the
/// previous same-id entry, then overlay explicit config values, filling the
/// rest with safe defaults. `thinkingLevelMap` / `compat` are only written
/// when non-empty — an empty `{}` object must never reach models.json.
/// `contextWindow` / `maxTokens` are only written for a positive configured
/// value — a `0` placeholder must never reach models.json.
fn build_model_entry(cfg: &PiModelConfig, existing_models: &[Value]) -> Value {
    let mut obj: serde_json::Map<String, Value> = existing_models
        .iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(cfg.id.as_str()))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    obj.insert("id".to_string(), Value::String(cfg.id.clone()));
    let name = cfg
        .name
        .clone()
        .or_else(|| {
            obj.get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| cfg.id.clone());
    obj.insert("name".to_string(), Value::String(name));
    obj.entry("reasoning")
        .or_insert(Value::Bool(cfg.reasoning.unwrap_or(false)));
    if let Some(v) = cfg.reasoning {
        obj.insert("reasoning".to_string(), Value::Bool(v));
    }
    let default_input = json!(["text"]);
    obj.entry("input")
        .or_insert(default_input);
    if let Some(ref v) = cfg.input {
        obj.insert("input".to_string(), json!(v));
    }
    // Write the key only for a positive configured value; otherwise drop a
    // stale 0 inherited from the previous entry, keep a positive inherited
    // value, or omit the key entirely.
    let mut apply_window = |key: &str, cfg_value: Option<u64>| {
        match cfg_value {
            Some(v) if v > 0 => {
                obj.insert(key.to_string(), json!(v));
            }
            _ => {
                if obj.get(key).and_then(Value::as_u64) == Some(0) {
                    obj.remove(key);
                }
            }
        }
    };
    apply_window("contextWindow", cfg.context_window);
    apply_window("maxTokens", cfg.max_tokens);

    // cost defaults to an all-zero table; overlay existing then explicit values.
    let mut cost = serde_json::Map::new();
    for (k, v) in [
        ("input", 0u64),
        ("output", 0u64),
        ("cacheRead", 0u64),
        ("cacheWrite", 0u64),
    ] {
        cost.insert(k.to_string(), json!(v));
    }
    if let Some(existing_cost) = obj.get("cost").and_then(Value::as_object) {
        for (k, v) in existing_cost {
            cost.insert(k.clone(), v.clone());
        }
    }
    if let Some(cfg_cost) = &cfg.cost {
        for (k, v) in cfg_cost {
            cost.insert(k.clone(), v.clone());
        }
    }
    obj.insert("cost".to_string(), Value::Object(cost));

    if let Some(compat) = cfg.compat.as_ref().filter(|m| !m.is_empty()) {
        obj.insert("compat".to_string(), Value::Object(compat.clone()));
    }
    if obj
        .get("compat")
        .is_some_and(|v| v.as_object().is_some_and(serde_json::Map::is_empty))
    {
        obj.remove("compat");
    }
    if let Some(tlm) = cfg.thinking_level_map.as_ref().filter(|m| !m.is_empty()) {
        obj.insert("thinkingLevelMap".to_string(), Value::Object(tlm.clone()));
    }
    if obj
        .get("thinkingLevelMap")
        .is_some_and(|v| v.as_object().is_some_and(serde_json::Map::is_empty))
    {
        obj.remove("thinkingLevelMap");
    }

    Value::Object(obj)
}

pub fn merge_models_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
    let mut root: Value =
        parse_existing_json_object(existing, "existing models.json is not valid JSON")?;

    if let Some(snap_raw) = payload.files.get(MODELS_FILE_KEY) {
        let bytes = decode_snapshot_bytes(snap_raw)?;
        let snap_val =
            parse_snapshot_json_object(&bytes, "snapshot models.json is not valid JSON")?;
        if let (Some(dst), Some(src)) = (root.as_object_mut(), snap_val.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
    }

    if let Some(api_key) = payload.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let (provider_id, api) = resolve_provider_and_api(payload);
        // Exclusive switch: drop previous provider nodes so only this
        // payload's provider remains — including the native-builtin skip path
        // below, which intentionally writes no node at all.
        if is_exclusive_provider(payload) {
            if let Some(obj) = root.as_object_mut() {
                obj.insert("providers".to_string(), Value::Object(Map::new()));
            }
        }
        let provider_is_builtin = NATIVE_BUILTIN_PROVIDERS.contains(&provider_id.as_str());
        let native_builtin_flag = payload
            .provider_options
            .get("piNativeBuiltin")
            .map(|s| s.trim())
            .is_some_and(|s| s.eq_ignore_ascii_case("true"));

        let model_configs = parse_pi_model_configs(payload.provider_options.get("piModelConfigs"));
        let mut extra_ids: Vec<String> = Vec::new();
        if let Some(extra) = payload.provider_options.get("piExtraModels") {
            for part in extra.split([',', '\n', '\r']) {
                let m = part.trim();
                if !m.is_empty() {
                    extra_ids.push(m.to_string());
                }
            }
        }

        // Models explicitly configured by the user. `builtinInherit` entries on
        // a native builtin provider are dropped so Pi keeps using its builtin
        // catalog definition (thinkingLevelMap + compat + pricing) untouched.
        let mut explicit_models: Vec<PiModelConfig> = model_configs
            .into_iter()
            .filter(|cfg| !(provider_is_builtin && cfg.builtin_inherit))
            .collect();
        for extra in extra_ids {
            if !explicit_models.iter().any(|m| m.id == extra) {
                explicit_models.push(PiModelConfig {
                    id: extra,
                    ..Default::default()
                });
            }
        }

        let base_url_opt = payload
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let base_url = base_url_opt.unwrap_or(match api.as_str() {
            "anthropic-messages" => "https://api.anthropic.com",
            "google-generative-ai" => "https://generativelanguage.googleapis.com/v1beta",
            _ => "https://api.openai.com/v1",
        });
        let model_id = payload
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(match api.as_str() {
                "anthropic-messages" => "claude-sonnet-4-20250514",
                "google-generative-ai" => "gemini-2.5-pro",
                _ => "gpt-4o",
            })
            .to_string();

        if provider_is_builtin
            && native_builtin_flag
            && is_builtin_default_base_url(&provider_id, base_url_opt)
            && explicit_models.is_empty()
        {
            // Native builtin provider (any NATIVE_BUILTIN_PROVIDERS id) with
            // builtin defaults everywhere: write nothing here. auth.json
            // carries the key and settings.json the default provider/model;
            // a single-protocol models.json node would shadow Pi's builtin
            // routing and catalog (I-064 zero-write invariant for all six
            // native ids, incl. the opencode/opencode-go aggregates).
            // I-072: a stale `providers[provider_id]` node left behind by an
            // older non-zero-write run self-heals away here; other providers
            // survive untouched and a models.json without this provider key
            // stays byte-identical (zero-write invariant fully preserved).
            if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
                providers.remove(provider_id.as_str());
            }
            let unchanged =
                serde_json::to_vec_pretty(&root).context("failed to serialize models.json")?;
            return Ok(unchanged);
        }

        let obj = root
            .as_object_mut()
            .context("models.json root must be a JSON object")?;
        let providers_val = obj
            .entry("providers")
            .or_insert_with(|| Value::Object(Map::new()));
        if !providers_val.is_object() {
            *providers_val = Value::Object(Map::new());
        }
        let providers_map = providers_val.as_object_mut().expect("providers is object");

        let entry = providers_map
            .entry(provider_id.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(Map::new());
        }
        let p_obj = entry.as_object_mut().expect("provider entry is object");
        p_obj.insert("baseUrl".to_string(), Value::String(base_url.to_string()));
        p_obj.insert("apiKey".to_string(), Value::String(api_key.to_string()));
        p_obj.insert("api".to_string(), Value::String(api.clone()));
        if let Some(display) = payload
            .provider_options
            .get("piDisplayName")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            p_obj.insert("name".to_string(), Value::String(display.to_string()));
        }

        let existing_models_arr = p_obj
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if provider_is_builtin {
            if explicit_models.is_empty() {
                // Builtin provider overriding only baseUrl/apiKey/name keeps
                // its full builtin model catalog: omit the models key entirely.
                p_obj.remove("models");
            } else {
                let models_arr: Vec<Value> = explicit_models
                    .iter()
                    .map(|cfg| build_model_entry(cfg, &existing_models_arr))
                    .collect();
                p_obj.insert("models".to_string(), Value::Array(models_arr));
            }
        } else {
            // Custom provider: the default model must be declared first, then
            // any explicitly configured models, then legacy piExtraModels ids.
            let mut models: Vec<PiModelConfig> = Vec::new();
            match explicit_models.iter().find(|m| m.id == model_id) {
                Some(cfg) => models.push(cfg.clone()),
                None => models.push(PiModelConfig {
                    id: model_id.clone(),
                    ..Default::default()
                }),
            }
            for cfg in explicit_models {
                if !models.iter().any(|m| m.id == cfg.id) {
                    models.push(cfg);
                }
            }
            let models_arr: Vec<Value> = models
                .iter()
                .map(|cfg| build_model_entry(cfg, &existing_models_arr))
                .collect();
            p_obj.insert("models".to_string(), Value::Array(models_arr));
        }
    }

    serde_json::to_vec_pretty(&root).context("failed to serialize models.json")
}

pub fn merge_settings_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Option<Vec<u8>>> {
    let has_snap = payload.files.contains_key(SETTINGS_FILE_KEY);
    let has_api_key = payload
        .api_key
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_snap && !has_api_key {
        return Ok(None);
    }

    let mut root: Value =
        parse_existing_json_object(existing, "existing settings.json is not valid JSON")?;

    if let Some(snap_raw) = payload.files.get(SETTINGS_FILE_KEY) {
        let bytes = decode_snapshot_bytes(snap_raw)?;
        let snap_val =
            parse_snapshot_json_object(&bytes, "snapshot settings.json is not valid JSON")?;
        if let (Some(dst), Some(src)) = (root.as_object_mut(), snap_val.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
    }

    if has_api_key {
        let (provider_id, api) = resolve_provider_and_api(payload);
        let model_id = payload
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(match api.as_str() {
                "anthropic-messages" => "claude-sonnet-4-20250514",
                "google-generative-ai" => "gemini-2.5-pro",
                _ => "gpt-4o",
            });
        if let Some(obj) = root.as_object_mut() {
            obj.insert("defaultProvider".to_string(), Value::String(provider_id));
            obj.insert(
                "defaultModel".to_string(),
                Value::String(model_id.to_string()),
            );
        }
    }

    // Subagent default model: `piSubagentModel` wins over the generic
    // `subagentModel`; `subagentModelClear` only removes the slots. Only
    // `subagents.defaultModel` / `subagents.defaultProvider` are touched —
    // user-owned keys (`defaultThinking`, `agentOverrides`) and the top-level
    // `compaction` / `defaultProjectTrust` / `modelThinkingLevels` blocks stay
    // untouched.
    let subagent_clear = payload
        .provider_options
        .get("subagentModelClear")
        .map(|s| s.trim())
        .is_some_and(|s| s == "true");
    let subagent_model = payload
        .provider_options
        .get("piSubagentModel")
        .or_else(|| payload.provider_options.get("subagentModel"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if subagent_clear || subagent_model.is_some() {
        if let Some(obj) = root.as_object_mut() {
            let subagents = obj
                .entry("subagents".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !subagents.is_object() {
                *subagents = Value::Object(Map::new());
            }
            let sub_obj = subagents.as_object_mut().expect("subagents is object");
            if subagent_clear {
                sub_obj.remove("defaultModel");
                sub_obj.remove("defaultProvider");
            } else if let Some(m) = subagent_model {
                // Pi resolves subagent models by bare id: strip any provider
                // prefix ("zhipu/glm-5.3-flash" -> "glm-5.3-flash"). A stale
                // `defaultProvider` would 404 after the provider switch.
                let pure = m.rsplit_once('/').map(|(_, name)| name.trim()).unwrap_or(m);
                sub_obj.insert("defaultModel".to_string(), Value::String(pure.to_string()));
                sub_obj.remove("defaultProvider");
            }
        }
    }

    Ok(Some(
        serde_json::to_vec_pretty(&root).context("failed to serialize settings.json")?,
    ))
}

pub fn merge_auth_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
    let mut root: Value =
        parse_existing_json_object(existing, "existing auth.json is not valid JSON")?;

    if let Some(snap_raw) = payload.files.get(AUTH_FILE_KEY) {
        let bytes = decode_snapshot_bytes(snap_raw)?;
        let snap_val =
            parse_snapshot_json_object(&bytes, "snapshot auth.json is not valid JSON")?;
        if let (Some(dst), Some(src)) = (root.as_object_mut(), snap_val.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
    }

    if let Some(api_key) = payload.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let obj = root
            .as_object_mut()
            .context("auth.json root must be a JSON object")?;
        let (provider_id, _) = resolve_provider_and_api(payload);
        // Exclusive switch: keep only this payload's provider entry, wiping
        // stale keys of the previous provider.
        if is_exclusive_provider(payload) {
            obj.clear();
        }
        obj.insert(
            provider_id,
            json!({
                "type": "api_key",
                "key": api_key,
            }),
        );
    }

    serde_json::to_vec_pretty(&root).context("failed to serialize auth.json")
}

/// I-064 multi-vendor coexist channel (stage-049 Pi-family parameterized): add
/// this payload's provider key to the host `<agent_dir>/` files WITHOUT wiping
/// previously attached providers. The payload is cloned with
/// `piExclusiveProvider` forcibly treated as false, so `merge_auth_json` /
/// `merge_models_json` accumulate entries instead of clearing stale ones.
/// Stage-049 hard red line: `settings.json` is NEVER read, created, or
/// modified here — attaching a new vendor must leave the existing default
/// model untouched (`defaultProvider` / `defaultModel` stay exactly as the
/// user's engine wrote them; global defaults now live in the panel's
/// `<data_dir>/pi-family-runtime-settings.json` channel instead).
/// `models.json` is only written when the merged bytes actually differ and
/// are not a fresh empty `{}` (native builtin zero-write invariant).
pub fn apply_pi_provider_coexist_in(dir: &Path, payload: &SecretPayload) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    let mut coexist_payload = payload.clone();
    coexist_payload
        .provider_options
        .remove("piExclusiveProvider");

    let auth_path = dir.join("auth.json");
    let existing_auth = read_existing_file_bytes(&auth_path)?;
    let merged_auth = merge_auth_json(existing_auth.as_deref(), &coexist_payload)?;
    if existing_auth.as_deref() != Some(merged_auth.as_slice()) {
        atomic_write_file(&auth_path, &merged_auth, true)?;
    }

    let models_path = dir.join("models.json");
    let existing_models = read_existing_file_bytes(&models_path)?;
    let merged_models = merge_models_json(existing_models.as_deref(), &coexist_payload)?;
    let merged_is_fresh_empty = existing_models.is_none()
        && serde_json::from_slice::<Value>(&merged_models)
            .ok()
            .is_some_and(|v| v.as_object().is_some_and(Map::is_empty));
    if existing_models.as_deref() != Some(merged_models.as_slice()) && !merged_is_fresh_empty {
        atomic_write_file(&models_path, &merged_models, true)?;
    }

    Ok(())
}

/// I-064 coexist channel for the host Pi directory (048 signature kept;
/// thin delegate over [`apply_pi_provider_coexist_in`] + [`pi_family_dir`]).
#[cfg_attr(not(test), allow(dead_code))]
pub fn apply_pi_provider_coexist(user_home: &Path, payload: &SecretPayload) -> Result<()> {
    apply_pi_provider_coexist_in(&pi_family_dir(user_home, AgentKind::Pi), payload)
}

/// I-064 detach channel (stage-049 Pi-family parameterized): remove exactly
/// one provider's keys — `auth.json[provider_id]` and
/// `models.json.providers[provider_id]` — preserving every other provider
/// entry and unknown field. Missing files are a no-op; `settings.json` is
/// never touched.
pub fn remove_pi_provider_in(dir: &Path, provider_id: &str) -> Result<()> {
    let auth_path = dir.join("auth.json");
    if let Some(bytes) = read_existing_file_bytes(&auth_path)? {
        if !(bytes.is_empty() || bytes.iter().all(|byte| byte.is_ascii_whitespace())) {
            let mut root = parse_existing_json_object(
                Some(&bytes),
                "existing auth.json is not valid JSON",
            )?;
            if root.as_object().is_some_and(|o| o.contains_key(provider_id)) {
                if let Some(obj) = root.as_object_mut() {
                    obj.remove(provider_id);
                }
                let out = serde_json::to_vec_pretty(&root)
                    .context("failed to serialize auth.json")?;
                atomic_write_file(&auth_path, &out, true)?;
            }
        }
    }

    let models_path = dir.join("models.json");
    if let Some(bytes) = read_existing_file_bytes(&models_path)? {
        if !(bytes.is_empty() || bytes.iter().all(|byte| byte.is_ascii_whitespace())) {
            let mut root = parse_existing_json_object(
                Some(&bytes),
                "existing models.json is not valid JSON",
            )?;
            let providers = root
                .get_mut("providers")
                .and_then(Value::as_object_mut)
                .filter(|p| p.contains_key(provider_id));
            if let Some(providers) = providers {
                providers.remove(provider_id);
                let out = serde_json::to_vec_pretty(&root)
                    .context("failed to serialize models.json")?;
                atomic_write_file(&models_path, &out, true)?;
            }
        }
    }

    Ok(())
}

/// I-064 detach channel for the host Pi directory (048 signature kept;
/// thin delegate over [`remove_pi_provider_in`] + [`pi_family_dir`]).
#[cfg_attr(not(test), allow(dead_code))]
pub fn remove_pi_provider_from_default(user_home: &Path, provider_id: &str) -> Result<()> {
    remove_pi_provider_in(&pi_family_dir(user_home, AgentKind::Pi), provider_id)
}

/// I-081: true when a model id is owned by `provider_id` — i.e. it carries
/// the `<provider_id>/` qualification prefix written by
/// [`qualify_model_key`]. Bare ids cannot be attributed to any provider and
/// are never matched.
fn model_id_belongs_to_provider(model_id: &str, provider_id: &str) -> bool {
    let provider_id = provider_id.trim();
    !provider_id.is_empty() && model_id.trim().starts_with(&format!("{provider_id}/"))
}

/// I-081: pure in-memory cleanup of one provider's ownership from a Pi-family
/// runtime-settings struct (the `<data_dir>/pi-family-runtime-settings.json`
/// payload). Removes every `enabled_models` entry whose id belongs to
/// `<provider_id>/*`, every `model_thinking_levels` / `model_compact_overrides`
/// key belonging to `<provider_id>/*`, and clears `default_model` /
/// `subagent_model` when they belong to `<provider_id>/*` (the Pi/OMP CLI then
/// picks its own default). Bare model ids are left untouched. Returns true
/// when anything changed.
pub fn prune_pi_provider_from_runtime_settings(
    settings: &mut ProfileRuntimeSettings,
    provider_id: &str,
) -> bool {
    let mut changed = false;
    if let Some(enabled) = settings.enabled_models.as_mut() {
        let before = enabled.len();
        enabled.retain(|option| !model_id_belongs_to_provider(&option.id, provider_id));
        changed |= enabled.len() != before;
    }
    let before_levels = settings.model_thinking_levels.len();
    settings
        .model_thinking_levels
        .retain(|key, _| !model_id_belongs_to_provider(key, provider_id));
    changed |= settings.model_thinking_levels.len() != before_levels;
    let before_overrides = settings.model_compact_overrides.len();
    settings
        .model_compact_overrides
        .retain(|key, _| !model_id_belongs_to_provider(key, provider_id));
    changed |= settings.model_compact_overrides.len() != before_overrides;
    if settings
        .default_model
        .as_deref()
        .is_some_and(|m| model_id_belongs_to_provider(m, provider_id))
    {
        settings.default_model = None;
        changed = true;
    }
    if settings
        .subagent_model
        .as_deref()
        .is_some_and(|m| model_id_belongs_to_provider(m, provider_id))
    {
        settings.subagent_model = None;
        changed = true;
    }
    changed
}

/// I-081: prune core for one `settings.json` key holding either an array of
/// qualified model ids or a map keyed by them. Removes every entry belonging
/// to `provider_id` and deletes the container key itself when it drains
/// empty. Returns whether the document changed.
fn prune_provider_entries_under_key(
    obj: &mut Map<String, Value>,
    key: &str,
    provider_id: &str,
) -> bool {
    let mut changed = false;
    let mut drained = false;
    if let Some(container) = obj.get_mut(key) {
        match container {
            Value::Array(items) => {
                let before = items.len();
                items.retain(|v| {
                    !v.as_str().is_some_and(|s| model_id_belongs_to_provider(s, provider_id))
                });
                changed = items.len() != before;
                drained = items.is_empty();
            }
            Value::Object(entries) => {
                let before = entries.len();
                entries
                    .retain(|model_key, _| !model_id_belongs_to_provider(model_key, provider_id));
                changed = entries.len() != before;
                drained = entries.is_empty();
            }
            _ => {}
        }
    }
    if changed && drained {
        obj.remove(key);
    }
    changed
}

/// I-081: on-disk twin of [`prune_pi_provider_from_runtime_settings`] for one
/// Pi-family `settings.json`. Thin delegate over
/// [`prune_pi_provider_from_settings_path_with`] with
/// `cleared_subagent_from_global = false`, keeping the signature and the
/// semantics every existing caller relies on.
#[cfg(test)]
pub fn prune_pi_provider_from_settings_path(
    settings_path: &Path,
    provider_id: &str,
) -> Result<bool> {
    prune_pi_provider_from_settings_path_with(settings_path, provider_id, false)
}

/// I-084: bare-aware variant of `prune_pi_provider_from_settings_path` with
/// the caller-supplied `cleared_subagent_from_global` hint (true when the
/// global runtime config recorded `provider_id`'s `subagent_model` and the
/// cascade just cleared it). Removes `<provider_id>/*` entries from
/// `enabledModels` / `modelThinkingLevels` / `compaction.modelOverrides`
/// (deleting a key that drains empty); removes BOTH `defaultProvider` and
/// `defaultModel` when `defaultProvider == provider_id` or `defaultModel`
/// carries the `<provider_id>/` prefix (defaults stay empty so the CLI picks
/// its own). The production apply channel stores `subagents.defaultModel` as
/// a BARE id (prefix stripped on write), so bare attribution runs BEFORE any
/// deletion: a bare `subagents.defaultModel` is removed when it carries the
/// `<provider_id>/` prefix, or — as a bare id — when
/// `cleared_subagent_from_global` is set, or when it provably belonged to the
/// withdrawn provider (it matches a pruned qualified entry or the owned
/// default) and provably does NOT belong to any surviving provider.
/// `subagents.defaultProvider == provider_id` goes with it;
/// `subagents.defaultThinking` / `subagents.agentOverrides` and every other
/// unknown or user-owned key survive untouched. Missing / empty /
/// unparseable / non-object files are a no-op (never created, never
/// rewritten). Atomic write through [`atomic_write_file`]; returns true when
/// the file was changed (and rewritten).
pub fn prune_pi_provider_from_settings_path_with(
    settings_path: &Path,
    provider_id: &str,
    cleared_subagent_from_global: bool,
) -> Result<bool> {
    if provider_id.trim().is_empty() {
        return Ok(false);
    }
    let pid = provider_id.trim();
    let bytes = match fs::read(settings_path) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => return Ok(false),
    };
    let Ok(root) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(false);
    };
    let Some(mut obj) = root.as_object().cloned() else {
        return Ok(false);
    };
    let mut changed = false;

    // I-084: attribute bare model ids BEFORE deleting anything. Only
    // qualified (`<provider>/<model>`) entries prove ownership; bare
    // container entries are unattributable and join neither set.
    let mut pruned_bare_ids: std::collections::BTreeSet<String> = Default::default();
    let mut surviving_other_bare_ids: std::collections::BTreeSet<String> = Default::default();
    for key in ["enabledModels", "modelThinkingLevels"] {
        collect_qualified_bare_ids(
            obj.get(key),
            pid,
            &mut pruned_bare_ids,
            &mut surviving_other_bare_ids,
        );
    }
    collect_qualified_bare_ids(
        obj.get("compaction").and_then(|comp| comp.get("modelOverrides")),
        pid,
        &mut pruned_bare_ids,
        &mut surviving_other_bare_ids,
    );

    // The defaults pair carries the same bare attribution: a bare
    // `defaultModel` under the withdrawn provider's default is pruned with
    // the pair; a bare `defaultModel` under another provider's default
    // survives with that provider.
    let default_provider = obj
        .get("defaultProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let default_model = obj
        .get("defaultModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let default_bare = default_model
        .rsplit_once('/')
        .map(|(_, bare)| bare.trim())
        .unwrap_or(default_model);
    let defaults_owned =
        default_provider == pid || model_id_belongs_to_provider(default_model, pid);
    if defaults_owned {
        if !default_bare.is_empty() {
            pruned_bare_ids.insert(default_bare.to_string());
        }
    } else if !default_provider.is_empty() && !default_model.is_empty() && !default_bare.is_empty()
    {
        surviving_other_bare_ids.insert(default_bare.to_string());
    }

    changed |= prune_provider_entries_under_key(&mut obj, "enabledModels", pid);
    changed |= prune_provider_entries_under_key(&mut obj, "modelThinkingLevels", pid);

    // compaction.modelOverrides: same prune core nested one level deeper; a
    // drained `modelOverrides` is deleted while `compaction` siblings (and a
    // still-non-empty `compaction` itself) stay untouched.
    if let Some(comp) = obj.get_mut("compaction").and_then(Value::as_object_mut) {
        changed |= prune_provider_entries_under_key(comp, "modelOverrides", pid);
    }

    if defaults_owned {
        obj.remove("defaultProvider");
        obj.remove("defaultModel");
        changed = true;
    }

    if let Some(sub) = obj.get_mut("subagents").and_then(Value::as_object_mut) {
        let sub_model = sub
            .get("defaultModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let sub_model_owned = !sub_model.is_empty()
            && (model_id_belongs_to_provider(sub_model, pid)
                || (!sub_model.contains('/')
                    && (cleared_subagent_from_global
                        || (!surviving_other_bare_ids.contains(sub_model)
                            && (pruned_bare_ids.contains(sub_model) || defaults_owned)))));
        if sub_model_owned {
            sub.remove("defaultModel");
            changed = true;
        }
        if sub.get("defaultProvider").and_then(Value::as_str).map(str::trim) == Some(pid) {
            sub.remove("defaultProvider");
            changed = true;
        }
    }

    if !changed {
        return Ok(false);
    }
    let out = serde_json::to_vec_pretty(&Value::Object(obj))
        .context("failed to serialize settings.json")?;
    atomic_write_file(settings_path, &out, true)?;
    Ok(true)
}

/// I-084: scan one `settings.json` container holding either an array of
/// qualified model ids or a map keyed by them, and split the bare halves of
/// the qualified entries into `pruned_bare_ids` (owned by `provider_id`, the
/// entries are about to be deleted) and `surviving_other_bare_ids` (owned by
/// any other, surviving provider). The bare half is extracted the same way
/// the production apply channel truncates on write
/// (`rsplit_once('/')`).
fn collect_qualified_bare_ids(
    container: Option<&Value>,
    provider_id: &str,
    pruned_bare_ids: &mut std::collections::BTreeSet<String>,
    surviving_other_bare_ids: &mut std::collections::BTreeSet<String>,
) {
    let Some(container) = container else {
        return;
    };
    let ids: Vec<&str> = match container {
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        Value::Object(entries) => entries.keys().map(String::as_str).collect(),
        _ => Vec::new(),
    };
    for id in ids {
        let id = id.trim();
        if !id.contains('/') {
            continue;
        }
        let bare = id
            .rsplit_once('/')
            .map(|(_, bare)| bare.trim())
            .unwrap_or(id);
        if bare.is_empty() {
            continue;
        }
        if model_id_belongs_to_provider(id, provider_id) {
            pruned_bare_ids.insert(bare.to_string());
        } else {
            surviving_other_bare_ids.insert(bare.to_string());
        }
    }
}
/// `~/.pi/agent/auth.json` top-level mapping. Missing file / bad JSON /
/// non-object → empty set. Keys only — no secret values ever leave here.
/// Contract seam exercised directly by unit tests; production live-status
/// judgment consumes [`read_pi_auth_provider_keys`] (values included).
#[cfg_attr(not(test), allow(dead_code))]
pub fn read_pi_auth_providers(user_home: &Path) -> std::collections::BTreeSet<String> {
    let bytes = match fs::read(user_home.join(".pi").join("agent").join("auth.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Default::default(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Default::default();
    };
    val.as_object()
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default()
}

/// I-064 read-only map `provider_id -> Some(plaintext key)` for entries whose
/// shape is `{ "type": "api_key", "key": "<plain string>" }`; `None` for
/// oauth entries, `!command` indirections and unparseable shapes.
/// Backend-memory comparison ONLY (same-provider mutex judgment) — never
/// serialize this map into a response body, log line, or tracing record, and
/// never derive `Serialize` for any wrapper carrying it. Stage-049
/// Pi-family parameterized: `dir` is the agent root
/// (`pi_family_dir(user_home, agent)`).
pub fn read_pi_auth_provider_keys_in(dir: &Path) -> HashMap<String, Option<String>> {
    let bytes = match fs::read(dir.join("auth.json")) {
        Ok(bytes) => bytes,
        Err(_) => return HashMap::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return HashMap::new();
    };
    let Some(obj) = val.as_object() else {
        return HashMap::new();
    };
    obj.iter()
        .map(|(pid, entry)| {
            let key = entry
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| t.eq_ignore_ascii_case("api_key"))
                .and_then(|_| entry.get("key"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                // `!command` indirection (`"key": "!command pickup"`) is a
                // shell reference, not a comparable plaintext key.
                .filter(|s| !s.starts_with('!'));
            (pid.clone(), key)
        })
        .collect()
}

/// I-164: read-only provider ids whose `auth.json` entry is an OAuth
/// subscription — `type` equals `"oauth"` ignoring case and at least one of
/// `access` / `refresh` is a non-empty string. Missing file / bad JSON /
/// non-object root → empty `Vec`. Only provider ids leave this function;
/// token values are never returned or logged. Returned ids are deduped and
/// sorted (`BTreeSet`).
pub fn read_pi_auth_oauth_providers_in(dir: &Path) -> Vec<String> {
    let bytes = match fs::read(dir.join("auth.json")) {
        Ok(bytes) => bytes,
        Err(_) => return Vec::new(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    let mut providers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (pid, entry) in obj {
        if pid.trim().is_empty() {
            continue;
        }
        let is_oauth = entry
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|t| t.eq_ignore_ascii_case("oauth"));
        if !is_oauth {
            continue;
        }
        let has_token = ["access", "refresh"].iter().any(|field| {
            entry
                .get(*field)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        });
        if has_token {
            providers.insert(pid.clone());
        }
    }
    providers.into_iter().collect()
}

/// Host Pi directory delegate over [`read_pi_auth_provider_keys_in`]
/// (048 signature kept for the existing call sites and unit tests).
#[cfg_attr(not(test), allow(dead_code))]
pub fn read_pi_auth_provider_keys(user_home: &Path) -> HashMap<String, Option<String>> {
    read_pi_auth_provider_keys_in(&pi_family_dir(user_home, AgentKind::Pi))
}

pub fn extract_hint_from_auth_bytes(bytes: &[u8]) -> Option<String> {
    let val: Value = serde_json::from_slice(bytes).ok()?;
    let obj = val.as_object()?;
    if let Some(email) = obj.get("email").and_then(Value::as_str) {
        return Some(email.to_string());
    }
    for (k, v) in obj {
        if let Some(key) = v.get("key").or_else(|| v.get("access")).and_then(Value::as_str) {
            return Some(format!("{k} ({})", mask_secret(key)));
        }
    }
    if !obj.is_empty() {
        return Some(format!("{} providers in auth.json", obj.len()));
    }
    None
}

/// Stage-049: zero-write read-back of one Pi-family `settings.json` into a
/// `ProfileRuntimeSettings` echo. The file is never created or modified —
/// missing file / bad JSON / non-object → all-default settings with
/// `enabled_models = None` (the panel must never auto-populate the enabled
/// list from a disk echo). Mapping (inverse of
/// [`apply_runtime_settings_to_settings_path`]):
/// - `defaultProvider` + `defaultModel` merge into `<provider>/<model>`;
///   when the provider is missing (or the model already carries a `/`) the
///   model id stays verbatim; a missing/empty model leaves `default_model`
///   unset;
/// - `defaultThinkingLevel` → `default_thinking_level`, `modelThinkingLevels`
///   → per-model thinking map (keys verbatim — on disk they are already
///   `<provider>/<model>`);
/// - `subagents.defaultModel` / `subagents.defaultThinking` → the subagent
///   model / thinking slots;
/// - compaction: only the faithfully round-trippable fields are echoed
///   (`enabled` → `auto_compact_enabled` including `false`, `keepRecentTokens`
///   → `auto_compact_keep_recent_tokens`, and every
///   `modelOverrides.<provider/id>.keepRecentTokens` →
///   `model_keep_recent_overrides`). `reserveTokens` is a derived value
///   (window-minus-trigger reserve), never a user input, so echoing it back
///   into the trigger/override slots would corrupt the next write — the
///   global trigger and `model_compact_overrides` stay unset by design.
pub fn read_runtime_settings_from_settings_path(settings_path: &Path) -> ProfileRuntimeSettings {
    let bytes = match fs::read(settings_path) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => return ProfileRuntimeSettings::default(),
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return ProfileRuntimeSettings::default();
    };
    let Some(obj) = val.as_object() else {
        return ProfileRuntimeSettings::default();
    };

    let str_field = |key: &str| -> Option<String> {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let default_model = match (str_field("defaultProvider"), str_field("defaultModel")) {
        (Some(provider), Some(model)) => {
            if model.contains('/') {
                Some(model)
            } else {
                Some(format!("{provider}/{model}"))
            }
        }
        (None, model) => model,
        _ => None,
    };

    let model_thinking_levels: HashMap<String, String> = obj
        .get("modelThinkingLevels")
        .and_then(Value::as_object)
        .map(|levels| {
            levels
                .iter()
                .filter_map(|(model, level)| {
                    let level = level.as_str()?.trim();
                    if model.trim().is_empty() || level.is_empty() {
                        return None;
                    }
                    Some((model.trim().to_string(), level.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();

    let (subagent_model, subagent_thinking_level) = match obj.get("subagents") {
        Some(sub) => {
            let sub_str = |key: &str| -> Option<String> {
                sub.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            (sub_str("defaultModel"), sub_str("defaultThinking"))
        }
        None => (None, None),
    };

    let (auto_compact_enabled, auto_compact_keep_recent_tokens) = match obj.get("compaction") {
        Some(comp) => (
            comp.get("enabled").and_then(Value::as_bool),
            comp.get("keepRecentTokens").and_then(Value::as_u64),
        ),
        None => (None, None),
    };

    // D3 (S6): per-model `keepRecentTokens` is a faithful user input (unlike
    // the derived `reserveTokens`), so it round-trips through the echo.
    let model_keep_recent_overrides: HashMap<String, u64> = obj
        .get("compaction")
        .and_then(|comp| comp.get("modelOverrides"))
        .and_then(Value::as_object)
        .map(|overrides| {
            overrides
                .iter()
                .filter_map(|(model, entry)| {
                    let model = model.trim();
                    if model.is_empty() {
                        return None;
                    }
                    let keep = entry.get("keepRecentTokens").and_then(Value::as_u64)?;
                    Some((model.to_string(), keep))
                })
                .collect()
        })
        .unwrap_or_default();

    ProfileRuntimeSettings {
        default_model,
        default_thinking_level: str_field("defaultThinkingLevel"),
        model_thinking_levels,
        subagent_model,
        subagent_thinking_level,
        auto_compact_enabled,
        // reserveTokens is a derived value, not a user trigger — never
        // echoed back into the trigger slot.
        auto_compact_trigger_tokens: None,
        auto_compact_keep_recent_tokens,
        model_compact_overrides: HashMap::new(),
        model_keep_recent_overrides,
        // Never auto-populate from a disk echo: the enabled list is owned
        // by the saved global configuration only.
        enabled_models: None,
        ..Default::default()
    }
}

/// Pi compaction floor: Pi always keeps at least this many tokens in reserve.
pub const PI_MIN_RESERVE_TOKENS: u64 = 16_384;

/// D3 (S6) / R27 P13: Pi 1.6.0 accepts seven thinking levels. The write
/// channel passes levels through verbatim; this is the canonical list shared
/// with the API/UI capability matrix (S9 wiring).
#[cfg_attr(not(test), allow(dead_code))]
pub const PI_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// D3 (S6): resolve the context window for `model`, falling back to Pi's 1M
/// default when the map has no entry. Qualified ids (`<provider>/<model>`)
/// also try the provider-stripped bare id.
fn resolve_model_window(ctx: &RuntimeApplyContext, model: &str) -> u64 {
    let model = model.trim();
    ctx.model_windows
        .get(model)
        .copied()
        .or_else(|| {
            model
                .rsplit_once('/')
                .map(|(_, bare)| bare.trim())
                .filter(|bare| !bare.is_empty())
                .and_then(|bare| ctx.model_windows.get(bare).copied())
        })
        .filter(|window| *window > 0)
        .unwrap_or(1_000_000)
}

/// D3 (S6): trigger tokens → Pi `reserveTokens` conversion, shared by the
/// global trigger and every per-model override.
fn reserve_from_trigger(window: u64, trigger: u64) -> u64 {
    window.saturating_sub(trigger).max(PI_MIN_RESERVE_TOKENS)
}

/// D3 (S6) / R27 P14: canonical `compaction.modelOverrides` key. Qualified
/// ids stay verbatim; bare ids are prefixed with the profile provider when
/// known, otherwise they are skipped (never write a bare `<model>` key).
fn override_model_key(provider_id: Option<&str>, model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    if model.contains('/') {
        return Some(model.to_string());
    }
    provider_id
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(|provider| format!("{provider}/{model}"))
}

/// D3 (S6): fetch (or create) one `modelOverrides.<key>` object so
/// `reserveTokens` and `keepRecentTokens` for the same model merge instead of
/// overwriting each other.
fn override_entry<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let entry = map.entry(key.to_string()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry
        .as_object_mut()
        .expect("modelOverrides entry is a JSON object")
}

/// I-083: pi-subagents v0.90.0 ships 6 builtin roles whose frontmatter
/// hard-codes `thinking:` (scout=low / researcher=medium / worker=high /
/// reviewer=high / oracle=high / evidence-auditor=high), so
/// `subagents.defaultThinking` only reaches them through
/// `agentOverrides.<role>.thinking`. The write and the clear branch of
/// [`apply_runtime_settings_to_settings_path`] share this one slot table.
pub const PI_SUBAGENT_THINKING_OVERRIDE_SLOTS: &[&str] = &[
    "scout", "researcher", "worker", "reviewer", "oracle", "evidence-auditor",
];

/// Qualify a bare model id with the profile's provider id so Pi's
/// `modelThinkingLevels` / `compaction.modelOverrides` keys are `<provider>/<model>`;
/// already-qualified ids and provider-less contexts stay unchanged.
pub fn qualify_model_key(provider_id: Option<&str>, model: &str) -> String {
    match provider_id {
        Some(pid) if !model.contains('/') => format!("{pid}/{model}"),
        _ => model.to_string(),
    }
}

/// D3 (S6): strict read-only snapshot of the `pi-subagents` extension in one
/// Pi-family agent directory. `settings.json.subagents` is runtime config and
/// is NEVER treated as installation evidence.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiSubagentsProbe {
    pub installed: bool,
    pub version: Option<String>,
    pub source: Option<String>,
    pub runtime_config_present: bool,
}

#[cfg_attr(not(test), allow(dead_code))]
fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_object().cloned())
}

#[cfg_attr(not(test), allow(dead_code))]
fn non_empty_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse `pi-subagents`, `pi-subagents@1.2.3` or `npm:pi-subagents@1.2.3`
/// into its version (when pinned). Any other package spec yields `None`.
#[cfg_attr(not(test), allow(dead_code))]
fn parse_pi_subagents_package_spec(spec: &str) -> Option<Option<String>> {
    let trimmed = spec.trim();
    let without_npm = trimmed.strip_prefix("npm:").unwrap_or(trimmed).trim();
    if without_npm.is_empty() {
        return None;
    }
    let (name, version) = match without_npm.rsplit_once('@') {
        Some((name, version)) if !name.trim().is_empty() => (name.trim(), Some(version.trim())),
        _ => (without_npm, None),
    };
    if !name.eq_ignore_ascii_case("pi-subagents") {
        return None;
    }
    Some(version.filter(|v| !v.is_empty()).map(str::to_string))
}

#[cfg_attr(not(test), allow(dead_code))]
fn version_from_probe_value(value: &Value) -> Option<String> {
    match value {
        Value::String(_) => non_empty_str(value),
        Value::Object(obj) => ["version", "lastSeenVersion", "lastSeen", "lastUsedVersion"]
            .iter()
            .find_map(|key| obj.get(*key).and_then(non_empty_str)),
        _ => None,
    }
}

/// D3 (S6): purely read-only `pi-subagents` install probe for one agent dir.
/// Evidence (any one installs):
/// 1. `settings.json.packages[]` string or `{ "source": ... }`;
/// 2. `npm/package.json` `dependencies` / `devDependencies`;
/// 3. `npm/node_modules/pi-subagents/package.json` with `name == "pi-subagents"`;
/// 4. `pi-subagents/last-seen-version.json` (also under `extensions/`) or
///    `extensionChangelogVersions` combined with `extensions/subagent/config.json`.
/// The function never creates, modifies or deletes a file.
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_pi_subagents_in_agent_dir(agent_dir: &Path) -> PiSubagentsProbe {
    let mut probe = PiSubagentsProbe::default();
    let settings = read_json_object(&agent_dir.join("settings.json"));
    probe.runtime_config_present = settings
        .as_ref()
        .is_some_and(|settings| settings.contains_key("subagents"));

    // Evidence 3: an installed package manifest inside node_modules.
    if let Some(package) = read_json_object(
        &agent_dir
            .join("npm")
            .join("node_modules")
            .join("pi-subagents")
            .join("package.json"),
    ) {
        if package.get("name").and_then(Value::as_str) == Some("pi-subagents") {
            probe.installed = true;
            probe.version = package.get("version").and_then(non_empty_str);
            probe.source = Some("npm.node_modules".to_string());
            return probe;
        }
    }

    // Evidence 2: declared npm dependency.
    if let Some(package) = read_json_object(&agent_dir.join("npm").join("package.json")) {
        for field in ["dependencies", "devDependencies"] {
            let Some(dependency) = package
                .get(field)
                .and_then(Value::as_object)
                .and_then(|deps| deps.get("pi-subagents"))
            else {
                continue;
            };
            probe.installed = true;
            probe.version = non_empty_str(dependency);
            probe.source = Some("npm.package.json".to_string());
            return probe;
        }
    }

    // Evidence 1: Pi's settings.json packages list.
    if let Some(package) = settings
        .as_ref()
        .and_then(|settings| settings.get("packages"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find_map(|package| match package {
            Value::String(spec) => parse_pi_subagents_package_spec(spec),
            Value::Object(obj) => obj
                .get("source")
                .and_then(Value::as_str)
                .and_then(parse_pi_subagents_package_spec),
            _ => None,
        })
    {
        probe.installed = true;
        probe.version = package;
        probe.source = Some("settings.packages".to_string());
        return probe;
    }

    // Evidence 4a: last-seen version marker (file presence alone installs).
    for relative in [
        "pi-subagents/last-seen-version.json",
        "extensions/pi-subagents/last-seen-version.json",
    ] {
        let path = agent_dir.join(relative);
        if !path.is_file() {
            continue;
        }
        probe.installed = true;
        probe.version = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .as_ref()
            .and_then(version_from_probe_value);
        probe.source = Some("last-seen-version".to_string());
        return probe;
    }

    // Evidence 4b: extension changelog + the subagent runtime config dir.
    if let Some(version) = settings
        .as_ref()
        .and_then(|settings| settings.get("extensionChangelogVersions"))
        .and_then(Value::as_object)
        .and_then(|versions| {
            versions
                .iter()
                .find(|(name, _)| {
                    let name = name.to_ascii_lowercase();
                    name.contains("pi-subagents") || name.contains("subagent")
                })
                .map(|(_, version)| version)
        })
        .and_then(version_from_probe_value)
    {
        if agent_dir.join("extensions/subagent/config.json").is_file() {
            probe.installed = true;
            probe.version = Some(version);
            probe.source = Some("extension-changelog".to_string());
        }
    }

    probe
}

/// D3 (S6): host Pi directory delegate for the write-path gate
/// (`RuntimeApplyContext::pi_subagents_installed`).
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_pi_subagents_extension(user_home: &Path) -> bool {
    detect_pi_subagents_in_agent_dir(&pi_family_dir(user_home, AgentKind::Pi)).installed
}

/// Pure-config channel shared by Pi (`~/.pi/agent/settings.json`) and OMP
/// (`~/.omp/agent/settings.json`). Only `settings_path` is touched: `auth.json`
/// and `models.json` are never read, written, created, or deleted here, and the
/// `encrypted_payload` never enters this function. Returns true when the file
/// was written.
pub fn apply_runtime_settings_to_settings_path(
    settings_path: &Path,
    settings: &ProfileRuntimeSettings,
    ctx: &RuntimeApplyContext,
) -> Result<bool> {
    let had_file = settings_path.exists();
    let existing = read_existing_file_bytes(settings_path)?;
    let mut root: Value = parse_existing_json_object(
        existing.as_deref(),
        "existing settings.json is not valid JSON",
    )?;
    let obj = root
        .as_object_mut()
        .context("settings.json root must be a JSON object")?;

    // defaultModel: only written when configured; never deleted (the auth
    // channel owns the fallback default). User-owned blocks such as
    // `defaultProjectTrust` / `packages` / `defaultTools` /
    // `extensionChangelogVersions` are never touched by this function.
    // I-064: a `"<provider>/<model>"` value (contains `/`, both sides
    // non-empty) splits into `defaultProvider` + `defaultModel` so the
    // qualified rotate id locks the target vendor. D3 (S6): a bare model id
    // with a known profile provider also writes the provider/default pair
    // (never a bare `defaultModel` that leaves the previous provider stale);
    // a provider-less ctx keeps the historical single-key behavior.
    if let Some(model) = settings
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match model.split_once('/') {
            Some((provider, bare)) if !provider.trim().is_empty() && !bare.trim().is_empty() => {
                obj.insert(
                    "defaultProvider".to_string(),
                    Value::String(provider.trim().to_string()),
                );
                obj.insert(
                    "defaultModel".to_string(),
                    Value::String(bare.trim().to_string()),
                );
            }
            _ => {
                obj.insert("defaultModel".to_string(), Value::String(model.to_string()));
                // Only a truly bare id (no `/` at all) is paired with the
                // known provider; malformed `/model` / `provider/` values keep
                // the historical single-key behavior.
                if !model.contains('/') {
                    if let Some(provider) = ctx
                        .provider_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|provider| !provider.is_empty())
                    {
                        obj.insert(
                            "defaultProvider".to_string(),
                            Value::String(provider.to_string()),
                        );
                    }
                }
            }
        }
    }

    // defaultThinkingLevel: None means the panel-managed slot is cleared.
    match settings
        .default_thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(level) => {
            obj.insert(
                "defaultThinkingLevel".to_string(),
                Value::String(level.to_string()),
            );
        }
        None => {
            obj.remove("defaultThinkingLevel");
        }
    }

    // modelThinkingLevels: the runtime-settings map is authoritative for this
    // key; empty map removes the whole key.
    if settings.model_thinking_levels.is_empty() {
        obj.remove("modelThinkingLevels");
    } else {
        let mut levels = Map::new();
        for (model, level) in &settings.model_thinking_levels {
            let model = model.trim();
            if model.is_empty() {
                continue;
            }
            levels.insert(
                qualify_model_key(ctx.provider_id.as_deref(), model),
                Value::String(level.trim().to_string()),
            );
        }
        if levels.is_empty() {
            obj.remove("modelThinkingLevels");
        } else {
            obj.insert("modelThinkingLevels".to_string(), Value::Object(levels));
        }
    }

    // I-071 (C038 R1a): `enabledModels` is a global-scope key (Pi 1.6 scoped
    // `/model` view). The channel fires only for the panel's global runtime
    // config (`!is_third_party_api && provider_id.is_none()` — the PUT
    // global-runtime-settings path is the only such caller); every single-card
    // context (official or third-party API) binds a provider id, keeps the
    // stage-028 models.json catalog sync instead, and never touches this
    // shared key. Three states: a list that is non-empty after dropping blank
    // ids writes the order-preserving, de-duplicated, provider-qualified
    // array; a list that filters to empty (incl. `[]`) removes the key so Pi
    // falls back to its full catalog — an empty array is never written;
    // `None` leaves any existing key untouched.
    if !ctx.is_third_party_api && ctx.provider_id.is_none() {
        if let Some(enabled) = settings.enabled_models.as_ref() {
            let mut qualified: Vec<String> = Vec::with_capacity(enabled.len());
            for option in enabled {
                let id = option.id.trim();
                if id.is_empty() {
                    continue;
                }
                let key = qualify_model_key(ctx.provider_id.as_deref(), id);
                if !qualified.contains(&key) {
                    qualified.push(key);
                }
            }
            if qualified.is_empty() {
                obj.remove("enabledModels");
            } else {
                obj.insert(
                    "enabledModels".to_string(),
                    Value::Array(qualified.into_iter().map(Value::String).collect()),
                );
            }
        }
    }

    // subagents: only enter when a setting or an existing `subagents` block is
    // present, so a clean settings.json never gains an empty `subagents: {}`.
    // D3 (S6): a probed-missing pi-subagents extension (`Some(false)`) gates
    // the whole block off — never create or mutate `subagents.*` when the
    // extension is absent. `None` (not probed) keeps the historical behavior.
    let sub_model = settings
        .subagent_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sub_thinking = settings
        .subagent_thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if ctx.pi_subagents_installed != Some(false)
        && (sub_model.is_some() || sub_thinking.is_some() || obj.contains_key("subagents"))
    {
        let subagents = obj
            .entry("subagents".to_string())
            .or_insert_with(|| json!({}));
        if !subagents.is_object() {
            *subagents = json!({});
        }
        let sub = subagents
            .as_object_mut()
            .expect("subagents is a JSON object");
        match sub_model {
            Some(m) => {
                // Pi resolves subagent models by bare id: strip any provider
                // prefix. A stale `defaultProvider` would 404 after a switch.
                let pure = m.rsplit_once('/').map(|(_, name)| name.trim()).unwrap_or(m);
                sub.insert(
                    "defaultModel".to_string(),
                    Value::String(pure.to_string()),
                );
                sub.remove("defaultProvider");
            }
            None => {
                sub.remove("defaultModel");
                sub.remove("defaultProvider");
            }
        }
        match sub_thinking {
            Some(level) => {
                sub.insert(
                    "defaultThinking".to_string(),
                    Value::String(level.to_string()),
                );
                let overrides = sub
                    .entry("agentOverrides".to_string())
                    .or_insert_with(|| json!({}));
                if !overrides.is_object() {
                    *overrides = json!({});
                }
                let overrides = overrides
                    .as_object_mut()
                    .expect("agentOverrides is a JSON object");
                for &slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
                    let entry = overrides
                        .entry(slot.to_string())
                        .or_insert_with(|| json!({}));
                    if !entry.is_object() {
                        *entry = json!({});
                    }
                    entry
                        .as_object_mut()
                        .expect("agentOverrides slot is a JSON object")
                        .insert("thinking".to_string(), Value::String(level.to_string()));
                }
            }
            None => {
                sub.remove("defaultThinking");
                if let Some(overrides) =
                    sub.get_mut("agentOverrides").and_then(Value::as_object_mut)
                {
                    for &slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
                        if let Some(entry) = overrides.get_mut(slot).and_then(Value::as_object_mut)
                        {
                            entry.remove("thinking");
                        }
                    }
                }
            }
        }
    }

    // compaction: same presence gate as subagents.
    let comp_enabled = settings.auto_compact_enabled;
    let comp_keep = settings.auto_compact_keep_recent_tokens;
    let comp_trigger = settings.auto_compact_trigger_tokens;
    let has_overrides = !settings.model_compact_overrides.is_empty();
    let has_keep_recent = !settings.model_keep_recent_overrides.is_empty();
    if comp_enabled.is_some()
        || comp_keep.is_some()
        || comp_trigger.is_some()
        || has_overrides
        || has_keep_recent
        || obj.contains_key("compaction")
    {
        let compaction = obj
            .entry("compaction".to_string())
            .or_insert_with(|| json!({}));
        if !compaction.is_object() {
            *compaction = json!({});
        }
        let comp = compaction
            .as_object_mut()
            .expect("compaction is a JSON object");
        if let Some(enabled) = comp_enabled {
            comp.insert("enabled".to_string(), Value::Bool(enabled));
        }
        // D3 (S6) red line 5: `None` means "the panel has no opinion" — never
        // touch a user-authored `compaction.enabled` (true OR false).
        match comp_keep {
            Some(tokens) => {
                comp.insert("keepRecentTokens".to_string(), Value::from(tokens));
            }
            None => {
                comp.remove("keepRecentTokens");
            }
        }

        // Canonical per-model keys, computed once. Bare ids in a
        // provider-less context cannot be qualified and are skipped (R27
        // P14: never write a bare `<model>` key into `modelOverrides`).
        let compact_override_entries: Vec<(String, u64)> = settings
            .model_compact_overrides
            .iter()
            .filter_map(|(model, trigger)| {
                override_model_key(ctx.provider_id.as_deref(), model)
                    .map(|key| (key, *trigger))
            })
            .collect();
        let keep_recent_entries: Vec<(String, u64)> = settings
            .model_keep_recent_overrides
            .iter()
            .filter_map(|(model, keep)| {
                override_model_key(ctx.provider_id.as_deref(), model)
                    .map(|key| (key, *keep))
            })
            .collect();

        match comp_trigger {
            Some(trigger) => {
                // Reference window: the configured main model's context window,
                // falling back to Pi's 1M default when unknown.
                let window = settings
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|model| resolve_model_window(ctx, model))
                    .unwrap_or(1_000_000);
                let reserve = reserve_from_trigger(window, trigger);
                // A second model with a window at or below the derived global
                // reserve would trip compaction on every turn; in that case (or
                // when the user declared per-model overrides) the global reserve
                // stays at Pi's floor and each bigger model gets its own
                // `<provider>/<model>` override instead.
                let has_small_window = ctx.model_windows.values().any(|w| *w <= reserve);
                if has_small_window
                    || !compact_override_entries.is_empty()
                    || !keep_recent_entries.is_empty()
                {
                    comp.insert(
                        "reserveTokens".to_string(),
                        Value::from(PI_MIN_RESERVE_TOKENS),
                    );
                    let mut overrides_map = Map::new();
                    for (model, w) in &ctx.model_windows {
                        let model_reserve = reserve_from_trigger(*w, trigger);
                        if model_reserve > PI_MIN_RESERVE_TOKENS {
                            if let Some(key) =
                                override_model_key(ctx.provider_id.as_deref(), model)
                            {
                                override_entry(&mut overrides_map, &key)
                                    .insert("reserveTokens".to_string(), Value::from(model_reserve));
                            }
                        }
                    }
                    // D3 (S6) bug 1: `model_compact_overrides` values are
                    // TRIGGER tokens, not reserves — convert with the same
                    // window-minus-trigger formula as the global trigger.
                    for (key, trigger) in &compact_override_entries {
                        let model_window = resolve_model_window(ctx, key);
                        let model_reserve = reserve_from_trigger(model_window, *trigger);
                        override_entry(&mut overrides_map, key)
                            .insert("reserveTokens".to_string(), Value::from(model_reserve));
                    }
                    // D3 (S6) bug 4: per-model `keepRecentTokens` merges into
                    // the same model object as its reserve, and creates the
                    // object when only the keep value is configured.
                    for (key, keep) in &keep_recent_entries {
                        override_entry(&mut overrides_map, key)
                            .insert("keepRecentTokens".to_string(), Value::from(*keep));
                    }
                    if overrides_map.is_empty() {
                        comp.remove("modelOverrides");
                    } else {
                        comp.insert(
                            "modelOverrides".to_string(),
                            Value::Object(overrides_map),
                        );
                    }
                } else {
                    comp.insert("reserveTokens".to_string(), Value::from(reserve));
                    comp.remove("modelOverrides");
                }
            }
            None => {
                if !compact_override_entries.is_empty() || !keep_recent_entries.is_empty() {
                    let mut overrides_map = Map::new();
                    for (key, trigger) in &compact_override_entries {
                        let model_window = resolve_model_window(ctx, key);
                        let model_reserve = reserve_from_trigger(model_window, *trigger);
                        override_entry(&mut overrides_map, key)
                            .insert("reserveTokens".to_string(), Value::from(model_reserve));
                    }
                    for (key, keep) in &keep_recent_entries {
                        override_entry(&mut overrides_map, key)
                            .insert("keepRecentTokens".to_string(), Value::from(*keep));
                    }
                    if overrides_map.is_empty() {
                        comp.remove("modelOverrides");
                    } else {
                        comp.insert(
                            "modelOverrides".to_string(),
                            Value::Object(overrides_map),
                        );
                    }
                } else {
                    // Both unset: restore Pi defaults by removing the managed keys.
                    comp.remove("reserveTokens");
                    comp.remove("modelOverrides");
                }
            }
        }
    }

    let obj_after = root.as_object().expect("root is a JSON object");
    if obj_after.is_empty() && !had_file {
        return Ok(false);
    }
    let bytes = serde_json::to_vec_pretty(&root).context("failed to serialize settings.json")?;
    atomic_write_file(settings_path, &bytes, true)?;
    Ok(true)
}

impl AgentProvider for PiProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let dir = user_home.join(".pi").join("agent");
        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        for (key, name) in [
            (AUTH_FILE_KEY, "auth.json"),
            (MODELS_FILE_KEY, "models.json"),
            (SETTINGS_FILE_KEY, "settings.json"),
        ] {
            let path = dir.join(name);
            if path.exists() {
                let bytes = fs::read(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                if key == AUTH_FILE_KEY {
                    if let Some(h) = extract_hint_from_auth_bytes(&bytes) {
                        hints.push(h);
                    }
                }
                payload
                    .files
                    .insert(key.to_string(), encode_snapshot_bytes(&bytes));
            }
        }

        if payload.files.is_empty() {
            bail!("未在本机检测到 Pi 登录态或配置（~/.pi/agent/）");
        }

        let hint = if hints.is_empty() {
            "Pi Agent Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let dir = user_home.join(".pi").join("agent");
        vec![
            dir.join("auth.json"),
            dir.join("models.json"),
            dir.join("settings.json"),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let dir = user_home.join(".pi").join("agent");
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;

        let auth_path = dir.join("auth.json");
        let merged_auth = if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = read_existing_file_bytes(&auth_path)?;
            Some(merge_auth_json(existing.as_deref(), payload)?)
        } else {
            None
        };

        let models_path = dir.join("models.json");
        let merged_models = if payload.files.contains_key(MODELS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = read_existing_file_bytes(&models_path)?;
            Some(merge_models_json(existing.as_deref(), payload)?)
        } else {
            None
        };

        let settings_path = dir.join("settings.json");
        let existing_settings = read_existing_file_bytes(&settings_path)?;
        let merged_settings = merge_settings_json(existing_settings.as_deref(), payload)?;

        // All merges succeeded (corrupt existing files abort above);
        // only now does anything reach the disk.
        if let Some(merged) = merged_auth {
            atomic_write_file(&auth_path, &merged, true)?;
            touched.push(auth_path);
        }
        if let Some(merged) = merged_models {
            atomic_write_file(&models_path, &merged, true)?;
            touched.push(models_path);
        }
        if let Some(merged_settings) = merged_settings {
            atomic_write_file(&settings_path, &merged_settings, true)?;
            touched.push(settings_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let agent_dir = instance_dir.join("agent");
        fs::create_dir_all(&agent_dir)
            .with_context(|| format!("failed to create {}", agent_dir.display()))?;

        let live_dir = user_home.join(".pi").join("agent");

        if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let merged_auth = merge_auth_json(None, payload)?;
            atomic_write_file(&agent_dir.join("auth.json"), &merged_auth, true)?;
        }

        if payload.files.contains_key(MODELS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let base_models = read_existing_file_bytes(&live_dir.join("models.json"))?;
            let merged_models = merge_models_json(base_models.as_deref(), payload)?;
            atomic_write_file(&agent_dir.join("models.json"), &merged_models, true)?;
        }

        let live_settings = read_existing_file_bytes(&live_dir.join("settings.json"))?;
        if let Some(merged_settings) = merge_settings_json(live_settings.as_deref(), payload)? {
            atomic_write_file(&agent_dir.join("settings.json"), &merged_settings, true)?;
        } else if let Some(bytes) = live_settings {
            let _ = atomic_write_file(&agent_dir.join("settings.json"), &bytes, true);
        }

        // Shallow isolation: share host Pi sessions, trust decisions, and extensions/bin
        // while keeping auth.json and models.json isolated per profile.
        for item in ["sessions", "trust.json", "bin", "install"] {
            super::symlink_if_target_exists(&live_dir.join(item), &agent_dir.join(item))?;
        }

        let mut env = HashMap::new();
        env.insert(
            "PI_CODING_AGENT_DIR".to_string(),
            agent_dir.display().to_string(),
        );
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            let (_, api) = resolve_provider_and_api(payload);
            if api == "anthropic-messages" {
                env.insert("ANTHROPIC_API_KEY".to_string(), trimmed);
            } else if api == "google-generative-ai" {
                env.insert("GEMINI_API_KEY".to_string(), trimmed);
            } else {
                env.insert("OPENAI_API_KEY".to_string(), trimmed);
            }
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let dir = user_home.join(".pi").join("agent");
        let auth_path = dir.join("auth.json");
        let models_path = dir.join("models.json");
        let mut parts = Vec::new();

        if auth_path.exists() {
            if let Ok(bytes) = fs::read(&auth_path) {
                if let Some(h) = extract_hint_from_auth_bytes(&bytes) {
                    parts.push(h);
                } else {
                    parts.push("auth.json".to_string());
                }
            }
        }
        if models_path.exists() && parts.is_empty() {
            parts.push("models.json".to_string());
        }

        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, parts.join(" · "))
        }
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        check_pi_style_payload("Pi", payload)
    }

    fn apply_runtime_settings_only(
        &self,
        user_home: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        let agent_dir = user_home.join(".pi").join("agent");
        let settings_path = agent_dir.join("settings.json");
        let mut touched = Vec::new();
        if apply_runtime_settings_to_settings_path(&settings_path, settings, ctx)? {
            touched.push(settings_path);
        }
        // Stage-028 S1: in-place models.json sync; strictly no-op (no read,
        // no write, no create) unless enabled_models + third-party + an
        // existing providers[provider_id] node all line up.
        let models_path = agent_dir.join("models.json");
        if sync_enabled_models_json(&models_path, settings, ctx)? {
            touched.push(models_path);
        }
        Ok(touched)
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        // prepare_isolated_dir keeps Pi state in `<instance_dir>/agent`.
        let agent_dir = instance_dir.join("agent");
        let settings_path = agent_dir.join("settings.json");
        apply_runtime_settings_to_settings_path(&settings_path, settings, ctx)?;
        let models_path = agent_dir.join("models.json");
        sync_enabled_models_json(&models_path, settings, ctx)?;
        Ok(())
    }
}

/// Stage-028 S1 `enabled_models` channel: in-place sync of the existing
/// `providers[provider_id].models` array in an already-present models.json.
/// Strictly conditional no-op: when `settings.enabled_models` is `None` (or
/// empty), the profile is not third-party, `ctx.provider_id` is unset, the
/// file does not exist, or the provider node does not exist — models.json is
/// never read or written, and nothing is created (stage-027 contract,
/// locked by
/// `pi_runtime_settings_only_writes_keys_and_never_touches_auth_or_models`).
/// When it does fire, only the `models` array of the existing provider entry
/// is rewritten: ids already present keep their full original entry
/// (`compat` / `input` / `maxTokens` / `reasoning` / … survive verbatim),
/// new ids get a canonical entry (`id`, `name`, `reasoning: true`,
/// `input: ["text"]`, `contextWindow` only when non-zero), ids missing from
/// the snapshot are removed, order follows the snapshot. `apiKey` /
/// `baseUrl` / `api` siblings and `auth.json` are never touched; returns
/// true when models.json was written.
pub fn sync_enabled_models_json(
    models_path: &Path,
    settings: &ProfileRuntimeSettings,
    ctx: &RuntimeApplyContext,
) -> Result<bool> {
    let Some(enabled) = settings
        .enabled_models
        .as_ref()
        .filter(|enabled| !enabled.is_empty())
    else {
        return Ok(false);
    };
    if !ctx.is_third_party_api {
        return Ok(false);
    }
    let Some(provider_id) = ctx
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return Ok(false);
    };
    if !models_path.exists() {
        return Ok(false);
    }
    let Some(bytes) = read_existing_file_bytes(models_path)? else {
        return Ok(false);
    };
    // A corrupt existing models.json aborts the sync with the original
    // bytes intact instead of being silently skipped or cleared.
    let mut root = parse_existing_json_object(
        Some(&bytes),
        "existing models.json is not valid JSON",
    )?;
    let Some(provider_entry) = root
        .get_mut("providers")
        .and_then(Value::as_object_mut)
        .and_then(|providers| providers.get_mut(provider_id))
        .and_then(Value::as_object_mut)
    else {
        return Ok(false);
    };
    let existing_models = provider_entry
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut rebuilt: Vec<Value> = Vec::with_capacity(enabled.len());
    let mut seen: Vec<String> = Vec::with_capacity(enabled.len());
    for option in enabled {
        let id = option.id.trim();
        if id.is_empty() || seen.iter().any(|seen_id| seen_id == id) {
            continue;
        }
        seen.push(id.to_string());
        if let Some(original) = existing_models
            .iter()
            .find(|model| model.get("id").and_then(Value::as_str) == Some(id))
        {
            rebuilt.push(original.clone());
        } else {
            let mut entry = serde_json::Map::new();
            entry.insert("id".to_string(), Value::String(id.to_string()));
            entry.insert(
                "name".to_string(),
                Value::String(
                    option
                        .name
                        .clone()
                        .map(|name| name.trim().to_string())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| id.to_string()),
                ),
            );
            entry.insert("reasoning".to_string(), Value::Bool(true));
            entry.insert("input".to_string(), json!(["text"]));
            if let Some(window) = option.context_window.filter(|window| *window > 0) {
                entry.insert("contextWindow".to_string(), json!(window));
            }
            rebuilt.push(Value::Object(entry));
        }
    }
    if rebuilt == existing_models {
        return Ok(false);
    }
    provider_entry.insert("models".to_string(), Value::Array(rebuilt));
    let out = serde_json::to_vec_pretty(&root).context("failed to serialize models.json")?;
    atomic_write_file(models_path, &out, true)?;
    Ok(true)
}

pub fn check_pi_style_payload(label: &str, payload: &SecretPayload) -> ProfileCheckResult {
    let checked_at = now_iso();
    let mut details = HashMap::new();

    if let Some(url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
        details.insert("baseUrl".to_string(), url.to_string());
    }
    if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
        details.insert("model".to_string(), model.to_string());
    }

    if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
        match decode_snapshot_bytes(auth_raw)
            .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
        {
            Ok(val) => {
                if val.as_object().is_some_and(|o| !o.is_empty()) {
                    details.insert("authType".to_string(), format!("{label} auth.json"));
                    return ProfileCheckResult {
                        ok: true,
                        status: "valid".to_string(),
                        message: format!("{label} auth.json 凭据结构完整"),
                        details,
                        checked_at,
                    };
                }
                return ProfileCheckResult {
                    ok: false,
                    status: "error".to_string(),
                    message: format!("{label} auth.json 为空对象"),
                    details,
                    checked_at,
                };
            }
            Err(e) => {
                return ProfileCheckResult {
                    ok: false,
                    status: "error".to_string(),
                    message: format!("{label} auth.json 解析失败: {e}"),
                    details,
                    checked_at,
                };
            }
        }
    }

    if let Some(api_key) = payload.api_key.as_deref() {
        details.insert("authType".to_string(), "API Key".to_string());
        if let Err(e) = validate_api_key_basic(api_key) {
            return ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: e.to_string(),
                details,
                checked_at,
            };
        }
        details.insert("maskedKey".to_string(), mask_secret(api_key));
        return ProfileCheckResult {
            ok: true,
            status: "valid".to_string(),
            message: format!("{label} API Key 格式校验通过"),
            details,
            checked_at,
        };
    }

    if payload.files.contains_key(MODELS_FILE_KEY) {
        details.insert("authType".to_string(), "Models Snapshot".to_string());
        return ProfileCheckResult {
            ok: true,
            status: "valid".to_string(),
            message: format!("{label} models.json 配置快照完整"),
            details,
            checked_at,
        };
    }

    ProfileCheckResult {
        ok: false,
        status: "error".to_string(),
        message: format!("未配置可用的 {label} API Key 或 auth.json"),
        details,
        checked_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RuntimeModelOption;
    use tempfile::tempdir;

    #[test]
    fn pi_apply_updates_models_and_auth_and_isolates_leaf_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"existing":{"baseUrl":"https://keep.test"}}}"#,
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-ant-pi-1234".into()),
            base_url: Some("https://anthropic-relay.example.com".into()),
            model: Some("claude-sonnet-4".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = PiProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let models: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        assert_eq!(models["providers"]["existing"]["baseUrl"], "https://keep.test");
        assert_eq!(models["providers"]["anthropic"]["api"], "anthropic-messages");
        assert_eq!(models["providers"]["anthropic"]["apiKey"], "sk-ant-pi-1234");

        let inst_dir = tmp.path().join("inst-pi");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("PI_CODING_AGENT_DIR").map(String::as_str),
            Some(inst_dir.join("agent").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-pi-1234")
        );
        assert!(inst_dir.join("agent/auth.json").exists());
    }

    #[test]
    fn pi_provider_options_custom_id_protocol_and_extra_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".into(), "zenmux".into());
        provider_options.insert("piApiProtocol".into(), "openai-responses".into());
        provider_options.insert(
            "piExtraModels".into(),
            "gpt-5-codex, deepseek-r1\nclaude-sonnet-4, gpt-5-codex".into(),
        );

        let payload = SecretPayload {
            api_key: Some("sk-zm-test-123".into()),
            base_url: Some("https://zenmux.ai/api/v1".into()),
            model: Some("gpt-5".into()),
            provider_options,
            ..Default::default()
        };

        let provider = PiProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let models: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let p = &models["providers"]["zenmux"];
        assert_eq!(p["baseUrl"], "https://zenmux.ai/api/v1");
        assert_eq!(p["api"], "openai-responses");
        assert_eq!(p["apiKey"], "sk-zm-test-123");
        let ids: Vec<&str> = p["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["gpt-5", "gpt-5-codex", "deepseek-r1", "claude-sonnet-4"]
        );

        let auth: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth["zenmux"]["key"], "sk-zm-test-123");

        let settings: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["defaultProvider"], "zenmux");
        assert_eq!(settings["defaultModel"], "gpt-5");

        // Re-applying with a narrowed model list must remove deselected models and update defaultModel.
        let mut updated_options = HashMap::new();
        updated_options.insert("piProviderId".into(), "zenmux".into());
        updated_options.insert("piApiProtocol".into(), "openai-responses".into());
        updated_options.insert("piExtraModels".into(), "claude-sonnet-4".into());
        let updated_payload = SecretPayload {
            api_key: Some("sk-zm-test-123".into()),
            base_url: Some("https://zenmux.ai/api/v1".into()),
            model: Some("deepseek-r1".into()),
            provider_options: updated_options,
            ..Default::default()
        };
        provider.apply_to_default(&home, &updated_payload).unwrap();

        let models_after: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let ids_after: Vec<&str> = models_after["providers"]["zenmux"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids_after, vec!["deepseek-r1", "claude-sonnet-4"]);

        let settings_after: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings_after["defaultProvider"], "zenmux");
        assert_eq!(settings_after["defaultModel"], "deepseek-r1");
    }

    #[test]
    fn pi_infer_native_builtin_domains() {
        let cases: Vec<(&str, (&str, &str))> = vec![
            (
                "https://open.bigmodel.cn/api/coding/paas/v4",
                ("zai-coding-cn", "openai-completions"),
            ),
            (
                "https://open.bigmodel.cn/api/paas/v4",
                ("zai-coding-cn", "openai-completions"),
            ),
            ("https://api.z.ai/api/coding/paas/v4", ("zai", "openai-completions")),
            ("https://api.deepseek.com", ("deepseek", "openai-completions")),
            ("https://api.moonshot.cn/v1", ("moonshotai-cn", "openai-completions")),
            ("https://api.moonshot.ai/v1", ("moonshotai", "openai-completions")),
            (
                "https://api.kimi.com/coding/v1",
                ("kimi-coding", "openai-completions"),
            ),
            (
                "https://api.kimi.ai/coding/v1",
                ("kimi-coding", "openai-completions"),
            ),
            (
                "https://opencode.ai/zen/go/v1",
                ("opencode-go", "openai-completions"),
            ),
            (
                "https://opencode.ai/inference/go/v1",
                ("opencode-go", "openai-completions"),
            ),
            ("https://opencode.ai/zen/v1", ("opencode", "openai-completions")),
            (
                "https://opencode.ai/inference/v1",
                ("opencode", "openai-completions"),
            ),
            (
                "https://ark.cn-beijing.volces.com/api/v3",
                ("volcengine", "openai-completions"),
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(
                infer_provider_and_api(Some(url), Some("m")),
                expected,
                "url: {url}"
            );
        }
        // /anthropic endpoints keep the generic anthropic mapping.
        assert_eq!(
            infer_provider_and_api(Some("https://open.bigmodel.cn/api/anthropic"), Some("glm-5.3")),
            ("anthropic", "anthropic-messages")
        );
        assert_eq!(
            infer_provider_and_api(Some("https://api.deepseek.com/anthropic"), Some("m")),
            ("anthropic", "anthropic-messages")
        );
        // ark /api/plan (no /v3): protocol stays controlled by explicit piApiProtocol;
        // default inference is openai-completions and resolve_provider_and_api applies
        // the explicit override.
        assert_eq!(
            infer_provider_and_api(Some("https://ark.cn-beijing.volces.com/api/plan"), Some("m")),
            ("volcengine", "openai-completions")
        );
        let mut opts = HashMap::new();
        opts.insert(
            "piApiProtocol".to_string(),
            "anthropic-messages".to_string(),
        );
        let payload = SecretPayload {
            base_url: Some("https://ark.cn-beijing.volces.com/api/plan".into()),
            provider_options: opts,
            ..Default::default()
        };
        let (id, api) = resolve_provider_and_api(&payload);
        assert_eq!((id.as_str(), api.as_str()), ("volcengine", "anthropic-messages"));
        // kimi-coding defaults to openai-completions; explicit anthropic-messages wins.
        let mut kimi_opts = HashMap::new();
        kimi_opts.insert(
            "piApiProtocol".to_string(),
            "anthropic-messages".to_string(),
        );
        let kimi_payload = SecretPayload {
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            provider_options: kimi_opts,
            ..Default::default()
        };
        let (id, api) = resolve_provider_and_api(&kimi_payload);
        assert_eq!((id.as_str(), api.as_str()), ("kimi-coding", "anthropic-messages"));
    }

    #[test]
    fn pi_native_builtin_multi_protocol_skips_models_json_node() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"keepme":{"baseUrl":"https://keep.test"}}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-zen-go-1111".into()),
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            model: Some("deepseek-v4.1-flash".into()),
            provider_options,
            ..Default::default()
        };

        let provider = PiProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let models: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        // No single-protocol node for the multi-protocol builtin provider:
        // its builtin multi-protocol routing stays untouched.
        assert!(models["providers"].get("opencode-go").is_none());
        assert_eq!(models["providers"]["keepme"]["baseUrl"], "https://keep.test");

        let auth: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["opencode-go"]["key"], "sk-zen-go-1111");

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["defaultProvider"], "opencode-go");
        assert_eq!(settings["defaultModel"], "deepseek-v4.1-flash");
    }

    #[test]
    fn pi_native_builtin_skip_requires_builtin_defaults() {
        // A custom (non-default) baseUrl breaks the skip gate: the provider node
        // is written with only the relay override, no models key.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        provider_options.insert("piProviderId".to_string(), "opencode-go".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-zen-go-2222".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("deepseek-v4.1-flash".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let entry = &models["providers"]["opencode-go"];
        assert_eq!(entry["baseUrl"], "https://relay.example.com/v1");
        assert_eq!(entry["apiKey"], "sk-zen-go-2222");
        assert!(entry.get("models").is_none());

        // Without piNativeBuiltin=true the skip gate never applies.
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let payload2 = SecretPayload {
            api_key: Some("sk-zen-go-3333".into()),
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            model: Some("deepseek-v4.1-flash".into()),
            ..Default::default()
        };
        PiProvider.apply_to_default(&home2, &payload2).unwrap();
        let models2: Value = serde_json::from_str(
            &fs::read_to_string(home2.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        assert!(models2["providers"]["opencode-go"].is_object());
    }

    #[test]
    fn pi_model_configs_full_capabilities_and_builtin_inherit() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        // Existing entry for glm-5.4 with unknown fields that must survive.
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://old.test","apiKey":"old","models":[{"id":"glm-5.4","unknownKeep":true}]}}}"#,
        )
        .unwrap();

        let model_configs = serde_json::json!([
            {
                "id": "glm-5.3",
                "name": "GLM 5.3",
                "builtinInherit": true
            },
            {
                "id": "glm-5.4",
                "name": "GLM 5.4",
                "reasoning": true,
                "input": ["text", "image"],
                "contextWindow": 1048576,
                "maxTokens": 131072,
                "thinkingLevelMap": {
                    "off": null,
                    "low": "low",
                    "high": "high",
                    "max": "max"
                },
                "compat": {
                    "thinkingFormat": "zai",
                    "supportsReasoningEffort": true
                },
                "cost": {"input": 2, "output": 8}
            },
            {
                "id": "empty-maps",
                "thinkingLevelMap": {},
                "compat": {}
            }
        ])
        .to_string();

        let mut provider_options = HashMap::new();
        provider_options.insert("piModelConfigs".to_string(), model_configs);
        provider_options.insert("piDisplayName".to_string(), "Zhipu GLM".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-zai-coding-4444".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.3".into()),
            provider_options,
            ..Default::default()
        };

        let provider = PiProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let models: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        let entry = &models["providers"]["zai-coding-cn"];
        assert_eq!(entry["name"], "Zhipu GLM");
        assert_eq!(entry["baseUrl"], "https://open.bigmodel.cn/api/coding/paas/v4");
        assert_eq!(entry["apiKey"], "sk-zai-coding-4444");
        let arr = entry["models"].as_array().unwrap();
        let ids: Vec<&str> = arr.iter().map(|m| m["id"].as_str().unwrap()).collect();
        // builtinInherit glm-5.3 must NOT be written into the models array;
        // default model glm-5.3 is inherited from the builtin catalog too.
        assert_eq!(ids, vec!["glm-5.4", "empty-maps"]);

        let glm = arr.iter().find(|m| m["id"] == "glm-5.4").unwrap();
        assert_eq!(glm["name"], "GLM 5.4");
        assert_eq!(glm["reasoning"], true);
        assert_eq!(glm["input"], serde_json::json!(["text", "image"]));
        assert_eq!(glm["contextWindow"], 1048576);
        assert_eq!(glm["maxTokens"], 131072);
        assert_eq!(glm["cost"]["input"], 2);
        assert_eq!(glm["cost"]["output"], 8);
        assert_eq!(glm["cost"]["cacheRead"], 0);
        assert_eq!(
            glm["thinkingLevelMap"],
            serde_json::json!({"off": null, "low": "low", "high": "high", "max": "max"})
        );
        assert_eq!(
            glm["compat"],
            serde_json::json!({"thinkingFormat": "zai", "supportsReasoningEffort": true})
        );
        // Unknown field from the previous models.json entry must be preserved.
        assert_eq!(glm["unknownKeep"], true);

        let empty = arr.iter().find(|m| m["id"] == "empty-maps").unwrap();
        assert!(empty.get("thinkingLevelMap").is_none());
        assert!(empty.get("compat").is_none());

        let settings: Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["defaultProvider"], "zai-coding-cn");
        assert_eq!(settings["defaultModel"], "glm-5.3");
    }

    #[test]
    fn pi_model_entry_never_persists_zero_window_or_tokens() {
        // Previous entries carry a stale 0 for one id and positive values for
        // another; configs cover absent, explicit 0 and explicit positive
        // window/token values. models.json must never contain a `0` under
        // contextWindow/maxTokens.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"my-relay":{"baseUrl":"https://old.test","apiKey":"old","api":"openai-completions","models":[{"id":"stale-zero","contextWindow":0,"maxTokens":0},{"id":"kept-positive","contextWindow":200000,"maxTokens":8192}]}}}"#,
        )
        .unwrap();

        let model_configs = serde_json::json!([
            { "id": "stale-zero" },
            { "id": "kept-positive" },
            { "id": "explicit-zero", "contextWindow": 0, "maxTokens": 0 },
            {
                "id": "explicit-positive",
                "contextWindow": 1048576,
                "maxTokens": 131072
            }
        ])
        .to_string();

        let mut provider_options = HashMap::new();
        provider_options.insert("piModelConfigs".to_string(), model_configs);
        provider_options.insert("piProviderId".to_string(), "my-relay".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-relay-6001".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("stale-zero".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();

        let raw = fs::read_to_string(agent_dir.join("models.json")).unwrap();
        assert!(!raw.contains("\"contextWindow\": 0"));
        assert!(!raw.contains("\"maxTokens\": 0"));

        let models: Value = serde_json::from_str(&raw).unwrap();
        let arr = models["providers"]["my-relay"]["models"].as_array().unwrap();
        let stale = arr.iter().find(|m| m["id"] == "stale-zero").unwrap();
        // Stale 0 inherited from the previous entry must be removed.
        assert!(stale.get("contextWindow").is_none());
        assert!(stale.get("maxTokens").is_none());
        let kept = arr.iter().find(|m| m["id"] == "kept-positive").unwrap();
        // Positive inherited values survive an unset config.
        assert_eq!(kept["contextWindow"], 200000);
        assert_eq!(kept["maxTokens"], 8192);
        let explicit_zero = arr.iter().find(|m| m["id"] == "explicit-zero").unwrap();
        assert!(explicit_zero.get("contextWindow").is_none());
        assert!(explicit_zero.get("maxTokens").is_none());
        let explicit_positive = arr
            .iter()
            .find(|m| m["id"] == "explicit-positive")
            .unwrap();
        assert_eq!(explicit_positive["contextWindow"], 1048576);
        assert_eq!(explicit_positive["maxTokens"], 131072);
    }

    #[test]
    fn pi_builtin_provider_overrides_url_only_omits_models_key() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-moonshot-5555".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k3".into()),
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let entry = &models["providers"]["moonshotai-cn"];
        assert_eq!(entry["baseUrl"], "https://api.moonshot.cn/v1");
        assert_eq!(entry["api"], "openai-completions");
        assert!(entry.get("models").is_none());

        let auth: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth["moonshotai-cn"]["key"], "sk-moonshot-5555");
    }

    #[test]
    fn pi_exclusive_provider_clears_stale_providers_in_models_and_auth() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://old.test","apiKey":"stale-key","api":"openai-completions"},"also-stale":{"baseUrl":"https://out.test"}}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"stale-key"}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        // Case-insensitive "true" per contract.
        provider_options.insert("piExclusiveProvider".into(), "TRUE".into());
        let payload = SecretPayload {
            api_key: Some("sk-moon-excl-7777".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };

        PiProvider.apply_to_default(&home, &payload).unwrap();

        let models: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        let providers = models["providers"].as_object().unwrap();
        assert_eq!(providers.len(), 1);
        assert!(providers.contains_key("moonshotai-cn"));
        assert!(providers.get("zai-coding-cn").is_none());
        assert!(providers.get("also-stale").is_none());

        let auth: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        let auth_obj = auth.as_object().unwrap();
        assert_eq!(auth_obj.len(), 1);
        assert_eq!(auth["moonshotai-cn"]["key"], "sk-moon-excl-7777");
    }

    #[test]
    fn pi_exclusive_provider_unset_or_false_keeps_merge_behavior() {
        // Unset: previous providers must survive alongside the new one.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"existing":{"baseUrl":"https://keep.test"}}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"existing":{"type":"api_key","key":"old"}}"#,
        )
        .unwrap();
        let payload = SecretPayload {
            api_key: Some("sk-anth-pi-9000".into()),
            base_url: Some("https://anthropic-relay.example.com".into()),
            model: Some("claude-sonnet-4".into()),
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(models["providers"]["existing"]["baseUrl"], "https://keep.test");
        assert!(models["providers"]["anthropic"].is_object());
        let auth: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth["existing"]["key"], "old");
        assert_eq!(auth["anthropic"]["key"], "sk-anth-pi-9000");

        // Explicit "false": identical merge behavior.
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let agent_dir2 = home2.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir2).unwrap();
        fs::write(
            agent_dir2.join("auth.json"),
            r#"{"existing":{"type":"api_key","key":"old"}}"#,
        )
        .unwrap();
        let mut provider_options = HashMap::new();
        provider_options.insert("piExclusiveProvider".into(), "false".into());
        let payload2 = SecretPayload {
            api_key: Some("sk-anth-pi-9001".into()),
            base_url: Some("https://anthropic-relay.example.com".into()),
            model: Some("claude-sonnet-4".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home2, &payload2).unwrap();
        let auth2: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir2.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth2.as_object().unwrap().len(), 2);
        assert_eq!(auth2["existing"]["key"], "old");
        assert_eq!(auth2["anthropic"]["key"], "sk-anth-pi-9001");
    }

    #[test]
    fn pi_subagent_model_strips_prefix_and_preserves_user_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"theme":"dark","compaction":{"keepSystemPrompt":true},"defaultProjectTrust":"all","modelThinkingLevels":{"glm-5.4":"high"},"subagents":{"defaultModel":"old-model","defaultProvider":"zai-coding-cn","defaultThinking":"low","agentOverrides":{"explore":{"model":"keep"}}}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("piSubagentModel".into(), "zhipu/glm-5.3-flash".into());
        let payload = SecretPayload {
            api_key: Some("sk-zai-sub-8000".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();

        let settings: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let sub = &settings["subagents"];
        assert_eq!(sub["defaultModel"], "glm-5.3-flash");
        assert!(sub.get("defaultProvider").is_none());
        // User-owned keys must survive untouched.
        assert_eq!(sub["defaultThinking"], "low");
        assert_eq!(sub["agentOverrides"]["explore"]["model"], "keep");
        assert_eq!(settings["compaction"]["keepSystemPrompt"], true);
        assert_eq!(settings["defaultProjectTrust"], "all");
        assert_eq!(settings["modelThinkingLevels"]["glm-5.4"], "high");
        assert_eq!(settings["defaultProvider"], "zai-coding-cn");
        assert_eq!(settings["defaultModel"], "glm-5.4");

        // Generic fallback key `subagentModel` (bare id, no prefix to strip).
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let mut generic = HashMap::new();
        generic.insert("subagentModel".into(), "deepseek-chat".into());
        let payload2 = SecretPayload {
            api_key: Some("sk-deepseek-sub-8001".into()),
            base_url: Some("https://api.deepseek.com".into()),
            model: Some("deepseek-reasoner".into()),
            provider_options: generic,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home2, &payload2).unwrap();
        let settings2: Value = serde_json::from_str(
            &fs::read_to_string(home2.join(".pi/agent/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings2["subagents"]["defaultModel"], "deepseek-chat");
        assert!(settings2["subagents"].get("defaultProvider").is_none());
    }

    #[test]
    fn pi_subagent_model_clear_removes_defaults_and_keeps_other_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"subagents":{"defaultModel":"glm-5.3-flash","defaultProvider":"zai-coding-cn","agentOverrides":{"plan":{"model":"x"}},"defaultThinking":"high"}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("subagentModelClear".into(), "true".into());
        let payload = SecretPayload {
            api_key: Some("sk-clear-pi-8002".into()),
            base_url: Some("https://api.moonshot.cn/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();

        let settings: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        let sub = &settings["subagents"];
        assert!(sub.get("defaultModel").is_none());
        assert!(sub.get("defaultProvider").is_none());
        assert_eq!(sub["agentOverrides"]["plan"]["model"], "x");
        assert_eq!(sub["defaultThinking"], "high");
        // Top-level defaults still follow the payload provider.
        assert_eq!(settings["defaultProvider"], "moonshotai-cn");
        assert_eq!(settings["defaultModel"], "kimi-k3");
    }

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    fn assert_untouched(before: &(Vec<u8>, Option<std::time::SystemTime>), path: &Path) {
        let after = file_stamp(path);
        assert_eq!(before.0, after.0, "{} content must be byte-identical", path.display());
        assert_eq!(before.1, after.1, "{} mtime must be unchanged", path.display());
    }

    #[test]
    fn pi_runtime_settings_only_writes_keys_and_never_touches_auth_or_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(agent_dir.join("auth.json"), r#"{"zai-coding-cn":{"key":"sk-secret-0001"}}"#).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://keep.test"}}}"#,
        )
        .unwrap();
        let auth_before = file_stamp(&agent_dir.join("auth.json"));
        let models_before = file_stamp(&agent_dir.join("models.json"));

        let settings = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([
                ("glm-5.4".to_string(), "high".to_string()),
                ("zai/glm-5.3".to_string(), "low".to_string()),
            ]),
            subagent_model: Some("zhipu/glm-5.3-flash".into()),
            subagent_thinking_level: Some("low".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            auto_compact_keep_recent_tokens: Some(20_000),
            model_compact_overrides: HashMap::new(),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::from([
                ("glm-5.4".to_string(), 1_048_576),
                ("glm-5.3-flash".to_string(), 128_000),
            ]),
            ..Default::default()
        };

        let touched = PiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![agent_dir.join("settings.json")]);

        let settings_val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings_val["defaultModel"], "glm-5.4");
        assert_eq!(settings_val["defaultThinkingLevel"], "high");
        assert_eq!(settings_val["modelThinkingLevels"]["zai-coding-cn/glm-5.4"], "high");
        assert_eq!(settings_val["modelThinkingLevels"]["zai/glm-5.3"], "low");
        let sub = &settings_val["subagents"];
        assert_eq!(sub["defaultModel"], "glm-5.3-flash");
        assert!(sub.get("defaultProvider").is_none());
        assert_eq!(sub["defaultThinking"], "low");
        assert_eq!(sub["agentOverrides"]["scout"]["thinking"], "low");
        assert_eq!(sub["agentOverrides"]["researcher"]["thinking"], "low");
        let comp = &settings_val["compaction"];
        assert_eq!(comp["enabled"], true);
        assert_eq!(comp["keepRecentTokens"], 20_000);
        // glm-5.4 window 1048576 - trigger 600000 = 448576; the small-window
        // model (128000 <= 448576) forces the global reserve to Pi's floor and
        // per-model overrides carry the derived reserves.
        assert_eq!(comp["reserveTokens"], 16_384);
        assert_eq!(comp["modelOverrides"]["zai-coding-cn/glm-5.4"]["reserveTokens"], 448_576);
        assert!(comp["modelOverrides"]
            .as_object()
            .unwrap()
            .keys()
            .all(|k| k != "zai-coding-cn/glm-5.3-flash"));

        // AT2 red line: auth.json / models.json untouched byte-for-byte + mtime.
        assert_untouched(&auth_before, &agent_dir.join("auth.json"));
        assert_untouched(&models_before, &agent_dir.join("models.json"));
    }

    #[test]
    fn pi_runtime_settings_single_window_writes_reserve_and_clears_on_none() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProjectTrust":"all","packages":["p1"],"defaultTools":{"keep":true},"extensionChangelogVersions":{"x":"1"},"defaultThinkingLevel":"stale","modelThinkingLevels":{"stale":"low"},"subagents":{"defaultModel":"stale","defaultProvider":"old","defaultThinking":"high","agentOverrides":{"scout":{"thinking":"high"},"plan":{"model":"keep"}}},"compaction":{"reserveTokens":999999,"modelOverrides":{"stale":{"reserveTokens":1}},"keepSystemPrompt":true}}"#,
        )
        .unwrap();

        // Trigger with a single window: reserve = window - trigger.
        let settings = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            auto_compact_trigger_tokens: Some(600_000),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::from([("glm-5.4".to_string(), 1_048_576)]),
            ..Default::default()
        };
        PiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        // Unknown window (default 1M) - trigger = 400000 for the global reserve
        // here: glm-5.4 IS in model_windows so reserve = 1048576-600000 = 448576.
        assert_eq!(val["compaction"]["reserveTokens"], 448_576);
        assert!(val["compaction"].get("modelOverrides").is_none());

        // D3 (S6): manual per-model values are TRIGGER tokens; with no known
        // window for glm-5.3 the 1M default applies, so reserve =
        // 1_000_000 - 120_000 = 880_000 (never written verbatim).
        let with_overrides = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: Some(600_000),
            model_compact_overrides: HashMap::from([("glm-5.3".to_string(), 120_000)]),
            ..Default::default()
        };
        PiProvider
            .apply_runtime_settings_only(&home, &with_overrides, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["compaction"]["reserveTokens"], 16_384);
        assert_eq!(
            val["compaction"]["modelOverrides"]["zai-coding-cn/glm-5.3"]["reserveTokens"],
            880_000
        );

        // All-clear settings remove the managed keys but preserve user blocks.
        let cleared = ProfileRuntimeSettings::default();
        assert!(cleared.is_empty());
        PiProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert!(val.get("defaultThinkingLevel").is_none());
        assert!(val.get("modelThinkingLevels").is_none());
        let sub = &val["subagents"];
        assert!(sub.get("defaultModel").is_none());
        assert!(sub.get("defaultProvider").is_none());
        assert!(sub.get("defaultThinking").is_none());
        assert!(sub["agentOverrides"]["scout"].get("thinking").is_none());
        assert_eq!(sub["agentOverrides"]["plan"]["model"], "keep");
        let comp = &val["compaction"];
        assert!(comp.get("reserveTokens").is_none());
        assert!(comp.get("modelOverrides").is_none());
        assert_eq!(comp["keepSystemPrompt"], true);
        // User-owned top-level blocks must survive untouched.
        assert_eq!(val["defaultProjectTrust"], "all");
        assert_eq!(val["packages"], serde_json::json!(["p1"]));
        assert_eq!(val["defaultTools"]["keep"], true);
        assert_eq!(val["extensionChangelogVersions"]["x"], "1");

        // No default_model anywhere: fresh home stays file-free (no auth.json).
        let fresh = tempdir().unwrap();
        let auth_path = fresh.path().join("home").join(".pi").join("agent").join("auth.json");
        PiProvider
            .apply_runtime_settings_only(
                &fresh.path().join("home"),
                &ProfileRuntimeSettings {
                    default_thinking_level: Some("low".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        assert!(!auth_path.exists());
        assert!(!fresh.path().join("home").join(".pi").join("agent").join("auth.json").exists());
    }

    // D3 (S6) red line 5：面板无表态（autoCompactEnabled=None）时，用户手设的
    // `compaction.enabled: false` 必须原样保留（true/缺省同样不动），
    // 非托管兄弟键保留；只有面板显式 Some(bool) 才覆盖。
    #[test]
    fn pi_runtime_settings_none_preserves_manual_compaction_enabled_false() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // ① 用户手设的 false 保留；Pi 自有键 keepSystemPrompt 也保留。
        fs::write(
            &path,
            r#"{"compaction":{"enabled":false,"keepSystemPrompt":true},"defaultProjectTrust":"keep"}"#,
        )
        .unwrap();
        assert!(apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings::default(),
            &ctx
        )
        .unwrap());
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["compaction"]["enabled"], false);
        assert_eq!(val["compaction"]["keepSystemPrompt"], true);
        assert_eq!(val["defaultProjectTrust"], "keep");

        // ② 只有 enabled:false 的 compaction 也原样保留（绝不整键移除）。
        fs::write(&path, r#"{"compaction":{"enabled":false}}"#).unwrap();
        assert!(apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings::default(),
            &ctx
        )
        .unwrap());
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["compaction"]["enabled"], false);

        // ③ 原值 true 不动。
        fs::write(&path, r#"{"compaction":{"enabled":true}}"#).unwrap();
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings::default(),
            &ctx,
        )
        .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["compaction"]["enabled"], true);

        // ④ 面板显式 Some(false) 仍写 enabled=false（面板表态优先）。
        fs::write(&path, r#"{"compaction":{"enabled":true}}"#).unwrap();
        let explicit_off = ProfileRuntimeSettings {
            auto_compact_enabled: Some(false),
            ..Default::default()
        };
        apply_runtime_settings_to_settings_path(&path, &explicit_off, &ctx).unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["compaction"]["enabled"], false);

        // ⑤ 面板显式 Some(true) 可重新打开用户手设的 false。
        let explicit_on = ProfileRuntimeSettings {
            auto_compact_enabled: Some(true),
            ..Default::default()
        };
        apply_runtime_settings_to_settings_path(&path, &explicit_on, &ctx).unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["compaction"]["enabled"], true);
    }

    #[test]
    fn pi_runtime_settings_isolated_dir_gets_same_channel() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-rt");
        let settings = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            subagent_model: Some("glm-5.3-flash".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        PiProvider
            .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(inst_dir.join("agent").join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["defaultModel"], "glm-5.4");
        assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash");
        assert!(!inst_dir.join("agent").join("auth.json").exists());
        assert!(!inst_dir.join("agent").join("models.json").exists());
    }

    #[test]
    fn pi_runtime_settings_enabled_models_syncs_models_json_in_place() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"key":"sk-secret-keep"}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://keep.test","apiKey":"sk-keep-123456","api":"anthropic-messages","models":[{"id":"glm-5.4","name":"GLM 5.4","reasoning":true,"input":["text","image"],"maxTokens":131072,"compat":{"envFlags":["keep-me"]}},{"id":"glm-5.3","name":"GLM 5.3","reasoning":false}]}}}"#,
        )
        .unwrap();
        let auth_before = file_stamp(&agent_dir.join("auth.json"));

        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        // Only enabled_models is set: the settings.json channel stays a no-op
        // (no file, nothing to clear), so models.json is the only touch.
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "glm-5.4".into(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
                RuntimeModelOption {
                    id: "glm-new".into(),
                    name: Some("GLM New".into()),
                    context_window: Some(200_000),
                    reasoning_levels: None,
                },
                RuntimeModelOption {
                    id: "glm-zero".into(),
                    name: Some("GLM Zero".into()),
                    context_window: Some(0),
                    reasoning_levels: None,
                },
            ]),
            ..Default::default()
        };
        let touched = PiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![agent_dir.join("models.json")]);

        let val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        let provider = &val["providers"]["zai-coding-cn"];
        // Auth siblings stay untouched: apiKey / baseUrl / api survive.
        assert_eq!(provider["apiKey"], "sk-keep-123456");
        assert_eq!(provider["baseUrl"], "https://keep.test");
        assert_eq!(provider["api"], "anthropic-messages");
        let models = provider["models"].as_array().unwrap();
        assert_eq!(models.len(), 3);
        // Order follows the snapshot: glm-5.4 first, glm-new second.
        assert_eq!(models[0]["id"], "glm-5.4");
        // Existing id keeps its FULL original entry (compat / input /
        // maxTokens / reasoning all survive verbatim).
        assert_eq!(models[0]["name"], "GLM 5.4");
        assert_eq!(models[0]["input"], serde_json::json!(["text", "image"]));
        assert_eq!(models[0]["maxTokens"], 131_072);
        assert_eq!(models[0]["compat"]["envFlags"], serde_json::json!(["keep-me"]));
        assert_eq!(models[0]["reasoning"], true);
        // New id gets the canonical entry.
        assert_eq!(models[1]["id"], "glm-new");
        assert_eq!(models[1]["name"], "GLM New");
        assert_eq!(models[1]["reasoning"], true);
        assert_eq!(models[1]["input"], serde_json::json!(["text"]));
        assert_eq!(models[1]["contextWindow"], 200_000);
        // A 0 context window never reaches models.json.
        assert_eq!(models[2]["id"], "glm-zero");
        assert!(models[2].get("contextWindow").is_none());
        // glm-5.3 is gone from the snapshot.
        assert!(provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["id"] != "glm-5.3"));
        // AT2 red line: auth.json is byte- and mtime-identical.
        assert_untouched(&auth_before, &agent_dir.join("auth.json"));

        // Idempotent re-apply: identical snapshot writes nothing.
        let models_before = file_stamp(&agent_dir.join("models.json"));
        let touched = PiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert!(touched.is_empty());
        assert_untouched(&models_before, &agent_dir.join("models.json"));

        // Strict gate: no models.json → nothing is created.
        let fresh = tempdir().unwrap();
        let fresh_agent = fresh.path().join("home").join(".pi").join("agent");
        fs::create_dir_all(&fresh_agent).unwrap();
        let touched = PiProvider
            .apply_runtime_settings_only(&fresh.path().join("home"), &settings, &ctx)
            .unwrap();
        assert!(touched.is_empty());
        assert!(!fresh_agent.join("models.json").exists());

        // Strict gate: providers[provider_id] missing → no create, no write.
        fs::write(
            fresh_agent.join("models.json"),
            r#"{"providers":{"other-provider":{"apiKey":"sk-other"}}}"#,
        )
        .unwrap();
        let models_before = file_stamp(&fresh_agent.join("models.json"));
        let touched = PiProvider
            .apply_runtime_settings_only(&fresh.path().join("home"), &settings, &ctx)
            .unwrap();
        assert!(touched.is_empty());
        assert_untouched(&models_before, &fresh_agent.join("models.json"));

        // Strict gate: official OAuth profile (not third-party) → untouched.
        let ctx_official = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let models_before = file_stamp(&agent_dir.join("models.json"));
        let touched = PiProvider
            .apply_runtime_settings_only(&home, &settings, &ctx_official)
            .unwrap();
        assert!(touched.is_empty());
        assert_untouched(&models_before, &agent_dir.join("models.json"));
    }

    /// I-071 (AT1 ①, C038 R1a): global-channel ctx (`is_third_party_api =
    /// false`, `provider_id = None` — the only shape the gate opens) three
    /// states on `settings.json["enabledModels"]`: a 5-entry multi-vendor
    /// list with one duplicate writes exactly the order-preserving deduped
    /// array; `None` preserves the written key; a list that filters to empty
    /// (blank ids / `Some(vec![])`) removes the key — an empty array is never
    /// written; bare ids stay bare while qualified ids stay verbatim in the
    /// provider-less global ctx; any single-card ctx (official or
    /// third-party, both bind a provider id) never touches the shared key.
    #[test]
    fn pi_global_runtime_settings_enabled_models_write_clear_none_preserve() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(&path, r#"{"defaultProjectTrust":"keep"}"#).unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let om = |id: &str| RuntimeModelOption {
            id: id.to_string(),
            ..Default::default()
        };
        let expected = serde_json::json!([
            "zai-coding-cn/glm-5.4",
            "kimi-coding/kimi-k3",
            "deepseek/deepseek-chat",
            "kimi-coding/kimi-k2",
        ]);

        // ① 5 entries (1 duplicate) → exact order-preserving dedup write.
        let write_five = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                om("zai-coding-cn/glm-5.4"),
                om("kimi-coding/kimi-k3"),
                om("deepseek/deepseek-chat"),
                om("zai-coding-cn/glm-5.4"),
                om("kimi-coding/kimi-k2"),
            ]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &write_five, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["enabledModels"], expected);
        assert_eq!(val["defaultProjectTrust"], "keep");

        // ② `None` leaves the written key untouched.
        assert!(apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings::default(),
            &ctx
        )
        .unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["enabledModels"], expected);

        // ③ Blank ids filter to empty → key removed; the same holds for
        // `Some(vec![])` even though the key is already absent (no empty
        // array is ever written).
        let blanks = ProfileRuntimeSettings {
            enabled_models: Some(vec![om(""), om("   ")]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &blanks, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none());
        let empty = ProfileRuntimeSettings {
            enabled_models: Some(Vec::new()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &empty, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none());
        assert_eq!(val["defaultProjectTrust"], "keep");

        // ④ Provider-less global ctx: bare ids stay bare, qualified ids stay
        // verbatim; order follows the snapshot.
        let mixed = ProfileRuntimeSettings {
            enabled_models: Some(vec![om("glm-5.3"), om("zai-coding-cn/glm-5.4")]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &mixed, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            val["enabledModels"],
            serde_json::json!(["glm-5.3", "zai-coding-cn/glm-5.4"])
        );

        // ⑤ C038 R1a gate: single-card contexts bind a provider id and never
        // touch the shared key — official (false, Some) and third-party
        // (true, Some) both stay silent (stage-028 models.json channel owns
        // the per-card enabled list).
        fs::write(&path, r#"{"defaultProjectTrust":"keep"}"#).unwrap();
        for (is_third_party, label) in [(false, "official"), (true, "third-party")] {
            let card_ctx = RuntimeApplyContext {
                is_third_party_api: is_third_party,
                provider_id: Some("zai-coding-cn".into()),
                model_windows: HashMap::new(),
                ..Default::default()
            };
            assert!(
                apply_runtime_settings_to_settings_path(&path, &write_five, &card_ctx).unwrap(),
                "{label} card must keep rewriting the untouched file"
            );
            let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert!(val.get("enabledModels").is_none(), "{label} card leaked enabledModels");
            assert_eq!(val["defaultProjectTrust"], "keep");
        }
    }

    #[test]
    fn pi_runtime_settings_isolated_dir_syncs_enabled_models_json() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-enabled");
        let agent_dir = inst_dir.join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"apiKey":"sk-iso-keep","models":[{"id":"glm-old","name":"Old"}]}}}"#,
        )
        .unwrap();
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-5.4".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        PiProvider
            .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        let provider = &val["providers"]["zai-coding-cn"];
        assert_eq!(provider["apiKey"], "sk-iso-keep");
        let models = provider["models"].as_array().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "glm-5.4");
        assert_eq!(models[0]["name"], "glm-5.4");
        assert_eq!(models[0]["reasoning"], true);
        assert!(!agent_dir.join("auth.json").exists());
    }

    // ==================== I-064：零写 models.json 与多厂商共存 ====================

    /// 门禁扩为 `provider_is_builtin` 后：全部原生内置 id（含 6 个
    /// 单协议厂商）在 `piNativeBuiltin=true` + 默认端点 + 无显式模型时，
    /// models.json 绝不写入该厂商节点（零写不变式，含已有 keepme 节点
    /// 原样保留）。
    #[test]
    fn pi_native_builtin_skip_gate_zero_writes_for_all_native_ids() {
        let cases: Vec<(&str, &str)> = vec![
            ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
            ("zai", "https://api.z.ai/api/coding/paas/v4"),
            ("deepseek", "https://api.deepseek.com"),
            ("moonshotai", "https://api.moonshot.ai/v1"),
            ("moonshotai-cn", "https://api.moonshot.cn/v1"),
            ("kimi-coding", "https://api.kimi.com/coding/v1"),
            ("opencode", "https://opencode.ai/zen/v1"),
            ("opencode-go", "https://opencode.ai/zen/go/v1"),
        ];
        for (pid, base_url) in cases {
            let tmp = tempdir().unwrap();
            let home = tmp.path().join("home");
            let agent_dir = home.join(".pi").join("agent");
            fs::create_dir_all(&agent_dir).unwrap();
            fs::write(
                agent_dir.join("models.json"),
                r#"{"providers":{"keepme":{"baseUrl":"https://keep.test"}}}"#,
            )
            .unwrap();
            let mut provider_options = HashMap::new();
            provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            let payload = SecretPayload {
                api_key: Some(format!("sk-s048-{pid}")),
                base_url: Some(base_url.to_string()),
                model: Some("glm-5.3-flash".into()),
                provider_options,
                ..Default::default()
            };
            PiProvider.apply_to_default(&home, &payload).unwrap();
            let models: Value = serde_json::from_str(
                &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
            )
            .unwrap();
            assert!(
                models["providers"].get(pid).is_none(),
                "native builtin {pid} must never gain a models.json node"
            );
            assert_eq!(models["providers"]["keepme"]["baseUrl"], "https://keep.test");
            let auth: Value = serde_json::from_str(
                &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(auth[pid]["key"], format!("sk-s048-{pid}"));
        }
    }

    /// I-072 (AT1 ③, C037 R1): the native-builtin zero-write gate
    /// self-heals a stale `models.json.providers[pid]` node left by an older
    /// non-zero-write run — zai-coding-cn / kimi-coding / deepseek all clear
    /// exactly their own node via the coexist channel while other vendors'
    /// nodes survive; a clean dir never gains a models.json.
    #[test]
    fn pi_native_builtin_zero_write_gate_self_heals_stale_provider_nodes() {
        let cases: Vec<(&str, &str)> = vec![
            ("zai-coding-cn", "https://open.bigmodel.cn/api/coding/paas/v4"),
            ("kimi-coding", "https://api.kimi.com/coding/v1"),
            ("deepseek", "https://api.deepseek.com"),
        ];
        for (pid, base_url) in cases {
            let tmp = tempdir().unwrap();
            let dir = tmp.path().join("agent");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("models.json"),
                format!(
                    r#"{{"providers":{{"{pid}":{{"baseUrl":"https://stale.example.com","apiKey":"sk-stale","api":"openai-completions","models":[{{"id":"stale-model"}}]}},"keepme":{{"baseUrl":"https://keep.test"}}}}}}"#
                ),
            )
            .unwrap();
            let mut provider_options = HashMap::new();
            provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            let payload = SecretPayload {
                api_key: Some(format!("sk-s052-{pid}")),
                base_url: Some(base_url.to_string()),
                model: Some("glm-5.3-flash".into()),
                provider_options,
                ..Default::default()
            };
            apply_pi_provider_coexist_in(&dir, &payload).unwrap();
            let models: Value = serde_json::from_str(
                &fs::read_to_string(dir.join("models.json")).unwrap(),
            )
            .unwrap();
            assert!(
                models["providers"].get(pid).is_none(),
                "stale node for {pid} must self-heal away"
            );
            assert_eq!(
                models["providers"]["keepme"]["baseUrl"],
                "https://keep.test",
                "other vendors must survive for {pid}"
            );
            assert_eq!(models["providers"].as_object().unwrap().len(), 1);
            // The coexist channel still attaches the key in auth.json.
            let auth: Value =
                serde_json::from_str(&fs::read_to_string(dir.join("auth.json")).unwrap())
                    .unwrap();
            assert_eq!(auth[pid]["key"], format!("sk-s052-{pid}"));
        }

        // Clean dir: the zero-write invariant holds — no models.json is
        // created, auth.json still carries the key.
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("agent");
        fs::create_dir_all(&dir).unwrap();
        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        provider_options.insert("piProviderId".to_string(), "zai-coding-cn".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-s052-clean".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.3-flash".into()),
            provider_options,
            ..Default::default()
        };
        apply_pi_provider_coexist_in(&dir, &payload).unwrap();
        assert!(
            !dir.join("models.json").exists(),
            "clean dir must stay zero-create for models.json"
        );
        assert!(dir.join("auth.json").exists());
    }

    /// opencode / opencode-go 多端点白名单：精确等值（归一化 trim/小写/去尾
    /// 斜杠），非前缀包含 —— `/zen/go` 绝不误配 `/zen/goofy`；opencode 不吃
    /// opencode-go 的端点，反之亦然。
    #[test]
    fn pi_builtin_default_base_url_opencode_multi_url_whitelist() {
        for url in [
            "https://opencode.ai/zen/go",
            "https://opencode.ai/zen/go/v1",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/zen/go/",
            "HTTPS://OPENCODE.AI/ZEN/GO/V1",
        ] {
            assert!(
                is_builtin_default_base_url("opencode-go", Some(url)),
                "opencode-go should accept {url}"
            );
        }
        for url in [
            "https://opencode.ai/zen",
            "https://opencode.ai/zen/v1",
            "https://opencode.ai/inference",
            "https://opencode.ai/zen/",
        ] {
            assert!(
                is_builtin_default_base_url("opencode", Some(url)),
                "opencode should accept {url}"
            );
        }
        // 反例：非白名单端点、前缀近似、跨厂商端点。
        assert!(!is_builtin_default_base_url("opencode-go", Some("https://opencode.ai/zen/goofy")));
        assert!(!is_builtin_default_base_url("opencode-go", Some("https://opencode.ai/zen")));
        assert!(!is_builtin_default_base_url("opencode", Some("https://opencode.ai/zen/go")));
        assert!(!is_builtin_default_base_url("opencode", Some("https://relay.example.com/zen")));
        assert!(!is_builtin_default_base_url("kimi-coding", Some("https://relay.example.com")));
        // 缺省（None）仍视为默认端点。
        assert!(is_builtin_default_base_url("opencode-go", None));
    }

    /// 非默认端点（如 kimi-coding 配 `https://api.kimi.ai/coding/v1`）：
    /// 不满足门禁 → 走内置分支，节点仅含 `{baseUrl, apiKey, api}`（及可选
    /// name）且删除 `models` 键（含清掉旧残留数组）。
    #[test]
    fn pi_native_builtin_custom_endpoint_writes_override_node_without_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"kimi-coding":{"baseUrl":"https://old","apiKey":"old","api":"openai-completions","models":[{"id":"stale-model"}]}}}"#,
        )
        .unwrap();
        let mut provider_options = HashMap::new();
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-kimi-relay-9001".into()),
            base_url: Some("https://api.kimi.ai/coding/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let models: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        let entry = &models["providers"]["kimi-coding"];
        assert_eq!(entry["baseUrl"], "https://api.kimi.ai/coding/v1");
        assert_eq!(entry["apiKey"], "sk-kimi-relay-9001");
        assert_eq!(entry["api"], "openai-completions");
        assert!(entry.get("models").is_none(), "旧残留 models 数组必须清掉");
    }

    /// `read_pi_auth_providers` / `read_pi_auth_provider_keys`：多键并存、
    /// oauth 与 `!command` 形态 → None、缺文件/坏 JSON/非对象 → 空。
    #[test]
    fn read_pi_auth_providers_and_keys_parse_shapes() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        // 缺文件。
        assert!(read_pi_auth_providers(&home).is_empty());
        assert!(read_pi_auth_provider_keys(&home).is_empty());

        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{
                "zai-coding-cn": {"type":"api_key","key":"sk-zai-live-1"},
                "kimi-coding": {"type":"oauth","access":"at","refresh":"rt","expires":123},
                "deepseek": {"type":"api_key","key":"!command pickup"},
                "opencode-go": {"type":"api_key","key":"  "},
                "broken": "not-an-object"
            }"#,
        )
        .unwrap();
        let providers = read_pi_auth_providers(&home);
        let expected: std::collections::BTreeSet<String> = [
            "zai-coding-cn",
            "kimi-coding",
            "deepseek",
            "opencode-go",
            "broken",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(providers, expected);

        let keys = read_pi_auth_provider_keys(&home);
        assert_eq!(keys.get("zai-coding-cn"), Some(&Some("sk-zai-live-1".to_string())));
        assert_eq!(keys.get("kimi-coding"), Some(&None));
        assert_eq!(keys.get("deepseek"), Some(&None));
        assert_eq!(keys.get("opencode-go"), Some(&None));
        assert_eq!(keys.get("broken"), Some(&None));

        // 坏 JSON → 空。
        fs::write(agent_dir.join("auth.json"), "not json {{{").unwrap();
        assert!(read_pi_auth_providers(&home).is_empty());
        assert!(read_pi_auth_provider_keys(&home).is_empty());
    }

    /// I-164: `read_pi_auth_oauth_providers_in` 只读识别 OAuth 订阅供应商——
    /// 仅 `access`、仅 `refresh`、双齐全均收录（`type` 大小写不敏感）；空/空白
    /// token、`api_key` 条目不混入；缺文件/坏 JSON 安全返回空；结果去重排序
    /// 且绝不透出 token 值。
    #[test]
    fn read_pi_auth_oauth_providers_in_recognizes_oauth_shapes_only() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("agent");
        // 缺文件 → 空。
        assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("auth.json"),
            r#"{
                "openai-codex": {"type":"oauth","access":"acc-token-1"},
                "anthropic": {"type":"OAUTH","refresh":"ref-token-1"},
                "github-copilot": {"type":"OAuth","access":"acc-2","refresh":"ref-2"},
                "empty-access": {"type":"oauth","access":"   ","refresh":""},
                "no-tokens": {"type":"oauth","expires":123},
                "api-vendor": {"type":"api_key","key":"sk-api-1"},
                "oauth-bad-token-type": {"type":"oauth","access":123}
            }"#,
        )
        .unwrap();
        let providers = read_pi_auth_oauth_providers_in(&dir);
        assert_eq!(
            providers,
            vec![
                "anthropic".to_string(),
                "github-copilot".to_string(),
                "openai-codex".to_string()
            ],
            "仅 OAuth 且 access/refresh 至少一个非空才收录，去重排序: {providers:?}"
        );
        // token 值绝不出现在返回值中。
        let joined = providers.join(",");
        assert!(!joined.contains("acc-token-1") && !joined.contains("ref-token-1"));

        // 坏 JSON → 空。
        fs::write(dir.join("auth.json"), "not json {{{").unwrap();
        assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());

        // 非对象根 → 空。
        fs::write(dir.join("auth.json"), r#"["openai-codex"]"#).unwrap();
        assert!(read_pi_auth_oauth_providers_in(&dir).is_empty());
    }

    /// `apply_pi_provider_coexist`：合并不清旧厂商；stage-049 红线 ——
    /// settings.json 绝不创建也绝不修改（字节级 + mtime），老默认模型纹丝不动。
    #[test]
    fn apply_pi_provider_coexist_merges_and_never_overwrites_default_provider() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-old-zai"},"extra-key":true}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-5.4","theme":"dark"}"#,
        )
        .unwrap();
        let settings_before =
            (fs::read(agent_dir.join("settings.json")).unwrap(), {
                fs::metadata(agent_dir.join("settings.json"))
                    .unwrap()
                    .modified()
                    .unwrap()
            });

        // 即使 payload 带 piExclusiveProvider=true，共存通道也强制视为 false。
        let mut provider_options = HashMap::new();
        provider_options.insert("piProviderId".to_string(), "kimi-coding".to_string());
        provider_options.insert("piNativeBuiltin".to_string(), "true".to_string());
        provider_options.insert("piExclusiveProvider".to_string(), "true".to_string());
        let payload = SecretPayload {
            api_key: Some("sk-kimi-live-2".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options,
            ..Default::default()
        };
        apply_pi_provider_coexist(&home, &payload).unwrap();

        let auth: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth["zai-coding-cn"]["key"], "sk-old-zai");
        assert_eq!(auth["kimi-coding"]["key"], "sk-kimi-live-2");
        assert_eq!(auth["extra-key"], true, "未知字段原样保留");

        // settings.json 字节与 mtime 完全不动。
        let settings_after =
            (fs::read(agent_dir.join("settings.json")).unwrap(), {
                fs::metadata(agent_dir.join("settings.json"))
                    .unwrap()
                    .modified()
                    .unwrap()
            });
        assert_eq!(settings_before.0, settings_after.0);
        assert_eq!(settings_before.1, settings_after.1);

        // 原生内置 + 默认端点 → models.json 零写入（文件保持不存在）。
        assert!(!agent_dir.join("models.json").exists());

        // Stage-049 红线：缺 settings.json 的干净 home 也绝不创建该文件
        // （新建/接入新供应商时老默认模型纹丝不动，全局默认走面板
        // pi-family-runtime-settings.json 通道）。
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let mut opts2 = HashMap::new();
        opts2.insert("piProviderId".to_string(), "deepseek".to_string());
        let payload2 = SecretPayload {
            api_key: Some("sk-deepseek-live-3".into()),
            base_url: Some("https://api.deepseek.com".into()),
            model: Some("deepseek-chat".into()),
            provider_options: opts2,
            ..Default::default()
        };
        apply_pi_provider_coexist(&home2, &payload2).unwrap();
        assert!(
            !home2.join(".pi/agent/settings.json").exists(),
            "coexist 通道绝不创建 settings.json"
        );
        let auth2: Value = serde_json::from_str(
            &fs::read_to_string(home2.join(".pi/agent/auth.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(auth2["deepseek"]["key"], "sk-deepseek-live-3");

        // Stage-049 红线：已有（含空串 defaultProvider）settings.json 字节
        // 与 mtime 完全不动 —— 即便内容是空串默认也不覆写。
        fs::create_dir_all(home2.join(".pi/agent")).unwrap();
        fs::write(
            home2.join(".pi/agent/settings.json"),
            r#"{"defaultProvider":""}"#,
        )
        .unwrap();
        let settings_before = (
            fs::read(home2.join(".pi/agent/settings.json")).unwrap(),
            fs::metadata(home2.join(".pi/agent/settings.json"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        apply_pi_provider_coexist(&home2, &payload2).unwrap();
        let settings_after = (
            fs::read(home2.join(".pi/agent/settings.json")).unwrap(),
            fs::metadata(home2.join(".pi/agent/settings.json"))
                .unwrap()
                .modified()
                .unwrap(),
        );
        assert_eq!(settings_before.0, settings_after.0);
        assert_eq!(settings_before.1, settings_after.1);
    }

    /// Stage-049：`pi_family_dir` 物理隔离 + `_in` 版本在 OMP 目录下的
    /// 对称行为 —— Pi 写入绝不串写 `.omp/agent`，反之亦然；OMP 的
    /// apply/remove 同样严守 settings.json 红线。
    #[test]
    fn pi_family_dir_isolates_pi_and_omp_and_in_variants_symmetric() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        assert_eq!(
            pi_family_dir(&home, AgentKind::Pi),
            home.join(".pi").join("agent")
        );
        assert_eq!(
            pi_family_dir(&home, AgentKind::Omp),
            home.join(".omp").join("agent")
        );

        let payload_pi = SecretPayload {
            api_key: Some("sk-omp-iso-pi-1".into()),
            base_url: Some("https://api.deepseek.com".into()),
            model: Some("deepseek-chat".into()),
            ..Default::default()
        };
        let mut omp_opts = HashMap::new();
        omp_opts.insert("piProviderId".to_string(), "kimi-coding".to_string());
        let payload_omp = SecretPayload {
            api_key: Some("sk-omp-iso-omp-1".into()),
            base_url: Some("https://api.kimi.com/coding/v1".into()),
            model: Some("kimi-k3".into()),
            provider_options: omp_opts,
            ..Default::default()
        };

        let pi_dir = pi_family_dir(&home, AgentKind::Pi);
        let omp_dir = pi_family_dir(&home, AgentKind::Omp);
        apply_pi_provider_coexist_in(&pi_dir, &payload_pi).unwrap();
        apply_pi_provider_coexist_in(&omp_dir, &payload_omp).unwrap();

        // 各自目录写入各自的 provider，物理零串写。
        let pi_auth: Value =
            serde_json::from_str(&fs::read_to_string(pi_dir.join("auth.json")).unwrap()).unwrap();
        let omp_auth: Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(pi_auth["deepseek"]["key"], "sk-omp-iso-pi-1");
        assert!(pi_auth.get("kimi-coding").is_none());
        assert_eq!(omp_auth["kimi-coding"]["key"], "sk-omp-iso-omp-1");
        assert!(omp_auth.get("deepseek").is_none());

        // 两套目录都严守 settings.json 红线：文件绝不创建。
        assert!(!pi_dir.join("settings.json").exists());
        assert!(!omp_dir.join("settings.json").exists());

        // keys 读取同目录隔离。
        let pi_keys = read_pi_auth_provider_keys_in(&pi_dir);
        let omp_keys = read_pi_auth_provider_keys_in(&omp_dir);
        assert_eq!(pi_keys.get("deepseek"), Some(&Some("sk-omp-iso-pi-1".to_string())));
        assert!(pi_keys.get("kimi-coding").is_none());
        assert_eq!(
            omp_keys.get("kimi-coding"),
            Some(&Some("sk-omp-iso-omp-1".to_string()))
        );
        assert!(omp_keys.get("deepseek").is_none());

        // OMP detach：只删目标厂商，他厂与未知字段保留；settings.json 仍不存在。
        fs::write(
            omp_dir.join("auth.json"),
            r#"{"kimi-coding":{"type":"api_key","key":"sk-omp-iso-omp-1"},"zai-coding-cn":{"type":"api_key","key":"sk-keep-zai"},"meta":{"note":"keep"}}"#,
        )
        .unwrap();
        remove_pi_provider_in(&omp_dir, "kimi-coding").unwrap();
        let omp_auth_after: Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
        assert!(omp_auth_after.get("kimi-coding").is_none());
        assert_eq!(omp_auth_after["zai-coding-cn"]["key"], "sk-keep-zai");
        assert_eq!(omp_auth_after["meta"]["note"], "keep");
        assert!(!omp_dir.join("settings.json").exists());
    }

    /// Stage-049：`read_runtime_settings_from_settings_path` 零写入回显 ——
    /// defaultProvider+defaultModel 合并为限定 id、思考档位/子代理/compaction
    /// 沿既有映射、缺失文件 → 全默认且 enabledModels=None；文件字节与 mtime
    /// 完全不动。
    #[test]
    fn read_runtime_settings_from_settings_path_echoes_without_writing() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");

        // 缺失文件 → 全默认。
        let echo = read_runtime_settings_from_settings_path(&path);
        assert!(echo.is_empty());
        assert!(echo.enabled_models.is_none());
        assert!(!path.exists(), "零写入：缺失文件绝不创建");

        fs::write(
            &path,
            r#"{
                "defaultProvider": "zai-coding-cn",
                "defaultModel": "glm-5.4",
                "defaultThinkingLevel": "high",
                "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "low"},
                "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low", "agentOverrides": {"plan": {"model": "keep"}}},
                "compaction": {"enabled": true, "keepRecentTokens": 20000, "reserveTokens": 448576},
                "defaultProjectTrust": "all"
            }"#,
        )
        .unwrap();
        let before = (
            fs::read(&path).unwrap(),
            fs::metadata(&path).unwrap().modified().unwrap(),
        );
        let echo = read_runtime_settings_from_settings_path(&path);
        assert_eq!(echo.default_model.as_deref(), Some("zai-coding-cn/glm-5.4"));
        assert_eq!(echo.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(
            echo.model_thinking_levels.get("zai-coding-cn/glm-5.4"),
            Some(&"low".to_string())
        );
        assert_eq!(echo.subagent_model.as_deref(), Some("glm-5.3-flash"));
        assert_eq!(echo.subagent_thinking_level.as_deref(), Some("low"));
        assert_eq!(echo.auto_compact_enabled, Some(true));
        assert_eq!(echo.auto_compact_keep_recent_tokens, Some(20_000));
        // reserveTokens 是派生值，绝不回填 trigger 槽位。
        assert_eq!(echo.auto_compact_trigger_tokens, None);
        // 回显绝不自动灌入 enabledModels。
        assert!(echo.enabled_models.is_none());
        let after = (
            fs::read(&path).unwrap(),
            fs::metadata(&path).unwrap().modified().unwrap(),
        );
        assert_eq!(before.0, after.0);
        assert_eq!(before.1, after.1);

        // model 已含 `/` → 原样；provider 缺失 → 裸 id 原样。
        fs::write(&path, r#"{"defaultProvider":"p1","defaultModel":"p2/m3"}"#).unwrap();
        let echo = read_runtime_settings_from_settings_path(&path);
        assert_eq!(echo.default_model.as_deref(), Some("p2/m3"));
        fs::write(&path, r#"{"defaultModel":"bare-model"}"#).unwrap();
        let echo = read_runtime_settings_from_settings_path(&path);
        assert_eq!(echo.default_model.as_deref(), Some("bare-model"));

        // 坏 JSON → 全默认。
        fs::write(&path, "not json {{{").unwrap();
        let echo = read_runtime_settings_from_settings_path(&path);
        assert!(echo.is_empty());
        assert!(echo.enabled_models.is_none());
    }

    /// `remove_pi_provider_from_default`：只删目标厂商键，其余厂商与未知
    /// 字段原样保留；settings.json 不动；文件缺失 → Ok(())。
    #[test]
    fn remove_pi_provider_from_default_keeps_other_providers_and_unknown_fields() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        // 文件缺失 → Ok。
        remove_pi_provider_from_default(&home, "zai-coding-cn").unwrap();

        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-gone"},"kimi-coding":{"type":"api_key","key":"sk-keep-kimi"},"meta":{"note":"keep"}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://gone","apiKey":"sk-gone","models":[{"id":"glm-x"}]},"kimi-coding":{"baseUrl":"https://keep","apiKey":"sk-keep-kimi","models":[{"id":"kimi-y"}]},"unknown-node":{"custom":1}},"unknownTop":42}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-x"}"#,
        )
        .unwrap();
        let settings_before = fs::read(agent_dir.join("settings.json")).unwrap();

        remove_pi_provider_from_default(&home, "zai-coding-cn").unwrap();

        let auth: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("auth.json")).unwrap(),
        )
        .unwrap();
        assert!(auth.get("zai-coding-cn").is_none());
        assert_eq!(auth["kimi-coding"]["key"], "sk-keep-kimi");
        assert_eq!(auth["meta"]["note"], "keep");

        let models: Value = serde_json::from_str(
            &fs::read_to_string(agent_dir.join("models.json")).unwrap(),
        )
        .unwrap();
        assert!(models["providers"].get("zai-coding-cn").is_none());
        assert_eq!(models["providers"]["kimi-coding"]["baseUrl"], "https://keep");
        assert_eq!(models["providers"]["unknown-node"]["custom"], 1);
        assert_eq!(models["unknownTop"], 42);

        assert_eq!(fs::read(agent_dir.join("settings.json")).unwrap(), settings_before);
    }

    /// `apply_runtime_settings_to_settings_path`：`default_model` 含 `/` 且
    /// 左右均非空 → 拆分写 `defaultProvider` + `defaultModel`；不带 `/` 或
    /// 有一侧为空 → 行为不变（不动 defaultProvider）。
    #[test]
    fn pi_runtime_settings_default_model_provider_split() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // ① 拆分。
        fs::write(&path, r#"{"defaultProvider":"old","defaultModel":"old-model"}"#).unwrap();
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings {
                default_model: Some("zai-coding-cn/glm-5.3-flash".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "zai-coding-cn");
        assert_eq!(val["defaultModel"], "glm-5.3-flash");

        // ② 不带 / → 不拆分，defaultProvider 不动。
        fs::write(&path, r#"{"defaultProvider":"old","defaultModel":"x"}"#).unwrap();
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings {
                default_model: Some("glm-5.4".into()),
                ..Default::default()
            },
            &ctx,
        )
        .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "old");
        assert_eq!(val["defaultModel"], "glm-5.4");

        // ③ 一侧为空 → 不拆分（原样写入 defaultModel）。
        for broken in ["/glm-5.4", "zai/"] {
            fs::write(&path, r#"{"defaultProvider":"old"}"#).unwrap();
            apply_runtime_settings_to_settings_path(
                &path,
                &ProfileRuntimeSettings {
                    default_model: Some(broken.into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
            let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(val["defaultProvider"], "old", "broken={broken}");
            assert_eq!(val["defaultModel"], broken, "broken={broken}");
        }
    }

    /// I-081：`prune_pi_provider_from_runtime_settings` 纯函数 —— 归属
    /// `<pid>/*` 的 enabled 条目 / 思考档键 / 压缩覆盖键全部剔除，归属的
    /// `default_model` / `subagent_model` 置空；其它厂商条目与裸 id 原样
    /// 保留；重复 prune 幂等（返回 false）。
    #[test]
    fn prune_pi_provider_from_runtime_settings_prunes_owned_and_keeps_others() {
        let mut settings = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: HashMap::from([
                ("zai-coding-cn/glm-5.4".to_string(), "high".to_string()),
                ("kimi-coding/kimi-k3".to_string(), "low".to_string()),
                ("bare-model".to_string(), "medium".to_string()),
            ]),
            subagent_model: Some("zai-coding-cn/glm-5.3-flash".into()),
            subagent_thinking_level: Some("low".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: None,
            auto_compact_keep_recent_tokens: None,
            model_compact_overrides: HashMap::from([
                ("zai-coding-cn/glm-5.4".to_string(), 200_000),
                ("kimi-coding/kimi-k3".to_string(), 256_000),
            ]),
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "zai-coding-cn/glm-5.4".to_string(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "kimi-coding/kimi-k3".to_string(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "bare-model".to_string(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        assert!(prune_pi_provider_from_runtime_settings(&mut settings, "zai-coding-cn"));

        // 归属条目全部清掉。
        let enabled: Vec<String> = settings
            .enabled_models
            .as_ref()
            .unwrap()
            .iter()
            .map(|o| o.id.clone())
            .collect();
        assert_eq!(enabled, vec!["kimi-coding/kimi-k3".to_string(), "bare-model".to_string()]);
        assert!(settings.model_thinking_levels.get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(settings.model_thinking_levels.get("kimi-coding/kimi-k3").map(String::as_str), Some("low"));
        assert_eq!(settings.model_thinking_levels.get("bare-model").map(String::as_str), Some("medium"));
        assert!(settings.model_compact_overrides.get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(settings.model_compact_overrides.get("kimi-coding/kimi-k3"), Some(&256_000));
        // 归属的默认/子代理槽位置空，其它槽位（含思考档全局键）不动。
        assert_eq!(settings.default_model, None);
        assert_eq!(settings.subagent_model, None);
        assert_eq!(settings.default_thinking_level.as_deref(), Some("high"));
        assert_eq!(settings.subagent_thinking_level.as_deref(), Some("low"));
        assert_eq!(settings.auto_compact_enabled, Some(true));

        // 幂等：再 prune 一次无变化。
        assert!(!prune_pi_provider_from_runtime_settings(&mut settings, "zai-coding-cn"));

        // 空 provider id / 裸 id 不匹配任何归属。
        let mut minimal = ProfileRuntimeSettings {
            default_model: Some("bare-model".into()),
            ..Default::default()
        };
        assert!(!prune_pi_provider_from_runtime_settings(&mut minimal, "zai-coding-cn"));
        assert!(!prune_pi_provider_from_runtime_settings(&mut minimal, "  "));
        assert_eq!(minimal.default_model.as_deref(), Some("bare-model"));
    }

    /// I-081：`prune_pi_provider_from_settings_path` 落盘 twin ——
    /// enabledModels / modelThinkingLevels / compaction.modelOverrides 剔除
    /// `<pid>/*` 项且删空删键；`defaultProvider == pid` 或 `defaultModel`
    /// 以 `<pid>/` 开头 → 两键同时移除；`subagents.defaultModel` 归属 →
    /// 移除；其它厂商与用户自有键原样保留。
    #[test]
    fn prune_pi_provider_from_settings_path_prunes_qualified_entries_and_emptied_keys() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{
  "theme": "dark",
  "enabledModels": ["zai-coding-cn/glm-5.4", "kimi-coding/kimi-k3", "bare-model"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "kimi-coding/kimi-k3": "low"},
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "defaultThinkingLevel": "high",
  "subagents": {"defaultModel": "zai-coding-cn/glm-5.3-flash", "defaultThinking": "low"},
  "compaction": {"enabled": true, "keepRecentTokens": 20000, "modelOverrides": {"zai-coding-cn/glm-5.4": {"reserveTokens": 100000}, "kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
        )
        .unwrap();

        assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // enabledModels 剔除归属项后保留其余（未删空）。
        assert_eq!(
            val["enabledModels"],
            json!(["kimi-coding/kimi-k3", "bare-model"])
        );
        // modelThinkingLevels 保留其它厂商键。
        assert!(val["modelThinkingLevels"].get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(val["modelThinkingLevels"]["kimi-coding/kimi-k3"], "low");
        // defaultProvider 命中 → defaultProvider + defaultModel 双双移除。
        assert!(val.get("defaultProvider").is_none());
        assert!(val.get("defaultModel").is_none());
        // subagents.defaultModel 归属 → 移除，defaultThinking 保留。
        assert!(val["subagents"].get("defaultModel").is_none());
        assert_eq!(val["subagents"]["defaultThinking"], "low");
        // compaction.modelOverrides 剔除归属项（未删空），compaction 兄弟键保留。
        assert!(val["compaction"]["modelOverrides"].get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(
            val["compaction"]["modelOverrides"]["kimi-coding/kimi-k3"]["reserveTokens"],
            60000
        );
        assert_eq!(val["compaction"]["enabled"], true);
        assert_eq!(val["compaction"]["keepRecentTokens"], 20000);
        // 用户自有键零触碰。
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["defaultThinkingLevel"], "high");

        // 幂等：再 prune 无变化。
        assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

        // defaultModel 以 `<pid>/` 开头（defaultProvider 缺席）→ 两键同删；
        // enabledModels 删空则整键删除；modelThinkingLevels 删空则整键删除。
        fs::write(
            &path,
            r#"{
  "enabledModels": ["kimi-coding/kimi-k3"],
  "modelThinkingLevels": {"kimi-coding/kimi-k3": "low"},
  "defaultModel": "kimi-coding/kimi-k3",
  "compaction": {"modelOverrides": {"kimi-coding/kimi-k3": {"reserveTokens": 60000}}}
}"#,
        )
        .unwrap();
        assert!(prune_pi_provider_from_settings_path(&path, "kimi-coding").unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("enabledModels").is_none());
        assert!(val.get("modelThinkingLevels").is_none());
        assert!(val.get("defaultModel").is_none());
        assert!(val.get("defaultProvider").is_none());
        // 删空的 modelOverrides 键被删除；compaction 包装对象本身保留（契约
        // 只要求 modelOverrides 删空删键），变为空对象无害于 Pi 默认语义。
        let compaction = val.get("compaction").and_then(Value::as_object);
        assert!(compaction.is_some_and(|comp| comp.get("modelOverrides").is_none()));
    }

    /// I-081：prune 零写边界 —— 文件缺失不创建、无归属条目不重写（字节
    /// 不变）、非对象/坏 JSON 不改写。
    #[test]
    fn prune_pi_provider_from_settings_path_noop_keeps_file_byte_identical() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("missing").join("settings.json");
        assert!(!prune_pi_provider_from_settings_path(&missing, "zai-coding-cn").unwrap());
        assert!(!missing.exists(), "missing file must not be created");

        let path = tmp.path().join("settings.json");
        let body = r#"{"theme":"dark","enabledModels":["kimi-coding/kimi-k3"],"modelThinkingLevels":{"kimi-coding/kimi-k3":"low"}}"#;
        fs::write(&path, body).unwrap();
        assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
        assert_eq!(fs::read(&path).unwrap(), body.as_bytes());

        fs::write(&path, "not json at all").unwrap();
        assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"not json at all");
    }

    /// I-084 回归（verifier R1 独立对抗复现）：生产写路径把
    /// `subagents.defaultModel` 截成裸模型名落盘；默认厂商被撤时，裸名子代理
    /// 模型必须随 `defaultProvider`/`defaultModel` 一并级联清除，
    /// `subagents.defaultThinking` 等用户键原样保留。
    #[test]
    fn prune_pi_provider_settings_path_removes_bare_subagent_default_model_r1_regression() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        // 完全复刻 verifier R1 输入：无全局运行配置文件、无 enabledModels。
        fs::write(
            &path,
            r#"{
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "subagents": {"defaultModel": "glm-5.3-flash", "defaultThinking": "low"}
}"#,
        )
        .unwrap();

        assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("defaultProvider").is_none());
        assert!(val.get("defaultModel").is_none());
        // 裸 subagents.defaultModel 归属被撤默认厂商 → 随双键级联清除。
        assert!(val["subagents"].get("defaultModel").is_none());
        assert_eq!(val["subagents"]["defaultThinking"], "low");

        // 幂等：再 prune 无变化（零写入）。
        assert!(!prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());
    }

    /// I-084 回归：跨厂商裸 `subagents.defaultModel` 保护 —— 裸名归属存留
    /// 厂商（enabledModels / modelThinkingLevels 仍带其限定条目）时不得误删；
    /// 同时 `subagents.defaultProvider == pid` 一并清除、defaultThinking 保留。
    #[test]
    fn prune_pi_provider_settings_path_keeps_bare_subagent_model_of_surviving_provider() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{
  "defaultProvider": "zai-coding-cn",
  "defaultModel": "glm-5.4",
  "enabledModels": ["zai-coding-cn/glm-5.4", "deepseek/deepseek-chat"],
  "modelThinkingLevels": {"zai-coding-cn/glm-5.4": "high", "deepseek/deepseek-chat": "low"},
  "subagents": {"defaultModel": "deepseek-chat", "defaultProvider": "zai-coding-cn", "defaultThinking": "medium"}
}"#,
        )
        .unwrap();

        assert!(prune_pi_provider_from_settings_path(&path, "zai-coding-cn").unwrap());

        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        // 被撤厂商默认双键与限定条目照旧清除。
        assert!(val.get("defaultProvider").is_none());
        assert!(val.get("defaultModel").is_none());
        assert_eq!(val["enabledModels"], json!(["deepseek/deepseek-chat"]));
        assert!(val["modelThinkingLevels"].get("zai-coding-cn/glm-5.4").is_none());
        assert_eq!(val["modelThinkingLevels"]["deepseek/deepseek-chat"], "low");
        // 裸 subagents.defaultModel 归属存留厂商 deepseek → 原样保留。
        assert_eq!(val["subagents"]["defaultModel"], "deepseek-chat");
        assert!(val["subagents"].get("defaultProvider").is_none());
        assert_eq!(val["subagents"]["defaultThinking"], "medium");
    }

    /// I-083 回归：`subagent_thinking_level` 写入/清空必须覆盖 pi-subagents
    /// 全部 6 个内置 frontmatter 硬编码 `thinking:` 的角色，且不误伤自定义
    /// 用户 `agentOverrides` 角色键。
    #[test]
    fn pi_runtime_settings_subagent_thinking_covers_all_six_builtin_slots() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        fs::write(
            &path,
            r#"{"subagents":{"agentOverrides":{"custom":{"model":"keep"}}}}"#,
        )
        .unwrap();

        // ① Some("max") → defaultThinking + 全 6 角色 thinking 写入。
        let with_level = ProfileRuntimeSettings {
            subagent_thinking_level: Some("max".into()),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &with_level, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let sub = &val["subagents"];
        assert_eq!(sub["defaultThinking"], "max");
        for slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
            assert_eq!(
                sub["agentOverrides"][slot]["thinking"], "max",
                "内置角色 '{slot}' 必须携带 thinking 覆盖"
            );
        }
        assert_eq!(sub["agentOverrides"]["custom"]["model"], "keep");

        // ② None → defaultThinking 与全 6 角色 thinking 清理；自定义角色键保留。
        assert!(
            apply_runtime_settings_to_settings_path(&path, &ProfileRuntimeSettings::default(), &ctx)
                .unwrap()
        );
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let sub = &val["subagents"];
        assert!(sub.get("defaultThinking").is_none());
        for slot in PI_SUBAGENT_THINKING_OVERRIDE_SLOTS {
            assert!(
                sub["agentOverrides"][slot].get("thinking").is_none(),
                "内置角色 '{slot}' 的 thinking 必须被清理"
            );
        }
        assert_eq!(sub["agentOverrides"]["custom"]["model"], "keep");
    }

    // ==================== D3 (088 S6) AT6 pi regression ====================

    /// D3 bug 1：`model_compact_overrides` 的值是「触发上限」，写入时必须
    /// 换算出 `reserveTokens`（window - trigger，地板 PI_MIN_RESERVE_TOKENS），
    /// 与全局触发值同一公式；带 provider 前缀的 key 也能剥离前缀找窗口。
    #[test]
    fn pi_runtime_settings_model_compact_override_converts_trigger_to_reserve() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::from([
                ("glm-5.4".to_string(), 1_048_576),
                ("glm-5.3".to_string(), 200_000),
                ("tiny".to_string(), 100_000),
                ("below-floor".to_string(), 40_000),
            ]),
            ..Default::default()
        };
        let settings = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            auto_compact_trigger_tokens: Some(600_000),
            model_compact_overrides: HashMap::from([
                ("glm-5.3".to_string(), 120_000),
                ("glm-5.4".to_string(), 500_000),
                ("tiny".to_string(), 50_000),
                ("below-floor".to_string(), 50_000),
            ]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let comp = &val["compaction"];
        // Two small windows force the global reserve to Pi's floor.
        assert_eq!(comp["reserveTokens"], PI_MIN_RESERVE_TOKENS);
        let overrides = &comp["modelOverrides"];
        assert_eq!(overrides["zai-coding-cn/glm-5.3"]["reserveTokens"], 80_000);
        assert_eq!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 548_576);
        assert_eq!(overrides["zai-coding-cn/tiny"]["reserveTokens"], 50_000);
        assert_eq!(
            overrides["zai-coding-cn/below-floor"]["reserveTokens"],
            PI_MIN_RESERVE_TOKENS
        );
        // The raw trigger values must never leak verbatim.
        assert_ne!(overrides["zai-coding-cn/glm-5.3"]["reserveTokens"], 120_000);
        assert_ne!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 500_000);
    }

    /// D3 bug 4：逐模型 `keepRecentTokens` 与同一模型的 `reserveTokens` 合并
    /// 到同一个对象；仅配置 keep 的模型也会被创建。
    #[test]
    fn pi_runtime_settings_model_keep_recent_merges_with_reserve_and_creates_object() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::from([
                ("glm-5.4".to_string(), 1_048_576),
                ("glm-5.3".to_string(), 128_000),
            ]),
            ..Default::default()
        };
        let settings = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: Some(600_000),
            model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 500_000)]),
            model_keep_recent_overrides: HashMap::from([
                ("glm-5.4".to_string(), 12_000),
                ("glm-5.3".to_string(), 7_000),
            ]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let overrides = &val["compaction"]["modelOverrides"];
        assert_eq!(overrides["zai-coding-cn/glm-5.4"]["reserveTokens"], 548_576);
        assert_eq!(overrides["zai-coding-cn/glm-5.4"]["keepRecentTokens"], 12_000);
        assert_eq!(overrides["zai-coding-cn/glm-5.3"]["keepRecentTokens"], 7_000);
        // Keep-only model: the key object exists and carries no reserve.
        assert!(overrides["zai-coding-cn/glm-5.3"].get("reserveTokens").is_none());
    }

    /// D3 / R27 P14：全局 ctx（provider_id=None）绝不批量写裸键；无法确定
    /// provider 的裸模型键跳过，已限定的键正常写入且不会与裸键重复。
    #[test]
    fn pi_runtime_settings_global_ctx_never_writes_bare_model_override_keys() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::from([
                ("zai-coding-cn/glm-5.4".to_string(), 1_048_576),
                ("glm-5.4".to_string(), 1_048_576),
            ]),
            ..Default::default()
        };
        let settings = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            auto_compact_trigger_tokens: Some(600_000),
            model_compact_overrides: HashMap::from([
                ("glm-5.3".to_string(), 120_000),
                ("kimi-coding/kimi-k3".to_string(), 100_000),
            ]),
            model_keep_recent_overrides: HashMap::from([
                ("glm-5.2".to_string(), 5_000),
                ("deepseek/deepseek-chat".to_string(), 9_000),
            ]),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let overrides = val["compaction"]["modelOverrides"].as_object().unwrap();
        assert!(
            overrides.keys().all(|key| key.contains('/')),
            "modelOverrides must never contain bare keys: {overrides:?}"
        );
        assert_eq!(overrides.len(), 3, "{overrides:?}");
        assert_eq!(
            overrides["zai-coding-cn/glm-5.4"]["reserveTokens"],
            448_576
        );
        assert_eq!(
            overrides["kimi-coding/kimi-k3"]["reserveTokens"],
            900_000
        );
        assert_eq!(
            overrides["deepseek/deepseek-chat"]["keepRecentTokens"],
            9_000
        );
        assert!(overrides.get("glm-5.3").is_none());
        assert!(overrides.get("glm-5.2").is_none());
        assert!(overrides.get("glm-5.4").is_none());
    }

    /// D3 bug 2：裸模型 id + 已知 provider → `defaultProvider` 与
    /// `defaultModel` 成对写入；provider 未知时保持原有单键行为。
    #[test]
    fn pi_runtime_settings_bare_default_model_pairs_provider() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{"defaultProvider":"moonshotai-cn","defaultModel":"old-model"}"#,
        )
        .unwrap();
        let with_provider = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings {
                default_model: Some("glm-5.4".into()),
                ..Default::default()
            },
            &with_provider,
        )
        .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "zai-coding-cn");
        assert_eq!(val["defaultModel"], "glm-5.4");

        // Provider-less ctx: historical single-key behavior, stale provider stays.
        let without_provider = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        apply_runtime_settings_to_settings_path(
            &path,
            &ProfileRuntimeSettings {
                default_model: Some("kimi-k3".into()),
                ..Default::default()
            },
            &without_provider,
        )
        .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(val["defaultProvider"], "zai-coding-cn");
        assert_eq!(val["defaultModel"], "kimi-k3");
    }

    /// D3 bug 5：`pi_subagents_installed == Some(false)` 时整个 `subagents`
    /// 块被门控（不创建、不改写）；`Some(true)` / `None` 照常写入。
    #[test]
    fn pi_runtime_settings_gates_subagents_on_extension_probe() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let settings = ProfileRuntimeSettings {
            subagent_model: Some("glm-5.3-flash".into()),
            subagent_thinking_level: Some("low".into()),
            ..Default::default()
        };
        let ctx_with = |installed: Option<bool>| RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            pi_subagents_installed: installed,
            ..Default::default()
        };

        // Missing extension: no subagents block is created.
        fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
        apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(Some(false))).unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(val.get("subagents").is_none());
        assert_eq!(val["theme"], "dark");

        // Missing extension: existing user values stay byte-for-value untouched.
        fs::write(
            &path,
            r#"{"subagents":{"defaultModel":"old","defaultProvider":"old-provider","defaultThinking":"high","agentOverrides":{"plan":{"model":"keep"}}}}"#,
        )
        .unwrap();
        apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(Some(false))).unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let sub = &val["subagents"];
        assert_eq!(sub["defaultModel"], "old");
        assert_eq!(sub["defaultProvider"], "old-provider");
        assert_eq!(sub["defaultThinking"], "high");
        assert_eq!(sub["agentOverrides"]["plan"]["model"], "keep");

        // Installed (true) and not-probed (None) both write normally.
        for installed in [Some(true), None] {
            fs::write(&path, r#"{"theme":"dark"}"#).unwrap();
            apply_runtime_settings_to_settings_path(&path, &settings, &ctx_with(installed)).unwrap();
            let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(val["subagents"]["defaultModel"], "glm-5.3-flash", "{installed:?}");
            assert_eq!(val["subagents"]["defaultThinking"], "low", "{installed:?}");
            assert!(val["subagents"].get("defaultProvider").is_none());
        }
    }

    /// D3 / R27 P13：7 档思考档位全量 passthrough（全局与逐模型）。
    #[test]
    fn pi_runtime_settings_all_seven_thinking_levels_round_trip() {
        assert_eq!(
            PI_THINKING_LEVELS,
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"]
        );
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("zai-coding-cn".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        for level in PI_THINKING_LEVELS {
            let settings = ProfileRuntimeSettings {
                default_thinking_level: Some((*level).to_string()),
                model_thinking_levels: HashMap::from([
                    ("glm-5.4".to_string(), (*level).to_string()),
                ]),
                ..Default::default()
            };
            apply_runtime_settings_to_settings_path(&path, &settings, &ctx).unwrap();
            let val: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(val["defaultThinkingLevel"], *level, "level={level}");
            assert_eq!(
                val["modelThinkingLevels"]["zai-coding-cn/glm-5.4"],
                *level,
                "level={level}"
            );
        }
    }

    /// D3 bug 3 回显：`compaction.enabled`（含 false）与逐模型
    /// `keepRecentTokens` 读回；派生 `reserveTokens` 仍不回填 trigger。
    #[test]
    fn read_runtime_settings_echoes_compaction_false_and_per_model_keep_recent() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(
            &path,
            r#"{
                "compaction": {
                    "enabled": false,
                    "keepRecentTokens": 1000,
                    "modelOverrides": {
                        "zai-coding-cn/glm-5.4": {"reserveTokens": 448576, "keepRecentTokens": 20000},
                        "kimi-coding/kimi-k3": {"reserveTokens": 60000},
                        "bare": {"keepRecentTokens": 5}
                    }
                }
            }"#,
        )
        .unwrap();
        let echo = read_runtime_settings_from_settings_path(&path);
        assert_eq!(echo.auto_compact_enabled, Some(false));
        assert_eq!(echo.auto_compact_keep_recent_tokens, Some(1_000));
        assert_eq!(
            echo.model_keep_recent_overrides.get("zai-coding-cn/glm-5.4"),
            Some(&20_000)
        );
        assert_eq!(echo.model_keep_recent_overrides.get("bare"), Some(&5));
        assert!(echo
            .model_keep_recent_overrides
            .get("kimi-coding/kimi-k3")
            .is_none());
        assert!(echo.model_compact_overrides.is_empty());
        assert_eq!(echo.auto_compact_trigger_tokens, None);
    }

    /// D3 bug 5：4 类只读安装证据的正负用例；`settings.json.subagents`
    /// 本身绝不作为安装证据（仅回填 runtime_config_present）。
    #[test]
    fn detect_pi_subagents_in_agent_dir_evidence_matrix() {
        let tmp = tempdir().unwrap();

        // 空目录 + 仅 subagents 运行时配置 → 未安装。
        let only_runtime = tmp.path().join("only-runtime");
        fs::create_dir_all(&only_runtime).unwrap();
        fs::write(
            only_runtime.join("settings.json"),
            r#"{"subagents":{"defaultModel":"glm-5.3-flash"}}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&only_runtime);
        assert!(!probe.installed);
        assert!(probe.runtime_config_present);
        assert!(probe.version.is_none());

        // ① settings.json packages：字符串。
        let packages_string = tmp.path().join("packages-string");
        fs::create_dir_all(&packages_string).unwrap();
        fs::write(
            packages_string.join("settings.json"),
            r#"{"packages":["npm:pi-subagents@0.90.0"]}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&packages_string);
        assert!(probe.installed);
        assert_eq!(probe.version.as_deref(), Some("0.90.0"));
        assert_eq!(probe.source.as_deref(), Some("settings.packages"));
        assert!(!probe.runtime_config_present);

        // ① settings.json packages：{ source } 对象。
        let packages_object = tmp.path().join("packages-object");
        fs::create_dir_all(&packages_object).unwrap();
        fs::write(
            packages_object.join("settings.json"),
            r#"{"packages":[{"source":"pi-subagents"},{"source":"other-package"}]}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&packages_object);
        assert!(probe.installed);
        assert!(probe.version.is_none());

        // ② npm/package.json dependencies。
        let npm_dependency = tmp.path().join("npm-dependency");
        fs::create_dir_all(npm_dependency.join("npm")).unwrap();
        fs::write(
            npm_dependency.join("npm/package.json"),
            r#"{"dependencies":{"pi-subagents":"^0.91.0"}}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&npm_dependency);
        assert!(probe.installed);
        assert_eq!(probe.version.as_deref(), Some("^0.91.0"));
        assert_eq!(probe.source.as_deref(), Some("npm.package.json"));

        // ③ npm/node_modules manifest：name 不匹配 → 非证据；匹配 → 证据。
        let node_modules = tmp.path().join("node-modules");
        let manifest_dir = node_modules.join("npm/node_modules/pi-subagents");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(
            manifest_dir.join("package.json"),
            r#"{"name":"not-pi-subagents","version":"9.9.9"}"#,
        )
        .unwrap();
        assert!(!detect_pi_subagents_in_agent_dir(&node_modules).installed);
        fs::write(
            manifest_dir.join("package.json"),
            r#"{"name":"pi-subagents","version":"0.92.1"}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&node_modules);
        assert!(probe.installed);
        assert_eq!(probe.version.as_deref(), Some("0.92.1"));
        assert_eq!(probe.source.as_deref(), Some("npm.node_modules"));

        // ④ last-seen-version.json 文件存在即安装。
        let last_seen = tmp.path().join("last-seen");
        fs::create_dir_all(last_seen.join("pi-subagents")).unwrap();
        fs::write(
            last_seen.join("pi-subagents/last-seen-version.json"),
            r#"{"version":"0.93.0"}"#,
        )
        .unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&last_seen);
        assert!(probe.installed);
        assert_eq!(probe.version.as_deref(), Some("0.93.0"));
        assert_eq!(probe.source.as_deref(), Some("last-seen-version"));

        // ④ extensionChangelogVersions 必须与 extensions/subagent/config.json
        // 同时存在；只有 changelog 不构成安装证据。
        let changelog = tmp.path().join("changelog");
        fs::create_dir_all(&changelog).unwrap();
        fs::write(
            changelog.join("settings.json"),
            r#"{"extensionChangelogVersions":{"pi-subagents":"0.94.0"}}"#,
        )
        .unwrap();
        assert!(!detect_pi_subagents_in_agent_dir(&changelog).installed);
        fs::create_dir_all(changelog.join("extensions/subagent")).unwrap();
        fs::write(changelog.join("extensions/subagent/config.json"), "{}").unwrap();
        let probe = detect_pi_subagents_in_agent_dir(&changelog);
        assert!(probe.installed);
        assert_eq!(probe.version.as_deref(), Some("0.94.0"));
        assert_eq!(probe.source.as_deref(), Some("extension-changelog"));

        // user_home 委托走 `~/.pi/agent`。
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi/agent");
        fs::create_dir_all(&agent_dir).unwrap();
        assert!(!detect_pi_subagents_extension(&home));
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"packages":["pi-subagents"]}"#,
        )
        .unwrap();
        assert!(detect_pi_subagents_extension(&home));
    }

    #[test]
    fn pi_models_json_mode_0600_and_corrupt_existing_rejected_without_overwrite() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-pi-mode-6000".into()),
            base_url: Some("https://anthropic-relay.example.com".into()),
            model: Some("claude-sonnet-4".into()),
            ..Default::default()
        };
        PiProvider.apply_to_default(&home, &payload).unwrap();
        let agent_dir = home.join(".pi/agent");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["models.json", "auth.json", "settings.json"] {
                let path = agent_dir.join(name);
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{name}"
                );
            }
        }

        // Corrupt non-empty existing JSON: Err and models bytes intact.
        let models_path = agent_dir.join("models.json");
        fs::write(&models_path, "{not json").unwrap();
        let corrupt_before = fs::read(&models_path).unwrap();
        assert!(PiProvider.apply_to_default(&home, &payload).is_err());
        assert_eq!(fs::read(&models_path).unwrap(), corrupt_before);

        // Direct merge helpers: corrupt existing errors, whitespace-only
        // existing initializes safely.
        assert!(merge_models_json(Some(b" {oops"), &payload).is_err());
        assert!(merge_models_json(Some(b"  \n\t"), &payload).is_ok());
        assert!(merge_auth_json(Some(b" {oops"), &payload).is_err());
        assert!(merge_settings_json(Some(b" {oops"), &payload).is_err());
    }

    #[test]
    fn pi_sync_enabled_models_json_mode_0600_and_corrupt_rejected() {
        let tmp = tempdir().unwrap();
        let models_path = tmp.path().join("models.json");
        fs::write(
            &models_path,
            r#"{"providers":{"custom":{"apiKey":"sk-keep","models":[{"id":"old-model"}]}}}"#,
        )
        .unwrap();
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "new-model".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("custom".into()),
            model_windows: HashMap::new(),
            ..Default::default()
        };
        assert!(sync_enabled_models_json(&models_path, &settings, &ctx).unwrap());
        let val: Value = serde_json::from_str(&fs::read_to_string(&models_path).unwrap()).unwrap();
        assert_eq!(val["providers"]["custom"]["apiKey"], "sk-keep");
        assert_eq!(val["providers"]["custom"]["models"][0]["id"], "new-model");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&models_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        fs::write(&models_path, "{broken").unwrap();
        let corrupt_before = fs::read(&models_path).unwrap();
        assert!(sync_enabled_models_json(&models_path, &settings, &ctx).is_err());
        assert_eq!(fs::read(&models_path).unwrap(), corrupt_before);
    }
}
