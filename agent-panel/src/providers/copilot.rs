use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic,
    write_snapshot_file, AgentProvider,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

pub const CONFIG_FILE_KEY: &str = "config.json";
pub const MCP_CONFIG_FILE_KEY: &str = "mcp-config.json";
pub const OAUTH_FILE_KEY: &str = "oauth_token.json";
pub const PROVIDERS_FILE_KEY: &str = "providers.json";
/// Legacy env-var BYOK variables: they shadow `providers.json`, so BYOK
/// isolated launches unset them (empty value => launch script `unset`).
pub const LEGACY_PROVIDER_ENV_KEYS: &[&str] = &[
    "COPILOT_PROVIDER_NAME",
    "COPILOT_PROVIDER_TYPE",
    "COPILOT_PROVIDER_WIRE_API",
    "COPILOT_PROVIDER_BASE_URL",
    "COPILOT_PROVIDER_API_KEY",
    "COPILOT_PROVIDER_MODEL",
];

pub struct CopilotProvider;

impl CopilotProvider {
    pub fn extract_token_from_oauth(val: &Value) -> Option<String> {
        val.get("github_token")
            .or_else(|| val.get("oauth_token"))
            .or_else(|| val.get("access_token"))
            .or_else(|| val.get("token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn extract_token_from_config(val: &Value) -> Option<String> {
        val.get("github_token")
            .or_else(|| val.get("oauth_token"))
            .or_else(|| val.get("token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn extract_hint_from_oauth(bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        let login = val
            .get("login")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let email = val
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (login, email) {
            (Some(l), Some(e)) => Some(format!("{l} ({e})")),
            (Some(l), None) => Some(format!("@{l}")),
            (None, Some(e)) => Some(e.to_string()),
            (None, None) => Self::extract_token_from_oauth(&val).map(|t| mask_secret(&t)),
        }
    }

    pub fn extract_hint_from_config(bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        if let Some(users) = val.get("logged_in_users").and_then(Value::as_array) {
            if let Some(login) = users
                .first()
                .and_then(|u| u.get("login").or_else(|| u.get("host")))
                .and_then(Value::as_str)
            {
                return Some(format!("Copilot ({login})"));
            }
        }
        Self::extract_token_from_config(&val).map(|t| format!("Copilot ({})", mask_secret(&t)))
    }

    fn resolve_token(payload: &SecretPayload) -> Option<String> {
        if let Some(raw) = payload.files.get(OAUTH_FILE_KEY) {
            if let Ok(bytes) = decode_snapshot_bytes(raw) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(tok) = Self::extract_token_from_oauth(&val) {
                        return Some(tok);
                    }
                }
            }
        }
        if let Some(raw) = payload.files.get(CONFIG_FILE_KEY) {
            if let Ok(bytes) = decode_snapshot_bytes(raw) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(tok) = Self::extract_token_from_config(&val) {
                        return Some(tok);
                    }
                }
            }
        }
        payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    fn merge_config_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
        let mut root: Value = match existing {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(bytes)
                .context("existing Copilot config.json is not valid JSON")?,
            _ => json!({}),
        };
        if let Some(snap_raw) = payload.files.get(CONFIG_FILE_KEY) {
            let bytes = decode_snapshot_bytes(snap_raw)?;
            if let Ok(snap_val) = serde_json::from_slice::<Value>(&bytes) {
                if let (Some(dst), Some(src)) = (root.as_object_mut(), snap_val.as_object()) {
                    for (k, v) in src {
                        dst.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        if let Some(obj) = root.as_object_mut() {
            if let Some(model) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("model".to_string(), Value::String(model.to_string()));
            }
        }
        serde_json::to_vec_pretty(&root).context("failed to serialize Copilot config.json")
    }

    /// BYOK provider id: explicit `copilotProviderId` option wins, otherwise
    /// derive a slug from the base URL host. `None` = pure GitHub Token mode.
    fn byok_provider_id(payload: &SecretPayload) -> Option<String> {
        if let Some(id) = payload
            .provider_options
            .get("copilotProviderId")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && s.len() <= 64 && !s.chars().any(|c| c.is_control()))
        {
            return Some(id.to_string());
        }
        let host = payload
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_string))?
            .to_ascii_lowercase();
        let cleaned: String = host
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
            .collect();
        let cleaned = cleaned.trim_matches('-').to_string();
        (!cleaned.is_empty()).then_some(cleaned)
    }

