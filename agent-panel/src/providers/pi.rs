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
pub(crate) fn builtin_default_base_url(provider_id: &str) -> Option<&'static str> {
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

pub(crate) fn is_builtin_default_base_url(provider_id: &str, base_url: Option<&str>) -> bool {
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

/// C675/C676 zero-write predicate: a `models.json` document with no
/// providers at all — either a bare `{}` or `{"providers":{}}` (the shape
/// left behind when the sole managed node is self-healed away). Callers
/// only suppress *creation* when this holds for a freshly merged document
/// whose original file did not exist; an existing file is always rewritten
/// so deletions persist.
pub(crate) fn is_empty_models_json_bytes(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    obj.is_empty()
        || (obj.len() == 1
            && obj
                .get("providers")
                .and_then(Value::as_object)
                .is_some_and(|providers| providers.is_empty()))
}

pub fn merge_models_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
    merge_models_json_impl(existing, payload, false)
}

/// Pi-internal entry: the builtin-default gate applies on provider
/// identity + official default endpoint alone (`allow_implicit_builtin`).
pub(crate) fn merge_models_json_for_pi(
    existing: Option<&[u8]>,
    payload: &SecretPayload,
) -> Result<Vec<u8>> {
    merge_models_json_impl(existing, payload, true)
}

