use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, mask_secret, now_iso, validate_api_key_basic,
    write_snapshot_file, AgentProvider,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut};

pub const CREDENTIALS_FILE_KEY: &str = "data/devin/credentials.toml";
pub const CONFIG_FILE_KEY: &str = "config/devin/config.json";
pub const MCP_CONFIG_FILE_KEY: &str = "config/devin/mcp_config.json";

pub struct DevinProvider;

impl DevinProvider {
    fn extract_token_from_toml(toml_str: &str) -> Option<String> {
        let doc = toml_str.parse::<DocumentMut>().ok()?;
        for key in ["api_key", "token", "access_token"] {
            if let Some(s) = doc
                .get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_string());
            }
        }
        None
    }

    fn merge_credentials_toml(existing: Option<&str>, payload: &SecretPayload) -> Result<String> {
        let mut doc: DocumentMut = match existing {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Devin credentials.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };

        if let Some(snap_toml) = payload.files.get(CREDENTIALS_FILE_KEY) {
            if let Ok(snap_doc) = snap_toml.parse::<DocumentMut>() {
                for (k, v) in snap_doc.as_table().iter() {
                    doc[k] = v.clone();
                }
            }
        }

        if let Some(api_key) = payload.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            doc["api_key"] = value(api_key);
            doc["token"] = value(api_key);
        }

        Ok(doc.to_string())
    }

    fn merge_config_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
        let mut root: Value = match existing {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(bytes)
                .context("existing Devin config.json is not valid JSON")?,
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
            if let Some(bu) = payload.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("base_url".to_string(), Value::String(bu.to_string()));
            }
            if let Some(m) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("model".to_string(), Value::String(m.to_string()));
            }
        }

        serde_json::to_vec_pretty(&root).context("failed to serialize Devin config.json")
    }
}