    fn parse_copilot_model_configs(raw: Option<&String>) -> Vec<(String, Value)> {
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
            entry.insert("id".to_string(), Value::String(id.to_string()));
            if let Some(name) = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert("name".to_string(), Value::String(name.to_string()));
            }
            if let Some(ctx) = obj.get("maxContextWindowTokens").and_then(Value::as_u64) {
                entry.insert("maxContextWindowTokens".to_string(), Value::from(ctx));
            }
            if let Some(out) = obj.get("maxOutputTokens").and_then(Value::as_u64) {
                entry.insert("maxOutputTokens".to_string(), Value::from(out));
            }
            out.push((id.to_string(), Value::Object(entry)));
        }
        out
    }

    /// BYOK `providers.json` (whitelist fields only). Returns `None` when the
    /// profile is pure GitHub Token mode (no base_url and no copilotProviderId):
    /// existing behavior stays zero-regression in that case.
    fn merge_providers_json(
        existing: Option<&[u8]>,
        payload: &SecretPayload,
    ) -> Result<Option<Vec<u8>>> {
        let Some(provider_id) = Self::byok_provider_id(payload) else {
            return Ok(None);
        };

        let mut root: Value = match existing {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(bytes)
                .context("existing Copilot providers.json is not valid JSON")?,
            _ => json!({}),
        };
        if !root.is_object() {
            root = json!({});
        }
        let obj = root.as_object_mut().expect("providers.json root is object");

        let providers_arr = obj
            .entry("providers")
            .or_insert_with(|| Value::Array(Vec::new()));
        if !providers_arr.is_array() {
            *providers_arr = Value::Array(Vec::new());
        }
        if let Some(arr) = providers_arr.as_array_mut() {
            let mut entry = Map::new();
            entry.insert("name".to_string(), Value::String(provider_id.clone()));
            let provider_type = payload
                .provider_options
                .get("copilotProviderType")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("openai");
            entry.insert("type".to_string(), Value::String(provider_type.to_string()));
            if let Some(wire_api) = payload
                .provider_options
                .get("copilotWireApi")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                entry.insert("wireApi".to_string(), Value::String(wire_api.to_string()));
            }
            if let Some(base_url) = payload
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert("baseUrl".to_string(), Value::String(base_url.to_string()));
            }
            if let Some(api_key) = payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                entry.insert("apiKey".to_string(), Value::String(api_key.to_string()));
            }
            if let Some(slot) = arr
                .iter_mut()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(provider_id.as_str()))
            {
                *slot = Value::Object(entry);
            } else {
                arr.push(Value::Object(entry));
            }
        }

        let models_arr = obj
            .entry("models")
            .or_insert_with(|| Value::Array(Vec::new()));
        if !models_arr.is_array() {
            *models_arr = Value::Array(Vec::new());
        }
        if let Some(arr) = models_arr.as_array_mut() {
            // Replace this provider's model set (keeps narrowing consistent);
            // entries of other providers accumulate untouched.
            arr.retain(|m| {
                m.get("provider").and_then(Value::as_str) != Some(provider_id.as_str())
            });
            let mut desired = Self::parse_copilot_model_configs(
                payload.provider_options.get("copilotModelConfigs"),
            );
            if desired.is_empty() {
                if let Some(model) = payload
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let mut entry = Map::new();
                    entry.insert("id".to_string(), Value::String(model.to_string()));
                    desired.push((model.to_string(), Value::Object(entry)));
                }
            }
            for (_id, mut entry) in desired {
                if let Some(e) = entry.as_object_mut() {
                    e.insert(
                        "provider".to_string(),
                        Value::String(provider_id.clone()),
                    );
                }
                arr.push(entry);
            }
        }

        let serialized = serde_json::to_vec_pretty(&root)
            .context("failed to serialize Copilot providers.json")?;
        Ok(Some(serialized))
    }
}

