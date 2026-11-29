use super::{
    decode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic, write_snapshot_file,
    AgentProvider, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

pub const CONFIG_FILE_KEY: &str = "opencode.json";
pub const CONFIG_JSONC_FILE_KEY: &str = "opencode.jsonc";
pub const OPENCODE_CONFIG_DIR: &str = ".config/opencode";
const DEFAULT_OPENCODE_NPM: &str = "@ai-sdk/openai-compatible";
const DEFAULT_PROVIDER_ID: &str = "agent_panel";

pub struct OpencodeProvider;

/// Sanitize a JSONC document into strict JSON: remove `//` line comments,
/// `/* */` block comments and trailing commas, without touching string
/// literals (escape-aware).
pub fn strip_json_comments(text: &str) -> String {
    remove_trailing_commas(&strip_comment_tokens(text))
}

/// Remove `//` line comments and `/* */` block comments without touching
/// string literals (escape-aware).
fn strip_comment_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' => match chars.peek() {
                Some('/') => {
                    for skip in chars.by_ref() {
                        if skip == '\n' {
                            out.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    while let Some(skip) = chars.next() {
                        if skip == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => out.push('/'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// Drop JSONC trailing commas — a `,` whose next non-whitespace character
/// closes the current container (`}` or `]`) — while skipping string
/// literals (escape-aware). A no-op on strict JSON.
fn remove_trailing_commas(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let closes_container = chars
                    .clone()
                    .find(|c: &char| !c.is_whitespace())
                    .is_some_and(|next| next == '}' || next == ']');
                if !closes_container {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// Parse an OpenCode config document that may be plain JSON or JSONC
/// (comments and trailing commas allowed).
fn parse_config_text(raw: &str) -> Result<Value> {
    let stripped = strip_json_comments(raw);
    let val: Value =
        serde_json::from_str(&stripped).context("OpenCode 配置不是合法的 JSON/JSONC")?;
    if !val.is_object() {
        bail!("OpenCode 配置根节点必须是 JSON 对象");
    }
    Ok(val)
}

fn resolve_config_paths(user_home: &Path) -> (PathBuf, PathBuf) {
    let dir = user_home.join(OPENCODE_CONFIG_DIR);
    (dir.join("opencode.jsonc"), dir.join("opencode.json"))
}

fn read_live_config(user_home: &Path) -> Option<(PathBuf, &'static str, String, Value)> {
    let (jsonc_path, json_path) = resolve_config_paths(user_home);
    for (path, key) in [
        (&jsonc_path, CONFIG_JSONC_FILE_KEY),
        (&json_path, CONFIG_FILE_KEY),
    ] {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(val) = parse_config_text(&raw) {
                return Some((path.clone(), key, raw, val));
            }
        }
    }
    None
}

fn valid_provider_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '#' | '"'))
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Derive a deterministic provider id from the base URL host
/// (e.g. `https://api.deepseek.com/v1` -> `deepseek.com`).
/// Derive the OpenCode provider id from a base URL (pure function on
/// non-secret fields; also used by the runtime-settings channel).
pub fn derive_provider_id(base_url: Option<&str>) -> String {
    let host = base_url
        .and_then(|u| Url::parse(u.trim()).ok())
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let cleaned = host
        .to_ascii_lowercase()
        .trim()
        .trim_start_matches("api.")
        .trim_start_matches("www.")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    if cleaned.is_empty() {
        DEFAULT_PROVIDER_ID.to_string()
    } else {
        cleaned
    }
}

/// Resolve the OpenCode provider id for a payload (explicit override wins,
/// otherwise derived from the base URL).
pub fn resolve_provider_id(payload: &SecretPayload) -> String {
    payload
        .provider_options
        .get("opencodeProviderId")
        .and_then(|v| valid_provider_id(v))
        .unwrap_or_else(|| derive_provider_id(payload.base_url.as_deref()))
}

fn parse_model_configs(raw: Option<&String>) -> Vec<(String, Value)> {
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
        let mut entry = Map::new();
        if let Some(name) = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            entry.insert("name".to_string(), Value::String(name.to_string()));
        } else {
            entry.insert("name".to_string(), Value::String(id.to_string()));
        }
        entry.insert(
            "reasoning".to_string(),
            Value::Bool(
                obj.get("reasoning")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
        );
        let input: Vec<Value> = obj
            .get("input")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| Value::String(s.to_string()))
                    .collect()
            })
            .filter(|v: &Vec<Value>| !v.is_empty())
            .unwrap_or_else(|| vec![Value::String("text".to_string())]);
        entry.insert(
            "modalities".to_string(),
            json!({ "input": input, "output": ["text"] }),
        );
        let mut limit = Map::new();
        if let Some(ctx) = obj.get("contextWindow").and_then(Value::as_u64) {
            limit.insert("context".to_string(), Value::from(ctx));
        }
        if let Some(out) = obj.get("maxTokens").and_then(Value::as_u64) {
            limit.insert("output".to_string(), Value::from(out));
        }
        if !limit.is_empty() {
            entry.insert("limit".to_string(), Value::Object(limit));
        }
        if let Some(variants) = obj.get("variants").filter(|v| !v.is_null()) {
            entry.insert("variants".to_string(), variants.clone());
        }
        out.push((id.to_string(), Value::Object(entry)));
    }
    out
}

fn ensure_object<'a>(
    parent: &'a mut Map<String, Value>,
    key: &str,
) -> Result<&'a mut Map<String, Value>> {
    if !parent.get(key).is_some_and(Value::is_object) {
        parent.insert(key.to_string(), Value::Object(Map::new()));
    }
    parent
        .get_mut(key)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("OpenCode config key `{key}` must be a JSON object"))
}