impl AgentProvider for DevinProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let creds_path = user_home
            .join(".local")
            .join("share")
            .join("devin")
            .join("credentials.toml");
        let cfg_dir = user_home.join(".config").join("devin");
        let cfg_path = cfg_dir.join("config.json");
        let mcp_path = cfg_dir.join("mcp_config.json");

        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        if creds_path.exists() {
            let toml_str = fs::read_to_string(&creds_path)
                .with_context(|| format!("failed to read {}", creds_path.display()))?;
            if let Some(tok) = Self::extract_token_from_toml(&toml_str) {
                hints.push(mask_secret(&tok));
                payload.api_key = Some(tok);
            } else {
                hints.push("credentials.toml".to_string());
            }
            payload
                .files
                .insert(CREDENTIALS_FILE_KEY.to_string(), toml_str);
        }

        if cfg_path.exists() {
            let bytes = fs::read(&cfg_path)
                .with_context(|| format!("failed to read {}", cfg_path.display()))?;
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(bu) = val.get("base_url").and_then(Value::as_str) {
                    payload.base_url = Some(bu.to_string());
                }
                if let Some(m) = val.get("model").and_then(Value::as_str) {
                    payload.model = Some(m.to_string());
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
            bail!(
                "未在本机检测到 Devin CLI 登录态或配置（~/.local/share/devin/credentials.toml 或 ~/.config/devin/config.json）"
            );
        }

        let hint = if hints.is_empty() {
            "Devin Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        vec![
            user_home
                .join(".local")
                .join("share")
                .join("devin")
                .join("credentials.toml"),
            user_home.join(".config").join("devin").join("config.json"),
            user_home
                .join(".config")
                .join("devin")
                .join("mcp_config.json"),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let data_dir = user_home.join(".local").join("share").join("devin");
        let cfg_dir = user_home.join(".config").join("devin");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&cfg_dir)?;

        let creds_path = data_dir.join("credentials.toml");
        if payload.files.contains_key(CREDENTIALS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = fs::read_to_string(&creds_path).ok();
            let merged = Self::merge_credentials_toml(existing.as_deref(), payload)?;
            atomic_write_file(&creds_path, merged.as_bytes(), true)?;
            touched.push(creds_path);
        }

        let cfg_path = cfg_dir.join("config.json");
        if payload.files.contains_key(CONFIG_FILE_KEY)
            || payload
                .base_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || payload
                .model
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = fs::read(&cfg_path).ok();
            let merged = Self::merge_config_json(existing.as_deref(), payload)?;
            atomic_write_file(&cfg_path, &merged, false)?;
            touched.push(cfg_path);
        }

        if let Some(mcp_raw) = payload.files.get(MCP_CONFIG_FILE_KEY) {
            let mcp_path = cfg_dir.join("mcp_config.json");
            write_snapshot_file(&mcp_path, mcp_raw, false)?;
            touched.push(mcp_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let xdg_data = instance_dir.join("data");
        let xdg_cfg = instance_dir.join("config");
        let devin_data = xdg_data.join("devin");
        let devin_cfg = xdg_cfg.join("devin");
        fs::create_dir_all(&devin_data)?;
        fs::create_dir_all(&devin_cfg)?;

        if payload.files.contains_key(CREDENTIALS_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let merged = Self::merge_credentials_toml(None, payload)?;
            atomic_write_file(&devin_data.join("credentials.toml"), merged.as_bytes(), true)?;
        }

        let live_cfg = user_home.join(".config").join("devin").join("config.json");
        let base_cfg = fs::read(&live_cfg).ok();
        if base_cfg.is_some()
            || payload.files.contains_key(CONFIG_FILE_KEY)
            || payload.base_url.is_some()
            || payload.model.is_some()
        {
            let merged_cfg = Self::merge_config_json(base_cfg.as_deref(), payload)?;
            atomic_write_file(&devin_cfg.join("config.json"), &merged_cfg, false)?;
        }

        if let Some(mcp_raw) = payload.files.get(MCP_CONFIG_FILE_KEY) {
            write_snapshot_file(&devin_cfg.join("mcp_config.json"), mcp_raw, false)?;
        }

        let mut env = HashMap::new();
        env.insert("XDG_DATA_HOME".to_string(), xdg_data.display().to_string());
        env.insert("XDG_CONFIG_HOME".to_string(), xdg_cfg.display().to_string());
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("DEVIN_API_KEY".to_string(), api_key.trim().to_string());
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let creds_path = user_home
            .join(".local")
            .join("share")
            .join("devin")
            .join("credentials.toml");
        let cfg_path = user_home.join(".config").join("devin").join("config.json");
        let mut parts = Vec::new();

        if let Ok(toml_str) = fs::read_to_string(&creds_path) {
            if let Some(tok) = Self::extract_token_from_toml(&toml_str) {
                parts.push(format!("Token ({})", mask_secret(&tok)));
            } else {
                parts.push("credentials.toml".to_string());
            }
        }
        if cfg_path.exists() {
            if let Ok(bytes) = fs::read(&cfg_path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(m) = val.get("model").and_then(Value::as_str) {
                        parts.push(m.to_string());
                    }
                }
            }
            if parts.is_empty() {
                parts.push("config.json".to_string());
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

        if let Some(creds_raw) = payload.files.get(CREDENTIALS_FILE_KEY) {
            match creds_raw.parse::<DocumentMut>() {
                Ok(_) => {
                    if let Some(tok) = Self::extract_token_from_toml(creds_raw) {
                        details.insert("authType".to_string(), "Devin Credentials".to_string());
                        details.insert("maskedToken".to_string(), mask_secret(&tok));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Devin credentials.toml 凭据完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "Devin credentials.toml 缺少 token / api_key 字段".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Devin credentials.toml 解析失败: {e}"),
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
                message: "Devin API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Devin API Key 或 credentials.toml".to_string(),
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
    fn devin_apply_and_isolate_uses_xdg_paths() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("apk_devin_123456".into()),
            base_url: Some("https://api.devin.ai/v1".into()),
            model: Some("devin-1".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = DevinProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let creds = fs::read_to_string(home.join(".local/share/devin/credentials.toml")).unwrap();
        assert!(creds.contains("apk_devin_123456"));
        let cfg: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".config/devin/config.json")).unwrap())
                .unwrap();
        assert_eq!(cfg["model"], "devin-1");

        let inst_dir = tmp.path().join("inst-devin");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("XDG_DATA_HOME").map(String::as_str),
            Some(inst_dir.join("data").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XDG_CONFIG_HOME").map(String::as_str),
            Some(inst_dir.join("config").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("DEVIN_API_KEY").map(String::as_str),
            Some("apk_devin_123456")
        );
        assert!(inst_dir.join("data/devin/credentials.toml").exists());
    }
}