fn merge_models_json_impl(
    existing: Option<&[u8]>,
    payload: &SecretPayload,
    allow_implicit_builtin: bool,
) -> Result<Vec<u8>> {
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
        // C681 split gate: the Pi-internal channel
        // (`allow_implicit_builtin = true`, via `merge_models_json_for_pi`)
        // keys the builtin-default branch on `provider_is_builtin` +
        // `is_builtin_default_base_url` alone. The public entry
        // (`merge_models_json`, used by omp) keeps the historical
        // `piNativeBuiltin == "true"` gate below.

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

        let builtin_default_gate =
            provider_is_builtin && is_builtin_default_base_url(&provider_id, base_url_opt);
        if allow_implicit_builtin && builtin_default_gate {
            // C675: native builtin provider on its official default endpoint
            // (or no endpoint at all). auth.json carries the key and
            // settings.json the default provider/model; models.json must
            // never gain `baseUrl`/`apiKey`/`api` here — above all it must
            // never fall back to `https://api.openai.com/v1`. A stale node
            // left by an older non-zero-write run self-heals: the three
            // managed keys are deleted, only genuinely supplemental models
            // (explicit, non-`builtinInherit`) are written, and when nothing supplemental
            // remains the node is dropped entirely unless the user added
            // their own unknown fields (e.g. `headers`/`compat`/
            // `authHeader`), which survive in place. Other providers are
            // never touched.
            const MANAGED_NODE_KEYS: [&str; 5] = ["baseUrl", "apiKey", "api", "models", "name"];
            let existing_node = root
                .get("providers")
                .and_then(Value::as_object)
                .and_then(|providers| providers.get(provider_id.as_str()))
                .and_then(Value::as_object)
                .cloned();
            let has_user_extra = existing_node.as_ref().is_some_and(|node| {
                node.keys()
                    .any(|key| !MANAGED_NODE_KEYS.contains(&key.as_str()))
            });

            if explicit_models.is_empty() {
                if has_user_extra {
                    if let Some(node) = root
                        .get_mut("providers")
                        .and_then(Value::as_object_mut)
                        .and_then(|providers| providers.get_mut(provider_id.as_str()))
                        .and_then(Value::as_object_mut)
                    {
                        for key in ["baseUrl", "apiKey", "api", "models"] {
                            node.remove(key);
                        }
                    }
                } else if let Some(providers) =
                    root.get_mut("providers").and_then(Value::as_object_mut)
                {
                    providers.remove(provider_id.as_str());
                }
                let unchanged =
                    serde_json::to_vec_pretty(&root).context("failed to serialize models.json")?;
                return Ok(unchanged);
            }

            let existing_models_arr = existing_node
                .as_ref()
                .and_then(|node| node.get("models"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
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
            for key in ["baseUrl", "apiKey", "api"] {
                p_obj.remove(key);
            }
            let models_arr: Vec<Value> = explicit_models
                .iter()
                .map(|cfg| {
                    let mut model = build_model_entry(cfg, &existing_models_arr);
                    if let Some(model_obj) = model.as_object_mut() {
                        model_obj.remove("apiKey");
                    }
                    model
                })
                .collect();
            p_obj.insert("models".to_string(), Value::Array(models_arr));
            let serialized =
                serde_json::to_vec_pretty(&root).context("failed to serialize models.json")?;
            return Ok(serialized);
        } else if builtin_default_gate && native_builtin_flag && explicit_models.is_empty() {
            // Public/omp channel (`allow_implicit_builtin = false`): the
            // historical `piNativeBuiltin == "true"` zero-write gate — a
            // stale node for this provider self-heals away, every other
            // provider survives untouched.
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
    let merged_models = merge_models_json_for_pi(existing_models.as_deref(), &coexist_payload)?;
    let merged_is_fresh_empty =
        existing_models.is_none() && is_empty_models_json_bytes(&merged_models);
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
    // T582：未提交 defaultModel 时整段跳过；显式 null 清除默认模型键对。
    // C626 #4 矩阵暴露：清除分支原误挂在 allows 之外——提交 null 时反而不清、
    // 未提交其它字段时反倒误删键对，现移回 allows 块内与全量通道语义对齐。
    if ctx.allows_default_model() {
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
    } else if ctx.has_field_mask() {
        // 补丁形态显式 null：清除键对；无掩码全量通道 None 不表态、保留。
        obj.remove("defaultModel");
        obj.remove("defaultProvider");
    }
    }

    // defaultThinkingLevel: None means the panel-managed slot is cleared.
    if ctx.allows_default_thinking_level() {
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
    }

    // modelThinkingLevels: the runtime-settings map is authoritative for this
    // key; empty map removes the whole key. T582：未提交时整键保留（含当前
    // 不可用模型的条目），提交时按整键替换写入合并后的映射。
    if !ctx.allows_model_thinking_levels() {
        // 未提交：整键保留，含当前不可用模型的条目。
    } else if settings.model_thinking_levels.is_empty() {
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
    if ctx.allows_enabled_models() && !ctx.is_third_party_api && ctx.provider_id.is_none() {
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
    // T582：模型/思考等级各自独立成段——未提交的一半连同既有 subagents
    // 块整段保留，不再因另一半被提交而联动清除。
    let sub_touch = (ctx.allows_subagent_model()
        && (sub_model.is_some() || obj.contains_key("subagents")))
        || (ctx.allows_subagent_thinking_level()
            && (sub_thinking.is_some() || obj.contains_key("subagents")));
    if ctx.pi_subagents_installed != Some(false) && sub_touch {
        let subagents = obj
            .entry("subagents".to_string())
            .or_insert_with(|| json!({}));
        if !subagents.is_object() {
            *subagents = json!({});
        }
        let sub = subagents
            .as_object_mut()
            .expect("subagents is a JSON object");
        if ctx.allows_subagent_model() {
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
        }
        if ctx.allows_subagent_thinking_level() {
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
    }

    // compaction: same presence gate as subagents.
    // T582：各压缩子字段独立成段；未提交的子字段不进入本块、逐字保留。
    let comp_enabled = if ctx.allows_auto_compact_enabled() {
        settings.auto_compact_enabled
    } else {
        None
    };
    let comp_keep = if ctx.allows_auto_compact_keep_recent_tokens() {
        settings.auto_compact_keep_recent_tokens
    } else {
        None
    };
    let comp_trigger = if ctx.allows_auto_compact_trigger_tokens() {
        settings.auto_compact_trigger_tokens
    } else {
        None
    };
    let has_overrides = ctx.allows_model_compact_overrides()
        && !settings.model_compact_overrides.is_empty();
    let has_keep_recent = ctx.allows_model_keep_recent_overrides()
        && !settings.model_keep_recent_overrides.is_empty();
    let comp_touched = ctx.allows_auto_compact_enabled()
        || ctx.allows_auto_compact_keep_recent_tokens()
        || ctx.allows_auto_compact_trigger_tokens()
        || ctx.allows_model_compact_overrides()
        || ctx.allows_model_keep_recent_overrides();
    if comp_touched
        && (comp_enabled.is_some()
            || comp_keep.is_some()
            || comp_trigger.is_some()
            || has_overrides
            || has_keep_recent
            || obj.contains_key("compaction"))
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
        if ctx.allows_auto_compact_enabled() {
            match comp_enabled {
                Some(enabled) => {
                    comp.insert("enabled".to_string(), Value::Bool(enabled));
                }
                // T582：补丁形态下显式 null 清除开关；全量旧通道保持红线 5。
                None if ctx.has_field_mask() => {
                    comp.remove("enabled");
                }
                None => {}
            }
        }
        // D3 (S6) red line 5: `None` means "the panel has no opinion" — never
        // touch a user-authored `compaction.enabled` (true OR false).
        if ctx.allows_auto_compact_keep_recent_tokens() {
            match comp_keep {
                Some(tokens) => {
                    comp.insert("keepRecentTokens".to_string(), Value::from(tokens));
                }
                None => {
                    comp.remove("keepRecentTokens");
                }
            }
        }

        // Canonical per-model keys, computed once. Bare ids in a
        // provider-less context cannot be qualified and are skipped (R27
        // P14: never write a bare `<model>` key into `modelOverrides`).
        let compact_override_entries: Vec<(String, u64)> =
            if ctx.allows_model_compact_overrides() {
                settings
                    .model_compact_overrides
                    .iter()
                    .filter_map(|(model, trigger)| {
                        override_model_key(ctx.provider_id.as_deref(), model)
                            .map(|key| (key, *trigger))
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let keep_recent_entries: Vec<(String, u64)> =
            if ctx.allows_model_keep_recent_overrides() {
                settings
                    .model_keep_recent_overrides
                    .iter()
                    .filter_map(|(model, keep)| {
                        override_model_key(ctx.provider_id.as_deref(), model)
                            .map(|key| (key, *keep))
                    })
                    .collect()
            } else {
                Vec::new()
            };

        if ctx.allows_auto_compact_trigger_tokens() || has_overrides || has_keep_recent {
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
        let (merged_models, models_was_missing) = if payload.files.contains_key(MODELS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = read_existing_file_bytes(&models_path)?;
            let was_missing = existing.is_none();
            (
                Some(merge_models_json_for_pi(existing.as_deref(), payload)?),
                was_missing,
            )
        } else {
            (None, false)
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
            // C675 zero-write alignment with `apply_pi_provider_coexist_in`:
            // never create a brand-new models.json for an empty merge.
            if !(models_was_missing && is_empty_models_json_bytes(&merged)) {
                atomic_write_file(&models_path, &merged, true)?;
                touched.push(models_path);
            }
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
            let base_was_missing = base_models.is_none();
            let merged_models = merge_models_json_for_pi(base_models.as_deref(), payload)?;
            // C675 zero-write alignment: no live models.json + empty merge
            // must not create an isolated empty models.json either.
            if !(base_was_missing && is_empty_models_json_bytes(&merged_models)) {
                atomic_write_file(&agent_dir.join("models.json"), &merged_models, true)?;
            }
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
        .filter(|enabled| ctx.allows_enabled_models() && !enabled.is_empty())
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
mod tests;