/// Merge payload credentials & model capabilities into an existing OpenCode
/// config root, preserving unrelated keys (theme, `model`, other providers).
fn merge_config_value(existing: Option<&Value>, payload: &SecretPayload) -> Result<Value> {
    let mut root: Value = match existing {
        Some(val) if val.is_object() => val.clone(),
        _ => Value::Object(Map::new()),
    };
    let has_options = payload
        .provider_options
        .keys()
        .any(|k| k.starts_with("opencode") || k == "subagentModel" || k == "subagentModelClear");
    let has_api_bits = payload.api_key.is_some()
        || payload.base_url.is_some()
        || payload.model.is_some()
        || has_options;
    if !has_api_bits {
        return Ok(root);
    }

    let provider_id = resolve_provider_id(payload);
    let root_obj = root
        .as_object_mut()
        .context("OpenCode config root must be a JSON object")?;
    let providers = ensure_object(root_obj, "provider")?;
    let entry = ensure_object(providers, &provider_id)?;

    let npm = payload
        .provider_options
        .get("opencodeNpm")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_OPENCODE_NPM);
    entry.insert("npm".to_string(), Value::String(npm.to_string()));

    let display = payload
        .provider_options
        .get("opencodeDisplayName")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(provider_id.as_str());
    entry.insert("name".to_string(), Value::String(display.to_string()));

    let options = ensure_object(entry, "options")?;
    if let Some(base_url) = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        options.insert("baseURL".to_string(), Value::String(base_url.to_string()));
    }
    if let Some(api_key) = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        options.insert("apiKey".to_string(), Value::String(api_key.to_string()));
    }
    let set_cache_key = payload
        .provider_options
        .get("opencodeSetCacheKey")
        .map(|s| s.trim())
        .unwrap_or("");
    options.insert(
        "setCacheKey".to_string(),
        Value::Bool(set_cache_key != "false"),
    );

    let mut models = parse_model_configs(payload.provider_options.get("opencodeModelConfigs"));
    if models.is_empty() {
        if let Some(model) = payload
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            models.push((
                model.to_string(),
                json!({
                    "name": model,
                    "reasoning": false,
                    "modalities": { "input": ["text"], "output": ["text"] },
                }),
            ));
        }
    }
    if !models.is_empty() {
        let models_obj = ensure_object(entry, "models")?;
        for (id, entry_val) in models {
            models_obj.insert(id, entry_val);
        }
    }

    // Surface the default model as `"<provider_id>/<model_id>"` (OpenCode format).
    if let Some(model) = payload
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(obj) = root.as_object_mut() {
            obj.insert(
                "model".to_string(),
                Value::String(format!("{provider_id}/{model}")),
            );
        }
    }

    // Subagent routing: `small_model` plus the explore/general agent slots.
    // `opencodeSubagentModel` wins over the generic `subagentModel`; a value
    // without a provider prefix is qualified with this payload's provider id.
    // `subagentModelClear` removes the slots instead; other keys of
    // `agent.explore` / `agent.general` stay untouched.
    let subagent_clear = payload
        .provider_options
        .get("subagentModelClear")
        .map(|s| s.trim())
        .is_some_and(|s| s == "true");
    let subagent_model = payload
        .provider_options
        .get("opencodeSubagentModel")
        .or_else(|| payload.provider_options.get("subagentModel"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    if subagent_clear || subagent_model.is_some() {
        let root_obj = root
            .as_object_mut()
            .context("OpenCode config root must be a JSON object")?;
        if subagent_clear {
            root_obj.remove("small_model");
            if let Some(agent) = root_obj.get_mut("agent").and_then(Value::as_object_mut) {
                for slot in ["explore", "general"] {
                    if let Some(entry) = agent.get_mut(slot).and_then(Value::as_object_mut) {
                        entry.remove("model");
                    }
                }
            }
        } else if let Some(m) = subagent_model {
            let qualified = if m.contains('/') {
                m.to_string()
            } else {
                format!("{provider_id}/{m}")
            };
            root_obj.insert("small_model".to_string(), Value::String(qualified.clone()));
            let agent = ensure_object(root_obj, "agent")?;
            for slot in ["explore", "general"] {
                let entry = ensure_object(agent, slot)?;
                entry.insert("model".to_string(), Value::String(qualified.clone()));
            }
        }
    }
    Ok(root)
}

/// Walk `provider.<id>.options.apiKey` entries and return the first non-empty key.
fn extract_first_api_key(val: &Value) -> Option<String> {
    val.get("provider")
        .and_then(Value::as_object)
        .and_then(|providers| {
            for (_, entry) in providers {
                if let Some(key) = entry
                    .get("options")
                    .and_then(|o| o.get("apiKey"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(key.to_string());
                }
            }
            None
        })
}

fn extract_first_base_url(val: &Value) -> Option<String> {
    val.get("provider")
        .and_then(Value::as_object)
        .and_then(|providers| {
            for (_, entry) in providers {
                if let Some(url) = entry
                    .get("options")
                    .and_then(|o| o.get("baseURL"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(url.to_string());
                }
            }
            None
        })
}

fn provider_count(val: &Value) -> usize {
    val.get("provider")
        .and_then(Value::as_object)
        .map(|o| o.len())
        .unwrap_or(0)
}

fn provider_id_names(val: &Value) -> Vec<String> {
    val.get("provider")
        .and_then(Value::as_object)
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default()
}

impl AgentProvider for OpencodeProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let Some((_, key, raw, val)) = read_live_config(user_home) else {
            bail!("未在本机检测到 OpenCode 配置（~/.config/opencode/opencode.json(c)）");
        };

        let mut payload = SecretPayload::default();
        payload.files.insert(key.to_string(), raw);

        payload.api_key = extract_first_api_key(&val);
        payload.base_url = extract_first_base_url(&val);
        if let Some(model) = val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // OpenCode stores the default model as `"<provider_id>/<model_id>"`.
            let model_id = model.rsplit_once('/').map(|(_, m)| m).unwrap_or(model);
            payload.model = Some(model_id.to_string());
        }

        let hint = match payload.api_key.as_deref() {
            Some(k) => format!("OpenCode API Key ({})", mask_secret(k)),
            None => match provider_id_names(&val).first() {
                Some(id) => format!("OpenCode 配置 ({id})"),
                None => "OpenCode 配置".to_string(),
            },
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        vec![jsonc_path, json_path]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        let config_dir = user_home.join(OPENCODE_CONFIG_DIR);
        fs::create_dir_all(&config_dir)
            .with_context(|| format!("failed to create {}", config_dir.display()))?;

        // Snapshot verbatim: `.jsonc` snapshots keep their path, `.json` likewise.
        if let Some(raw) = payload.files.get(CONFIG_JSONC_FILE_KEY) {
            write_snapshot_file(&jsonc_path, raw, true)?;
            touched.push(jsonc_path.clone());
        } else if let Some(raw) = payload.files.get(CONFIG_FILE_KEY) {
            write_snapshot_file(&json_path, raw, true)?;
            touched.push(json_path.clone());
        }

        let has_api_bits = payload.api_key.is_some()
            || payload.base_url.is_some()
            || payload.model.is_some()
            || payload.provider_options.keys().any(|k| {
                k.starts_with("opencode") || k == "subagentModel" || k == "subagentModelClear"
            });
        if has_api_bits {
            let (target_path, existing) = if jsonc_path.exists() {
                let raw = fs::read_to_string(&jsonc_path)?;
                (jsonc_path.clone(), Some(parse_config_text(&raw)?))
            } else if json_path.exists() {
                let raw = fs::read_to_string(&json_path)?;
                (json_path.clone(), Some(parse_config_text(&raw)?))
            } else {
                (json_path.clone(), None)
            };
            let merged = merge_config_value(existing.as_ref(), payload)?;
            let bytes = serde_json::to_vec_pretty(&merged)
                .context("failed to serialize OpenCode config")?;
            atomic_write_file(&target_path, &bytes, true)?;
            touched.push(target_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let xdg_cfg = instance_dir.join("config");
        let opencode_dir = xdg_cfg.join("opencode");
        fs::create_dir_all(&opencode_dir)
            .with_context(|| format!("failed to create {}", opencode_dir.display()))?;

        // Snapshot wins over live config; merge payload on top either way.
        let base = if let Some(raw) = payload
            .files
            .get(CONFIG_JSONC_FILE_KEY)
            .or_else(|| payload.files.get(CONFIG_FILE_KEY))
        {
            let bytes = decode_snapshot_bytes(raw)?;
            parse_config_text(&String::from_utf8_lossy(&bytes)).ok()
        } else {
            read_live_config(user_home).map(|(_, _, _, val)| val)
        };
        let merged = merge_config_value(base.as_ref(), payload)?;
        let config_path = opencode_dir.join("opencode.json");
        let bytes =
            serde_json::to_vec_pretty(&merged).context("failed to serialize OpenCode config")?;
        atomic_write_file(&config_path, &bytes, true)?;

        let mut env = HashMap::new();
        env.insert("XDG_CONFIG_HOME".to_string(), xdg_cfg.display().to_string());
        env.insert(
            "OPENCODE_CONFIG".to_string(),
            config_path.display().to_string(),
        );
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let mut parts = Vec::new();
        if let Some((_, _, _, val)) = read_live_config(user_home) {
            parts.push(format!("{} providers", provider_count(&val)));
            if let Some(k) = extract_first_api_key(&val) {
                parts.push(mask_secret(&k));
            }
        }

        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, parts.join(" · "))
        }
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        let checked_at = now_iso();
        let mut details = HashMap::new();

        if let Some(config_raw) = payload
            .files
            .get(CONFIG_JSONC_FILE_KEY)
            .or_else(|| payload.files.get(CONFIG_FILE_KEY))
        {
            match decode_snapshot_bytes(config_raw)
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .and_then(|text| parse_config_text(&text))
            {
                Ok(val) => {
                    details.insert("authType".to_string(), "OpenCode Config".to_string());
                    if let Some(k) = extract_first_api_key(&val) {
                        details.insert("maskedKey".to_string(), mask_secret(&k));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "OpenCode 配置快照包含有效 API Key".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    if val.as_object().is_some_and(|o| !o.is_empty()) {
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "OpenCode 配置快照结构完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "OpenCode 配置快照缺少 provider / apiKey".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("OpenCode 配置快照解析失败: {e}"),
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
                message: "OpenCode API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 OpenCode API Key 或配置文件".to_string(),
            details,
            checked_at,
        }
    }

    fn apply_runtime_settings_only(
        &self,
        user_home: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        let (jsonc_path, json_path) = resolve_config_paths(user_home);
        // Same target resolution as the auth channel: an existing opencode.jsonc
        // wins, otherwise opencode.json. `provider.*.options.apiKey` keys are
        // never touched (only unrelated top-level slots are written).
        let (target_path, existing) = if jsonc_path.exists() {
            let raw = fs::read_to_string(&jsonc_path)?;
            (jsonc_path, Some(parse_config_text(&raw)?))
        } else if json_path.exists() {
            let raw = fs::read_to_string(&json_path)?;
            (json_path, Some(parse_config_text(&raw)?))
        } else {
            (json_path, None)
        };
        let mut root = existing.unwrap_or_else(|| json!({}));
        let changed = apply_runtime_settings_to_value(&mut root, settings, ctx);
        let is_empty = root.as_object().map(|o| o.is_empty()).unwrap_or(false);
        if !changed && (is_empty || !target_path.exists()) && !target_path.exists() {
            return Ok(Vec::new());
        }
        let bytes =
            serde_json::to_vec_pretty(&root).context("failed to serialize OpenCode config")?;
        atomic_write_file(&target_path, &bytes, true)?;
        Ok(vec![target_path])
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        // prepare_isolated_dir keeps OpenCode config at
        // `<instance_dir>/config/opencode/opencode.json` (XDG layout).
        let config_path = instance_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        let existing = if config_path.exists() {
            let raw = fs::read_to_string(&config_path)?;
            Some(parse_config_text(&raw)?)
        } else {
            None
        };
        let mut root = existing.unwrap_or_else(|| json!({}));
        apply_runtime_settings_to_value(&mut root, settings, ctx);
        let bytes =
            serde_json::to_vec_pretty(&root).context("failed to serialize OpenCode config")?;
        atomic_write_file(&config_path, &bytes, true)?;
        Ok(())
    }
}

/// Merge runtime settings into an OpenCode config root value. Only the
/// panel-managed slots are touched (`model`, `small_model`,
/// `agent.{explore,general}.{model,reasoningEffort}`, `compaction.{auto,reserved}`);
/// `provider.*.options.apiKey` and every unrelated key stay untouched.
/// Returns true when any managed slot changed.
fn apply_runtime_settings_to_value(
    root: &mut Value,
    settings: &ProfileRuntimeSettings,
    ctx: &RuntimeApplyContext,
) -> bool {
    if !root.is_object() {
        *root = json!({});
    }
    let obj = root
        .as_object_mut()
        .expect("OpenCode config root must be a JSON object");
    let mut changed = false;

    let qualify = |model: &str| -> String {
        if model.contains('/') {
            model.to_string()
        } else {
            match ctx.provider_id.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(provider) => format!("{}/{}", provider.trim(), model),
                None => model.to_string(),
            }
        }
    };

    // Default model: written when configured; never deleted (the auth channel
    // also writes `model` on activation and owns the fallback).
    if let Some(model) = settings
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let qualified = qualify(model);
        if obj.get("model").and_then(Value::as_str) != Some(qualified.as_str()) {
            obj.insert("model".to_string(), Value::String(qualified));
            changed = true;
        }
    }

    // Subagent slots: cleared when the setting is unset; other keys of
    // `agent.explore` / `agent.general` stay untouched.
    let sub_model = settings
        .subagent_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let sub_effort = settings
        .subagent_thinking_level
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if sub_model.is_some() || sub_effort.is_some() {
        if let Some(m) = sub_model {
            let qualified = qualify(m);
            if obj.get("small_model").and_then(Value::as_str) != Some(qualified.as_str()) {
                obj.insert("small_model".to_string(), Value::String(qualified));
                changed = true;
            }
        }
        let agent = match ensure_object(obj, "agent") {
            Ok(agent) => agent,
            Err(_) => return changed,
        };
        for slot in ["explore", "general"] {
            let entry = match ensure_object(agent, slot) {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            if let Some(m) = sub_model {
                let qualified = qualify(m);
                if entry.get("model").and_then(Value::as_str) != Some(qualified.as_str()) {
                    entry.insert("model".to_string(), Value::String(qualified));
                    changed = true;
                }
            }
            if let Some(level) = sub_effort {
                if entry.get("reasoningEffort").and_then(Value::as_str) != Some(level) {
                    entry.insert(
                        "reasoningEffort".to_string(),
                        Value::String(level.to_string()),
                    );
                    changed = true;
                }
            }
        }
    }
    if sub_model.is_none() || sub_effort.is_none() {
        if sub_model.is_none() {
            if obj.remove("small_model").is_some() {
                changed = true;
            }
        }
        if let Some(agent) = obj.get_mut("agent").and_then(Value::as_object_mut) {
            for slot in ["explore", "general"] {
                let Some(entry) = agent.get_mut(slot).and_then(Value::as_object_mut) else {
                    continue;
                };
                if sub_model.is_none() && entry.remove("model").is_some() {
                    changed = true;
                }
                if sub_effort.is_none() && entry.remove("reasoningEffort").is_some() {
                    changed = true;
                }
            }
        }
    }

    // Compaction: `auto` follows the toggle; `reserved` derives from the
    // trigger cap against the main model's context window (1M default).
    let comp_actionable = settings.auto_compact_enabled.is_some()
        || settings.auto_compact_trigger_tokens.is_some()
        || obj.contains_key("compaction");
    // Y2: 面板无表态（None）时清掉历史 `auto: false` 残留的标记。
    let mut removed_stale_auto = false;
    if comp_actionable {
        let compaction = match ensure_object(obj, "compaction") {
            Ok(comp) => comp,
            Err(_) => return changed,
        };
        if let Some(enabled) = settings.auto_compact_enabled {
            if compaction.get("auto").and_then(Value::as_bool) != Some(enabled) {
                compaction.insert("auto".to_string(), Value::Bool(enabled));
                changed = true;
            }
        } else if compaction.get("auto").and_then(Value::as_bool) == Some(false) {
            // Y2: 仅在原值恰为 false 时清理（true/缺省不动），OpenCode
            // 默认语义 = 键缺席，历史 false 不再每轮重写。
            compaction.remove("auto");
            changed = true;
            removed_stale_auto = true;
        }
        match settings.auto_compact_trigger_tokens {
            Some(trigger) => {
                let window = settings
                    .default_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .and_then(|m| ctx.model_windows.get(m).copied())
                    .unwrap_or(1_000_000);
                let reserved = window
                    .saturating_sub(trigger)
                    .max(super::pi::PI_MIN_RESERVE_TOKENS);
                if compaction.get("reserved").and_then(Value::as_u64) != Some(reserved) {
                    compaction.insert("reserved".to_string(), Value::from(reserved));
                    changed = true;
                }
            }
            None => {
                if compaction.remove("reserved").is_some() {
                    changed = true;
                }
            }
        }
    }

    // Y2: 清理后 `compaction` 变成空对象则一并移除（compaction 借用已随
    // 上一块结束，此处可安全改写 obj）。
    if removed_stale_auto
        && obj
            .get("compaction")
            .and_then(Value::as_object)
            .is_some_and(|m| m.is_empty())
    {
        obj.remove("compaction");
        changed = true;
    }

    // Stage-028 S1 `enabled_models` channel: in-place sync of the existing
    // `provider.<id>.models` object. Strictly conditional: only on a
    // third-party API profile with a non-empty `enabledModels` snapshot AND
    // an already-present `provider.<id>` node — the provider is never
    // created and `options.apiKey` / `options.baseURL` are never touched.
    // Existing keys keep their full original object; new keys get the
    // canonical minimal entry (`name`, `limit.context` only for a non-zero
    // window); keys absent from the snapshot are removed; key order follows
    // the snapshot.
    if let Some(enabled) = settings.enabled_models.as_ref().filter(|enabled| {
        !enabled.is_empty()
            && ctx.is_third_party_api
            && ctx
                .provider_id
                .as_deref()
                .map(str::trim)
                .is_some_and(|id| !id.is_empty())
    }) {
        let provider_id = ctx
            .provider_id
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        if let Some(entry) = obj
            .get_mut("provider")
            .and_then(Value::as_object_mut)
            .and_then(|providers| providers.get_mut(provider_id))
            .and_then(Value::as_object_mut)
        {
            let existing_models = entry
                .get("models")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut rebuilt = Map::new();
            for option in enabled {
                let id = option.id.trim();
                if id.is_empty() || rebuilt.contains_key(id) {
                    continue;
                }
                if let Some(original) = existing_models.get(id) {
                    rebuilt.insert(id.to_string(), original.clone());
                } else {
                    let mut new_entry = Map::new();
                    new_entry.insert(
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
                    if let Some(window) = option.context_window.filter(|window| *window > 0) {
                        new_entry.insert("limit".to_string(), json!({ "context": window }));
                    }
                    rebuilt.insert(id.to_string(), Value::Object(new_entry));
                }
            }
            if rebuilt != existing_models {
                entry.insert("models".to_string(), Value::Object(rebuilt));
                changed = true;
            }
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RuntimeModelOption;
    use tempfile::tempdir;

    fn write_jsonc(home: &Path, content: &str) {
        let dir = home.join(".config").join("opencode");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("opencode.jsonc"), content).unwrap();
    }

    #[test]
    fn strip_json_comments_preserves_strings_and_blocks() {
        let raw = r#"{
        // line comment with "quotes" inside
        "url": "https://x.test/a//b", /* block
            comment */ "c": "*/ not a comment", "d": "esc \" quote // here",
        "e": 1,
        }"#;
        let stripped = strip_json_comments(raw);
        let val: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(val["url"], "https://x.test/a//b");
        assert_eq!(val["c"], "*/ not a comment");
        assert_eq!(val["d"], "esc \" quote // here");
        assert_eq!(val["e"], 1);
        assert!(!stripped.contains("line comment"));
        assert!(!stripped.contains("comment */"));
    }

    #[test]
    fn opencode_apply_accumulates_provider_and_preserves_existing_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            // user theme and default model must survive
            "theme": "dark",
            "model": "old-provider/old-model",
            "provider": {
                "old": {
                    "npm": "@ai-sdk/old",
                    "options": { "apiKey": "old-key-123456" }
                }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert(
            "opencodeModelConfigs".into(),
            r#"[{"id":"glm-5.4","name":"GLM 5.4","reasoning":true,"input":["text","image"],"contextWindow":1048576,"maxTokens":131072,"variants":{"high":{"reasoning_effort":"high"}}},{"id":"glm-5.3-flash"}]"#.into(),
        );
        provider_options.insert("opencodeDisplayName".into(), "Zhipu GLM".into());
        let payload = SecretPayload {
            api_key: Some("sk-zhipu-12345678".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };

        let provider = OpencodeProvider;
        let touched = provider.apply_to_default(&home, &payload).unwrap();
        let jsonc_path = home.join(".config/opencode/opencode.jsonc");
        // Payload carries no `files` snapshot, so only the merge touch fires.
        assert_eq!(touched, vec![jsonc_path.clone()]);

        let raw = fs::read_to_string(&jsonc_path).unwrap();
        let val = parse_config_text(&raw).unwrap();

        // Unrelated keys survive the JSONC comment-stripping merge.
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        let old = &val["provider"]["old"];
        assert_eq!(old["npm"], "@ai-sdk/old");
        assert_eq!(old["options"]["apiKey"], "old-key-123456");

        let entry = &val["provider"]["open-bigmodel-cn"];
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "Zhipu GLM");
        assert_eq!(
            entry["options"]["baseURL"],
            "https://open.bigmodel.cn/api/coding/paas/v4"
        );
        assert_eq!(entry["options"]["apiKey"], "sk-zhipu-12345678");
        assert_eq!(entry["options"]["setCacheKey"], true);

        let glm54 = &entry["models"]["glm-5.4"];
        assert_eq!(glm54["name"], "GLM 5.4");
        assert_eq!(glm54["reasoning"], true);
        assert_eq!(glm54["modalities"]["input"][0], "text");
        assert_eq!(glm54["modalities"]["input"][1], "image");
        assert_eq!(glm54["modalities"]["output"][0], "text");
        assert_eq!(glm54["limit"]["context"], 1048576);
        assert_eq!(glm54["limit"]["output"], 131072);
        assert_eq!(glm54["variants"]["high"]["reasoning_effort"], "high");
        // Second configured model with defaults filled in.
        assert_eq!(entry["models"]["glm-5.3-flash"]["reasoning"], false);
        assert_eq!(
            entry["models"]["glm-5.3-flash"]["modalities"]["input"][0],
            "text"
        );

        // Re-apply with a second vendor must keep the first provider entry.
        let payload2 = SecretPayload {
            api_key: Some("sk-deepseek-87654321".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-flash".into()),
            ..Default::default()
        };
        provider.apply_to_default(&home, &payload2).unwrap();
        let val2 = parse_config_text(&fs::read_to_string(&jsonc_path).unwrap()).unwrap();
        assert_eq!(
            val2["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-zhipu-12345678"
        );
        assert_eq!(
            val2["provider"]["deepseek-com"]["options"]["apiKey"],
            "sk-deepseek-87654321"
        );
        assert_eq!(val2["theme"], "dark");
    }

    #[test]
    fn opencode_defaults_write_main_model_and_respect_options() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        let payload = SecretPayload {
            api_key: Some("sk-opencode-111111".into()),
            base_url: Some("https://opencode.ai/zen/v1".into()),
            model: Some("gpt-6-sol".into()),
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();
        let raw = fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();
        let entry = &val["provider"]["opencode-ai"];
        assert_eq!(entry["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(entry["name"], "opencode-ai");
        assert_eq!(entry["options"]["setCacheKey"], true);
        assert_eq!(entry["models"]["gpt-6-sol"]["name"], "gpt-6-sol");
        assert_eq!(entry["models"]["gpt-6-sol"]["reasoning"], false);
        assert_eq!(
            entry["models"]["gpt-6-sol"]["modalities"]["output"][0],
            "text"
        );
        assert_eq!(val["model"], "opencode-ai/gpt-6-sol");

        let mut opts = HashMap::new();
        opts.insert("opencodeSetCacheKey".into(), "false".into());
        opts.insert("opencodeProviderId".into(), "zen_go".into());
        let payload_off = SecretPayload {
            api_key: Some("sk-opencode-222222".into()),
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            model: Some("kimi-k3.1-pro".into()),
            provider_options: opts,
            ..Default::default()
        };
        OpencodeProvider
            .apply_to_default(&home, &payload_off)
            .unwrap();
        let val2: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        let go_entry = &val2["provider"]["zen_go"];
        assert_eq!(go_entry["options"]["setCacheKey"], false);
        assert_eq!(go_entry["name"], "zen_go");
        assert!(val2["provider"]["opencode-ai"].is_object());
    }

    #[test]
    fn opencode_isolated_dir_sets_xdg_and_opencode_config_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(&home, r#"{ "theme": "dark" }"#);
        let payload = SecretPayload {
            api_key: Some("sk-isolated-9999".into()),
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("test-model".into()),
            ..Default::default()
        };

        let inst_dir = tmp.path().join("inst-opencode");
        let env = OpencodeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let xdg = inst_dir.join("config");
        let cfg = inst_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        assert_eq!(
            env.get("XDG_CONFIG_HOME").map(String::as_str),
            Some(xdg.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("OPENCODE_CONFIG").map(String::as_str),
            Some(cfg.to_string_lossy().as_ref())
        );

        let val: Value = serde_json::from_str(&fs::read_to_string(&cfg).unwrap()).unwrap();
        // Host `api.example.com` derives id `example-com` (non [A-Za-z0-9_-]
        // chars, incl. dots, map to `-`), same convention as `bigmodel-cn`.
        assert_eq!(
            val["provider"]["example-com"]["options"]["apiKey"],
            "sk-isolated-9999"
        );
        // Live theme is carried into the isolated config, but the host file stays untouched.
        assert_eq!(val["theme"], "dark");
        assert!(
            fs::read_to_string(home.join(".config/opencode/opencode.jsonc"))
                .unwrap()
                .contains("dark")
        );
    }

    #[test]
    fn opencode_missing_api_key_reports_error() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let payload = SecretPayload::default();
        let check = OpencodeProvider.check_payload(&payload);
        assert!(!check.ok);
        assert_eq!(check.status, "error");
        assert!(check.message.contains("API Key"));
        assert!(check.message.contains("OpenCode"));

        let (detected, summary) = OpencodeProvider.detect_live_summary(&home);
        assert!(!detected);
        assert_eq!(summary, "未检测到默认鉴权");

        // Empty payload has nothing to write: apply must not create any config file.
        let touched = OpencodeProvider.apply_to_default(&home, &payload).unwrap();
        assert!(touched.is_empty());
        assert!(!home.join(".config/opencode/opencode.json").exists());
    }

    #[test]
    fn opencode_capture_live_reads_jsonc_strips_comments_and_masks_key() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            // opencode zen config
            "theme": "opencode",
            "model": "zen/claude-sonnet-5-5",
            "provider": {
                "zen": {
                    "npm": "@ai-sdk/openai-compatible",
                    "options": {
                        "baseURL": "https://opencode.ai/zen/v1",
                        "apiKey": "sk-zen-live-token-42",
                        "setCacheKey": true
                    }
                }
            }
        }"#,
        );

        let (payload, hint) = OpencodeProvider.capture_live(&home).unwrap();
        assert_eq!(payload.api_key.as_deref(), Some("sk-zen-live-token-42"));
        assert_eq!(
            payload.base_url.as_deref(),
            Some("https://opencode.ai/zen/v1")
        );
        assert_eq!(payload.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(payload.files.contains_key(CONFIG_JSONC_FILE_KEY));
        assert!(hint.contains("sk"));
        assert!(hint.contains("..."));

        let check = OpencodeProvider.check_payload(&payload);
        assert!(check.ok);
        assert_eq!(check.status, "valid");

        let (detected, summary) = OpencodeProvider.detect_live_summary(&home);
        assert!(detected);
        assert!(summary.contains("1 providers"));

        // Import the captured payload into a fresh home: the `.jsonc` snapshot
        // is restored to its original path (comments preserved verbatim) and
        // the merged update lands in that same `.jsonc` — no plain `.json`.
        let home2 = tmp.path().join("home2");
        let home2_jsonc = home2.join(".config/opencode/opencode.jsonc");
        OpencodeProvider.apply_to_default(&home2, &payload).unwrap();
        assert!(!home2.join(".config/opencode/opencode.json").exists());
        let val = parse_config_text(&fs::read_to_string(&home2_jsonc).unwrap()).unwrap();
        // The snapshot's original `zen` provider entry survives the merge.
        assert_eq!(
            val["provider"]["zen"]["options"]["apiKey"],
            "sk-zen-live-token-42"
        );
        // Default model is surfaced as `<derived_provider_id>/<model_id>`
        // (`opencode.ai` host -> `opencode-ai`), same as the apply test above.
        assert_eq!(val["model"], "opencode-ai/claude-sonnet-5-5");
    }

    #[test]
    fn opencode_subagent_model_writes_small_model_and_agent_slots() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "theme": "dark",
            "agent": {
                "explore": { "description": "fast explore", "model": "old/explore" },
                "general": { "description": "general agent", "prompt": "be nice" }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert("opencodeSubagentModel".into(), "glm-5.3-flash".into());
        let payload = SecretPayload {
            api_key: Some("sk-oc-sub-1000".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();

        let val = parse_config_text(
            &fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["small_model"], "open-bigmodel-cn/glm-5.3-flash");
        assert_eq!(
            val["agent"]["explore"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        assert_eq!(
            val["agent"]["general"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        // Other keys of agent.explore / agent.general must survive.
        assert_eq!(val["agent"]["explore"]["description"], "fast explore");
        assert_eq!(val["agent"]["general"]["description"], "general agent");
        assert_eq!(val["agent"]["general"]["prompt"], "be nice");
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");

        // Generic fallback key `subagentModel`; a value that already carries a
        // provider prefix stays verbatim (no double qualification).
        let tmp2 = tempdir().unwrap();
        let home2 = tmp2.path().join("home");
        let mut generic = HashMap::new();
        generic.insert("subagentModel".into(), "zhipu/glm-5.3-flash".into());
        let payload2 = SecretPayload {
            api_key: Some("sk-oc-sub-1001".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-chat".into()),
            provider_options: generic,
            ..Default::default()
        };
        OpencodeProvider
            .apply_to_default(&home2, &payload2)
            .unwrap();
        let val2 = parse_config_text(
            &fs::read_to_string(home2.join(".config/opencode/opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val2["small_model"], "zhipu/glm-5.3-flash");
        assert_eq!(val2["agent"]["explore"]["model"], "zhipu/glm-5.3-flash");
        assert_eq!(val2["agent"]["general"]["model"], "zhipu/glm-5.3-flash");
    }

    #[test]
    fn opencode_subagent_model_clear_removes_small_model_and_agent_models() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "small_model": "open-bigmodel-cn/glm-5.3-flash",
            "agent": {
                "explore": { "description": "keep me", "model": "old" },
                "general": { "model": "old" }
            },
        }"#,
        );

        let mut provider_options = HashMap::new();
        provider_options.insert("subagentModelClear".into(), "true".into());
        let payload = SecretPayload {
            api_key: Some("sk-oc-clear-1002".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.4".into()),
            provider_options,
            ..Default::default()
        };
        OpencodeProvider.apply_to_default(&home, &payload).unwrap();

        let val = parse_config_text(
            &fs::read_to_string(home.join(".config/opencode/opencode.jsonc")).unwrap(),
        )
        .unwrap();
        assert!(val.get("small_model").is_none());
        assert!(val["agent"]["explore"].get("model").is_none());
        assert!(val["agent"]["general"].get("model").is_none());
        // Non-model keys of the agent slots must survive the clear.
        assert_eq!(val["agent"]["explore"]["description"], "keep me");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
    }

    #[test]
    fn opencode_runtime_settings_writes_slots_and_preserves_api_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let cfg_dir = home.join(".config").join("opencode");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("opencode.json"),
            r#"{"theme":"dark","model":"open-bigmodel-cn/glm-5.4","provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-oc-keep","baseURL":"https://keep.test"}}},"agent":{"explore":{"description":"keep me"},"plan":{"model":"untouched"}}}"#,
        )
        .unwrap();
        let stamp = |p: &Path| fs::read_to_string(p).unwrap_or_default();
        let json_before = stamp(&cfg_dir.join("opencode.json"));

        let settings = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            subagent_model: Some("open-bigmodel-cn/glm-5.3-flash".into()),
            subagent_thinking_level: Some("high".into()),
            auto_compact_enabled: Some(true),
            auto_compact_trigger_tokens: Some(600_000),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::from([("glm-5.4".to_string(), 1_048_576)]),
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![cfg_dir.join("opencode.json")]);

        let val: Value = serde_json::from_str(&stamp(&cfg_dir.join("opencode.json"))).unwrap();
        assert_eq!(val["theme"], "dark");
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        assert_eq!(val["small_model"], "open-bigmodel-cn/glm-5.3-flash");
        assert_eq!(
            val["agent"]["explore"]["model"],
            "open-bigmodel-cn/glm-5.3-flash"
        );
        assert_eq!(val["agent"]["explore"]["reasoningEffort"], "high");
        assert_eq!(val["agent"]["general"]["reasoningEffort"], "high");
        assert_eq!(val["agent"]["plan"]["model"], "untouched");
        assert_eq!(val["compaction"]["auto"], true);
        assert_eq!(val["compaction"]["reserved"], 448_576);
        // AT2 red line: provider API keys survive byte-identical in value.
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-oc-keep"
        );

        // Unset slots are cleared; other agent/compaction keys survive.
        let cleared = ProfileRuntimeSettings::default();
        OpencodeProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(&stamp(&cfg_dir.join("opencode.json"))).unwrap();
        assert!(val.get("small_model").is_none());
        assert!(val["agent"]["explore"].get("model").is_none());
        assert!(val["agent"]["explore"].get("reasoningEffort").is_none());
        assert_eq!(val["agent"]["explore"]["description"], "keep me");
        // `model` has no None-delete semantics (auth channel owns the fallback).
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
        assert_eq!(val["compaction"]["auto"], true);
        assert!(val["compaction"].get("reserved").is_none());
        assert!(json_before.contains("sk-oc-keep"));

        // Isolated dir: XDG layout target.
        let inst_dir = tmp.path().join("inst-oc-rt");
        OpencodeProvider
            .apply_runtime_settings_to_isolated_dir(
                &inst_dir,
                &ProfileRuntimeSettings {
                    default_model: Some("glm-5.4".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value = serde_json::from_str(
            &fs::read_to_string(
                inst_dir
                    .join("config")
                    .join("opencode")
                    .join("opencode.json"),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(val["model"], "open-bigmodel-cn/glm-5.4");
    }

    // Y2 回归：面板无表态（autoCompactEnabled=None）时，历史
    // `compaction.auto: false` 被清理（仅 false；true/缺省不动），
    // 非托管兄弟键保留，清成空对象后 `compaction` 整键移除。
    #[test]
    fn opencode_runtime_settings_none_cleans_stale_compaction_auto_false() {
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
        };

        // ① 历史 false 被清理；非托管兄弟键保留（reserved 为面板托管键，
        // None 下的移除是既有语义，不在本断言范围）。
        let mut root = json!({"compaction":{"auto":false,"keepRecentTurns":5},"model":"m"});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root["compaction"].get("auto").is_none());
        assert_eq!(root["compaction"]["keepRecentTurns"], 5);
        assert_eq!(root["model"], "m");

        // ② 清理后 compaction 变空对象 → 整键移除。
        let mut root = json!({"compaction":{"auto":false}});
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert!(root.get("compaction").is_none());

        // ③ 原值 true 不动（无变更）。
        let mut root = json!({"compaction":{"auto":true}});
        assert!(!apply_runtime_settings_to_value(
            &mut root,
            &ProfileRuntimeSettings::default(),
            &ctx
        ));
        assert_eq!(root["compaction"]["auto"], true);

        // ④ 面板显式 Some(false) 仍写 auto=false（面板表态优先，不清理）。
        let mut root = json!({"compaction":{"auto":true}});
        let explicit_off = ProfileRuntimeSettings {
            auto_compact_enabled: Some(false),
            ..Default::default()
        };
        assert!(apply_runtime_settings_to_value(
            &mut root,
            &explicit_off,
            &ctx
        ));
        assert_eq!(root["compaction"]["auto"], false);
    }

    #[test]
    fn opencode_runtime_settings_enabled_models_syncs_provider_models_in_place() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_jsonc(
            &home,
            r#"{
            "theme": "dark",
            "provider": {
                "open-bigmodel-cn": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Zhipu",
                    "options": { "apiKey": "sk-oc-keep", "baseURL": "https://keep.test" },
                    "models": {
                        "glm-5.4": { "name": "GLM 5.4", "reasoning": true, "modalities": { "input": ["text", "image"], "output": ["text"] }, "variants": { "high": { "reasoning_effort": "high" } } },
                        "glm-old": { "name": "Old", "limit": { "context": 128000 } }
                    }
                },
                "other-provider": { "options": { "apiKey": "sk-other" } }
            },
        }"#,
        );
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
        };
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "glm-5.4".into(),
                    ..Default::default()
                },
                RuntimeModelOption {
                    id: "glm-new".into(),
                    name: Some("GLM New".into()),
                    context_window: Some(250_000),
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
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let jsonc_path = home.join(".config/opencode/opencode.jsonc");
        assert_eq!(touched, vec![jsonc_path.clone()]);

        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        let provider = &val["provider"]["open-bigmodel-cn"];
        // Auth siblings stay untouched.
        assert_eq!(provider["options"]["apiKey"], "sk-oc-keep");
        assert_eq!(provider["options"]["baseURL"], "https://keep.test");
        assert_eq!(provider["npm"], "@ai-sdk/openai-compatible");
        assert_eq!(
            val["provider"]["other-provider"]["options"]["apiKey"],
            "sk-other"
        );
        assert_eq!(val["theme"], "dark");
        let models = provider["models"].as_object().unwrap();
        assert_eq!(models.len(), 3);
        // Existing key keeps its FULL original object (variants / modalities).
        assert_eq!(models["glm-5.4"]["name"], "GLM 5.4");
        assert_eq!(
            models["glm-5.4"]["variants"]["high"]["reasoning_effort"],
            "high"
        );
        assert_eq!(
            models["glm-5.4"]["modalities"]["input"],
            serde_json::json!(["text", "image"])
        );
        // New keys get the canonical minimal entry; a 0 window writes no limit.
        assert_eq!(models["glm-new"]["name"], "GLM New");
        assert_eq!(models["glm-new"]["limit"]["context"], 250_000);
        assert_eq!(models["glm-zero"]["name"], "GLM Zero");
        assert!(models["glm-zero"].get("limit").is_none());
        // glm-old is removed from the snapshot.
        assert!(models.get("glm-old").is_none());

        // Idempotent re-apply: identical snapshot → identical content (the
        // existing-file path always rewrites, stage-027 behavior).
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]
                .as_object()
                .unwrap()
                .len(),
            3
        );

        // Strict gate: provider node missing in the config → models untouched
        // (re-seed the original file first: the existing-file path rewrites).
        fs::write(
            &jsonc_path,
            r#"{"provider":{"other-provider":{"options":{"apiKey":"sk-other"},"models":{"keep":{"name":"Keep"}}}},"theme":"dark"}"#,
        )
        .unwrap();
        let missing_ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("absent-provider".into()),
            model_windows: HashMap::new(),
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &missing_ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["other-provider"]["models"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            val["provider"]["other-provider"]["models"]["keep"]["name"],
            "Keep"
        );
        assert!(val["provider"].get("absent-provider").is_none());

        // Strict gate: official OAuth profile → models untouched.
        fs::write(
            &jsonc_path,
            r#"{"provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-oc-keep"},"models":{"keep":{"name":"Keep"}}}},"theme":"dark"}"#,
        )
        .unwrap();
        let official_ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
        };
        let touched = OpencodeProvider
            .apply_runtime_settings_only(&home, &settings, &official_ctx)
            .unwrap();
        assert_eq!(touched, vec![jsonc_path.clone()]);
        let val: Value = serde_json::from_str(&strip_json_comments(
            &fs::read_to_string(&jsonc_path).unwrap(),
        ))
        .unwrap();
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["models"]["keep"]["name"],
            "Keep"
        );
        assert_eq!(
            val["provider"]["open-bigmodel-cn"]["options"]["apiKey"],
            "sk-oc-keep"
        );

        // Strict gate: no config file at all → nothing is created.
        let fresh = tempdir().unwrap();
        let touched = OpencodeProvider
            .apply_runtime_settings_only(fresh.path(), &settings, &ctx)
            .unwrap();
        assert!(touched.is_empty());
        assert!(!fresh
            .path()
            .join(".config")
            .join("opencode")
            .join("opencode.json")
            .exists());
    }

    #[test]
    fn opencode_isolated_dir_syncs_enabled_models_object() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-oc-enabled");
        let config_path = inst_dir
            .join("config")
            .join("opencode")
            .join("opencode.json");
        fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        fs::write(
            &config_path,
            r#"{"provider":{"open-bigmodel-cn":{"options":{"apiKey":"sk-iso-keep"},"models":{"glm-old":{"name":"Old"}}}}}"#,
        )
        .unwrap();
        let settings = ProfileRuntimeSettings {
            enabled_models: Some(vec![RuntimeModelOption {
                id: "glm-5.4".into(),
                name: Some("GLM 5.4".into()),
                context_window: Some(1_048_576),
                reasoning_levels: None,
            }]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: Some("open-bigmodel-cn".into()),
            model_windows: HashMap::new(),
        };
        OpencodeProvider
            .apply_runtime_settings_to_isolated_dir(&inst_dir, &settings, &ctx)
            .unwrap();
        let val: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
        let provider = &val["provider"]["open-bigmodel-cn"];
        assert_eq!(provider["options"]["apiKey"], "sk-iso-keep");
        let models = provider["models"].as_object().unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models["glm-5.4"]["name"], "GLM 5.4");
        assert_eq!(models["glm-5.4"]["limit"]["context"], 1_048_576);
        assert!(models.get("glm-old").is_none());
    }
}