impl AgentProvider for CopilotProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let copilot_dir = user_home.join(".copilot");
        let config_path = copilot_dir.join("config.json");
        let mcp_path = copilot_dir.join("mcp-config.json");
        let oauth_path = copilot_dir.join(OAUTH_FILE_KEY);

        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        if oauth_path.exists() {
            let bytes = fs::read(&oauth_path)
                .with_context(|| format!("failed to read {}", oauth_path.display()))?;
            if let Some(h) = Self::extract_hint_from_oauth(&bytes) {
                hints.push(h);
            }
            payload
                .files
                .insert(OAUTH_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if config_path.exists() {
            let bytes = fs::read(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?;
            if hints.is_empty() {
                if let Some(h) = Self::extract_hint_from_config(&bytes) {
                    hints.push(h);
                }
            }
            payload
                .files
                .insert(CONFIG_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if mcp_path.exists() {
            let bytes = fs::read(&mcp_path)
                .with_context(|| format!("failed to read {}", mcp_path.display()))?;
            payload.files.insert(
                MCP_CONFIG_FILE_KEY.to_string(),
                encode_snapshot_bytes(&bytes),
            );
        }

        if payload.files.is_empty() {
            bail!("未在本机检测到 GitHub Copilot CLI 登录态或配置（~/.copilot/）");
        }

        let hint = if hints.is_empty() {
            "Copilot Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let copilot_dir = user_home.join(".copilot");
        vec![
            copilot_dir.join("config.json"),
            copilot_dir.join("mcp-config.json"),
            copilot_dir.join(OAUTH_FILE_KEY),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let copilot_dir = user_home.join(".copilot");
        fs::create_dir_all(&copilot_dir)
            .with_context(|| format!("failed to create {}", copilot_dir.display()))?;

        let byok_isolated = Self::byok_provider_id(payload).is_some()
            && !payload.files.contains_key(OAUTH_FILE_KEY);
        let synthesized_oauth_key = if byok_isolated {
            None
        } else {
            payload.api_key.as_deref().filter(|s| !s.trim().is_empty())
        };
        if let Some(oauth_raw) = payload.files.get(OAUTH_FILE_KEY) {
            let oauth_path = copilot_dir.join(OAUTH_FILE_KEY);
            write_snapshot_file(&oauth_path, oauth_raw, true)?;
            touched.push(oauth_path);
        } else if let Some(api_key) = synthesized_oauth_key {
            let oauth_path = copilot_dir.join(OAUTH_FILE_KEY);
            let bytes = serde_json::to_vec_pretty(&json!({
                "github_token": api_key.trim(),
                "token_type": "bearer",
            }))?;
            atomic_write_file(&oauth_path, &bytes, true)?;
            touched.push(oauth_path);
        }

        let config_path = copilot_dir.join("config.json");
        if payload.files.contains_key(CONFIG_FILE_KEY)
            || payload.files.contains_key(OAUTH_FILE_KEY)
            || payload.api_key.is_some()
            || payload.model.is_some()
        {
            let existing = if config_path.exists() {
                Some(fs::read(&config_path)?)
            } else {
                None
            };
            let merged = Self::merge_config_json(existing.as_deref(), payload)?;
            atomic_write_file(&config_path, &merged, true)?;
            touched.push(config_path);
        }

        if let Some(mcp_raw) = payload.files.get(MCP_CONFIG_FILE_KEY) {
            let mcp_path = copilot_dir.join("mcp-config.json");
            write_snapshot_file(&mcp_path, mcp_raw, false)?;
            touched.push(mcp_path);
        }

        let providers_path = copilot_dir.join(PROVIDERS_FILE_KEY);
        if let Some(providers_bytes) =
            Self::merge_providers_json(fs::read(&providers_path).ok().as_deref(), payload)?
        {
            atomic_write_file(&providers_path, &providers_bytes, true)?;
            touched.push(providers_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let copilot_dir = instance_dir.join("copilot");
        fs::create_dir_all(&copilot_dir)
            .with_context(|| format!("failed to create {}", copilot_dir.display()))?;

        let byok_isolated = Self::byok_provider_id(payload).is_some()
            && !payload.files.contains_key(OAUTH_FILE_KEY);
        let synthesized_oauth_key = if byok_isolated {
            None
        } else {
            payload.api_key.as_deref().filter(|s| !s.trim().is_empty())
        };
        if let Some(oauth_raw) = payload.files.get(OAUTH_FILE_KEY) {
            write_snapshot_file(&copilot_dir.join(OAUTH_FILE_KEY), oauth_raw, true)?;
        } else if let Some(api_key) = synthesized_oauth_key {
            let bytes = serde_json::to_vec_pretty(&json!({
                "github_token": api_key.trim(),
                "token_type": "bearer",
            }))?;
            atomic_write_file(&copilot_dir.join(OAUTH_FILE_KEY), &bytes, true)?;
        }

        let live_cfg = user_home.join(".copilot").join("config.json");
        let base_cfg = if live_cfg.exists() {
            fs::read(&live_cfg).ok()
        } else {
            None
        };
        let merged_cfg = Self::merge_config_json(base_cfg.as_deref(), payload)?;
        atomic_write_file(&copilot_dir.join("config.json"), &merged_cfg, true)?;

        let providers_path = copilot_dir.join(PROVIDERS_FILE_KEY);
        if let Some(providers_bytes) =
            Self::merge_providers_json(fs::read(&providers_path).ok().as_deref(), payload)?
        {
            atomic_write_file(&providers_path, &providers_bytes, true)?;
        }

        if let Some(mcp_raw) = payload.files.get(MCP_CONFIG_FILE_KEY) {
            write_snapshot_file(&copilot_dir.join("mcp-config.json"), mcp_raw, false)?;
        }

        let byok = Self::byok_provider_id(payload).is_some();
        let mut env = HashMap::new();
        env.insert(
            "COPILOT_HOME".to_string(),
            copilot_dir.display().to_string(),
        );
        if byok {
            // Legacy COPILOT_PROVIDER_* env vars shadow providers.json; unset
            // them for isolated BYOK launches (empty value => `unset`).
            for key in LEGACY_PROVIDER_ENV_KEYS {
                env.insert((*key).to_string(), String::new());
            }
        }
        if !byok_isolated {
            if let Some(tok) = Self::resolve_token(payload) {
                env.insert("GITHUB_TOKEN".to_string(), tok.clone());
                env.insert("GH_TOKEN".to_string(), tok);
            }
        }
        for (k, v) in &payload.extra_env {
            if k.trim().is_empty() {
                continue;
            }
            if byok_isolated && (k == "GITHUB_TOKEN" || k == "GH_TOKEN") {
                continue;
            }
            env.insert(k.clone(), v.clone());
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let copilot_dir = user_home.join(".copilot");
        let oauth_path = copilot_dir.join(OAUTH_FILE_KEY);
        let config_path = copilot_dir.join("config.json");
        let mut parts = Vec::new();

        if oauth_path.exists() {
            if let Ok(bytes) = fs::read(&oauth_path) {
                if let Some(h) = Self::extract_hint_from_oauth(&bytes) {
                    parts.push(format!("GitHub OAuth ({h})"));
                } else {
                    parts.push("oauth_token.json".to_string());
                }
            }
        }
        if config_path.exists() {
            if let Ok(bytes) = fs::read(&config_path) {
                if let Some(h) = Self::extract_hint_from_config(&bytes) {
                    parts.push(h);
                } else if parts.is_empty() {
                    parts.push("config.json".to_string());
                }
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

        if let Some(oauth_raw) = payload.files.get(OAUTH_FILE_KEY) {
            match decode_snapshot_bytes(oauth_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => {
                    if let Some(login) = val.get("login").and_then(Value::as_str) {
                        details.insert("account".to_string(), login.to_string());
                    } else if let Some(email) = val.get("email").and_then(Value::as_str) {
                        details.insert("account".to_string(), email.to_string());
                    }
                    if let Some(tok) = Self::extract_token_from_oauth(&val) {
                        details.insert("authType".to_string(), "GitHub OAuth".to_string());
                        details.insert("maskedToken".to_string(), mask_secret(&tok));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "GitHub Copilot OAuth Token 完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "oauth_token.json 缺少有效的 github_token".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("oauth_token.json 解析失败: {e}"),
                        details,
                        checked_at,
                    };
                }
            }
        }

        if let Some(cfg_raw) = payload.files.get(CONFIG_FILE_KEY) {
            if let Ok(bytes) = decode_snapshot_bytes(cfg_raw) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(tok) = Self::extract_token_from_config(&val) {
                        details.insert("authType".to_string(), "Copilot Config".to_string());
                        details.insert("maskedToken".to_string(), mask_secret(&tok));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Copilot config.json 凭据完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    if val.get("logged_in_users").is_some() {
                        details.insert("authType".to_string(), "Copilot Config".to_string());
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Copilot config.json 登录快照完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                }
            }
        }

        if let Some(api_key) = payload.api_key.as_deref() {
            details.insert("authType".to_string(), "GitHub Token".to_string());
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
                message: "GitHub Token 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 GitHub Copilot OAuth Token 或 config.json".to_string(),
            details,
            checked_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn copilot_apply_and_isolate_sets_tokens_and_preserves_config() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let copilot_dir = home.join(".copilot");
        fs::create_dir_all(&copilot_dir).unwrap();
        fs::write(
            copilot_dir.join("config.json"),
            r#"{"banner":"never","customSetting":42}"#,
        )
        .unwrap();

        let mut files = HashMap::new();
        files.insert(
            OAUTH_FILE_KEY.to_string(),
            json!({
                "github_token": "gho_test_token_9876",
                "login": "octocat",
                "email": "octocat@github.com",
                "token_type": "bearer"
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        let provider = CopilotProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        assert!(copilot_dir.join(OAUTH_FILE_KEY).exists());
        let cfg: Value =
            serde_json::from_str(&fs::read_to_string(copilot_dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(cfg["customSetting"], 42);

        let inst_dir = tmp.path().join("inst-copilot");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("COPILOT_HOME").map(String::as_str),
            Some(inst_dir.join("copilot").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("GITHUB_TOKEN").map(String::as_str),
            Some("gho_test_token_9876")
        );
        assert_eq!(
            env.get("GH_TOKEN").map(String::as_str),
            Some("gho_test_token_9876")
        );
        assert!(provider.check_payload(&payload).ok);
        // Pure GitHub Token mode must not create providers.json (zero regression).
        assert!(!copilot_dir.join(PROVIDERS_FILE_KEY).exists());
    }

    #[test]
    fn copilot_byok_writes_providers_json_whitelist_and_clears_legacy_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let copilot_dir = home.join(".copilot");
        fs::create_dir_all(&copilot_dir).unwrap();
        // Pre-existing providers.json with another provider + model that must accumulate.
        fs::write(
            copilot_dir.join(PROVIDERS_FILE_KEY),
            r#"{"providers":[{"name":"other","type":"openai","baseUrl":"https://other.example.com","apiKey":"other-key","extra":"drop-me"}],"models":[{"id":"other-model","provider":"other"}],"theme":"dark"}"#,
        )
        .unwrap();

        let model_configs = serde_json::json!([
            {
                "id": "glm-5.3",
                "name": "GLM 5.3",
                "maxContextWindowTokens": 200000,
                "maxOutputTokens": 128000
            },
            {"id": "glm-5.3-flash"}
        ])
        .to_string();

        let mut provider_options = HashMap::new();
        provider_options.insert("copilotProviderId".into(), "zai_glm".into());
        provider_options.insert("copilotProviderType".into(), "openai".into());
        provider_options.insert("copilotWireApi".into(), "chat".into());
        provider_options.insert("copilotModelConfigs".into(), model_configs);

        let payload = SecretPayload {
            api_key: Some("zai-copilot-key-42".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.3".into()),
            provider_options,
            ..Default::default()
        };

        let provider = CopilotProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let providers: Value = serde_json::from_str(
            &fs::read_to_string(copilot_dir.join(PROVIDERS_FILE_KEY)).unwrap(),
        )
        .unwrap();
        // Top-level unknown keys preserved; other provider entries untouched.
        assert_eq!(providers["theme"], "dark");
        assert_eq!(providers["providers"].as_array().unwrap().len(), 2);

        let entry = providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == "zai_glm")
            .unwrap();
        // Strict whitelist: name/type/wireApi/baseUrl/apiKey only (order-insensitive).
        let mut keys: Vec<&str> = entry.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, vec!["apiKey", "baseUrl", "name", "type", "wireApi"]);
        assert_eq!(entry["type"], "openai");
        assert_eq!(entry["wireApi"], "chat");
        assert_eq!(entry["baseUrl"], "https://open.bigmodel.cn/api/coding/paas/v4");
        assert_eq!(entry["apiKey"], "zai-copilot-key-42");

        let models = providers["models"].as_array().unwrap();
        let ours: Vec<&Value> = models
            .iter()
            .filter(|m| m["provider"] == "zai_glm")
            .collect();
        assert_eq!(ours.len(), 2);
        assert_eq!(ours[0]["id"], "glm-5.3");
        assert_eq!(ours[0]["name"], "GLM 5.3");
        assert_eq!(ours[0]["maxContextWindowTokens"], 200000);
        assert_eq!(ours[0]["maxOutputTokens"], 128000);
        assert_eq!(ours[1]["id"], "glm-5.3-flash");
        // Other provider's model entry accumulated untouched.
        assert!(models.iter().any(|m| m["id"] == "other-model" && m["provider"] == "other"));

        let inst_dir = tmp.path().join("inst-copilot-byok");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert!(inst_dir.join("copilot").join(PROVIDERS_FILE_KEY).exists());
        // Legacy COPILOT_PROVIDER_* env vars cleared (empty => launch script `unset`).
        for key in LEGACY_PROVIDER_ENV_KEYS {
            assert_eq!(env.get(*key).map(String::as_str), Some(""), "{key} must be cleared");
        }
        // BYOK isolation: the BYOK api_key lives only in providers.json;
        // it must never be synthesized into oauth_token.json or injected
        // as GITHUB_TOKEN/GH_TOKEN.
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert!(!env.contains_key("GH_TOKEN"));
        assert!(!inst_dir.join("copilot").join(OAUTH_FILE_KEY).exists());
        assert!(!copilot_dir.join(OAUTH_FILE_KEY).exists());

        // Re-apply with a narrowed model list removes the deselected model.
        let mut narrowed_options = HashMap::new();
        narrowed_options.insert("copilotProviderId".into(), "zai_glm".into());
        narrowed_options.insert(
            "copilotModelConfigs".into(),
            serde_json::json!([{ "id": "glm-5.3" }]).to_string(),
        );
        let narrowed = SecretPayload {
            api_key: Some("zai-copilot-key-42".into()),
            base_url: Some("https://open.bigmodel.cn/api/coding/paas/v4".into()),
            model: Some("glm-5.3".into()),
            provider_options: narrowed_options,
            ..Default::default()
        };
        provider.apply_to_default(&home, &narrowed).unwrap();
        let providers_after: Value = serde_json::from_str(
            &fs::read_to_string(copilot_dir.join(PROVIDERS_FILE_KEY)).unwrap(),
        )
        .unwrap();
        let ours_after: Vec<&Value> = providers_after["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["provider"] == "zai_glm")
            .collect();
        assert_eq!(ours_after.len(), 1);
        assert_eq!(ours_after[0]["id"], "glm-5.3");
    }

    #[test]
    fn copilot_byok_derives_provider_id_from_host_when_unset() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("relay-byok-key-7".into()),
            base_url: Some("https://api.deepseek.com/v1".into()),
            model: Some("deepseek-flash".into()),
            ..Default::default()
        };
        CopilotProvider.apply_to_default(&home, &payload).unwrap();
        let providers: Value = serde_json::from_str(
            &fs::read_to_string(home.join(".copilot").join(PROVIDERS_FILE_KEY)).unwrap(),
        )
        .unwrap();
        let entry = providers["providers"].as_array().unwrap().first().unwrap();
        assert_eq!(entry["name"], "deepseek-com");
        assert_eq!(entry["type"], "openai");
        assert_eq!(entry["apiKey"], "relay-byok-key-7");
        // Fallback single model entry from payload.model.
        assert_eq!(providers["models"][0]["id"], "deepseek-flash");
        assert_eq!(providers["models"][0]["provider"], "deepseek-com");
        // Derived BYOK is isolated too: no synthesized oauth file.
        assert!(!home.join(".copilot").join(OAUTH_FILE_KEY).exists());
    }

    #[test]
    fn copilot_byok_isolated_never_writes_oauth_or_github_token_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".copilot")).unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("copilotProviderId".into(), "isolated-byok".into());
        let mut extra_env = HashMap::new();
        extra_env.insert("GITHUB_TOKEN".to_string(), "must-not-leak".to_string());
        extra_env.insert("GH_TOKEN".to_string(), "must-not-leak".to_string());
        let payload = SecretPayload {
            api_key: Some("byok-secret-key-1".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("relay-model".into()),
            provider_options,
            extra_env,
            ..Default::default()
        };

        let provider = CopilotProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let copilot_dir = home.join(".copilot");
        let providers: Value =
            serde_json::from_str(&fs::read_to_string(copilot_dir.join(PROVIDERS_FILE_KEY)).unwrap())
                .unwrap();
        assert_eq!(providers["providers"][0]["apiKey"], "byok-secret-key-1");
        assert!(!copilot_dir.join(OAUTH_FILE_KEY).exists());

        let inst_dir = tmp.path().join("inst-byok-isolated");
        let env = provider.prepare_isolated_dir(&inst_dir, &home, &payload).unwrap();
        let inst_copilot = inst_dir.join("copilot");
        assert!(inst_copilot.join(PROVIDERS_FILE_KEY).exists());
        assert!(!inst_copilot.join(OAUTH_FILE_KEY).exists());
        assert!(!env.contains_key("GITHUB_TOKEN"));
        assert!(!env.contains_key("GH_TOKEN"));

        // Non-BYOK api_key-only payload keeps the original behavior:
        // synthesized oauth_token.json + GITHUB_TOKEN/GH_TOKEN env.
        let plain_home = tmp.path().join("plain-home");
        let plain_payload = SecretPayload {
            api_key: Some("plain-github-token-9".into()),
            ..Default::default()
        };
        provider.apply_to_default(&plain_home, &plain_payload).unwrap();
        assert!(plain_home.join(".copilot").join(OAUTH_FILE_KEY).exists());
        let plain_inst = tmp.path().join("inst-plain");
        let plain_env = provider
            .prepare_isolated_dir(&plain_inst, &plain_home, &plain_payload)
            .unwrap();
        assert_eq!(
            plain_env.get("GITHUB_TOKEN").map(String::as_str),
            Some("plain-github-token-9")
        );
        assert_eq!(
            plain_env.get("GH_TOKEN").map(String::as_str),
            Some("plain-github-token-9")
        );

        // BYOK payload carrying an explicit OAUTH file keeps original behavior.
        let mut files = HashMap::new();
        files.insert(
            OAUTH_FILE_KEY.to_string(),
            json!({
                "github_token": "oauth-token-kept-5",
                "login": "octocat",
                "token_type": "bearer"
            })
            .to_string(),
        );
        let mut opts = HashMap::new();
        opts.insert("copilotProviderId".into(), "with-oauth".into());
        let oauth_home = tmp.path().join("oauth-home");
        let oauth_payload = SecretPayload {
            api_key: Some("byok-key-with-oauth".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            files,
            provider_options: opts,
            ..Default::default()
        };
        provider.apply_to_default(&oauth_home, &oauth_payload).unwrap();
        assert!(oauth_home.join(".copilot").join(OAUTH_FILE_KEY).exists());
        let oauth_inst = tmp.path().join("inst-oauth-byok");
        let oauth_env = provider
            .prepare_isolated_dir(&oauth_inst, &oauth_home, &oauth_payload)
            .unwrap();
        assert!(oauth_inst.join("copilot").join(OAUTH_FILE_KEY).exists());
        assert_eq!(
            oauth_env.get("GITHUB_TOKEN").map(String::as_str),
            Some("oauth-token-kept-5")
        );
    }
}
