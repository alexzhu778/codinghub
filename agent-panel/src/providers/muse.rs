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

pub const AUTH_FILE_KEY: &str = "config/muse/auth.json";
pub const TRUST_FILE_KEY: &str = "config/muse/trust.json";

pub struct MuseProvider;

impl MuseProvider {
    pub fn extract_api_key_from_auth(val: &Value) -> Option<String> {
        let obj = val.as_object()?;
        for key in ["api_key", "apiKey", "key", "token", "LLM_API_KEY"] {
            if let Some(s) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_string());
            }
        }
        for (k, v) in obj {
            if k.starts_with("LLM_") {
                if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
            }
        }
        None
    }

    fn merge_auth_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
        let mut root: Value = match existing {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(bytes)
                .context("existing Muse auth.json is not valid JSON")?,
            _ => json!({}),
        };

        if let Some(snap_raw) = payload.files.get(AUTH_FILE_KEY) {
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
            if let Some(api_key) = payload.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("api_key".to_string(), Value::String(api_key.to_string()));
            }
            if let Some(bu) = payload.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("base_url".to_string(), Value::String(bu.to_string()));
            }
            if let Some(m) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                obj.insert("model".to_string(), Value::String(m.to_string()));
            }
        }

        serde_json::to_vec_pretty(&root).context("failed to serialize Muse auth.json")
    }
}

impl AgentProvider for MuseProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let muse_dir = user_home.join(".config").join("muse");
        let auth_path = muse_dir.join("auth.json");
        let trust_path = muse_dir.join("trust.json");

        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        if auth_path.exists() {
            let bytes = fs::read(&auth_path)
                .with_context(|| format!("failed to read {}", auth_path.display()))?;
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(k) = Self::extract_api_key_from_auth(&val) {
                    hints.push(mask_secret(&k));
                    payload.api_key = Some(k);
                }
                if let Some(bu) = val.get("base_url").and_then(Value::as_str) {
                    payload.base_url = Some(bu.to_string());
                }
                if let Some(m) = val.get("model").and_then(Value::as_str) {
                    payload.model = Some(m.to_string());
                }
            }
            payload
                .files
                .insert(AUTH_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if trust_path.exists() {
            let bytes = fs::read(&trust_path)
                .with_context(|| format!("failed to read {}", trust_path.display()))?;
            payload
                .files
                .insert(TRUST_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if payload.files.is_empty() {
            bail!("未在本机检测到 Muse 登录态或配置（~/.config/muse/auth.json）");
        }

        let hint = if hints.is_empty() {
            "Muse Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let muse_dir = user_home.join(".config").join("muse");
        vec![muse_dir.join("auth.json"), muse_dir.join("trust.json")]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let muse_dir = user_home.join(".config").join("muse");
        fs::create_dir_all(&muse_dir)
            .with_context(|| format!("failed to create {}", muse_dir.display()))?;

        let auth_path = muse_dir.join("auth.json");
        if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let existing = fs::read(&auth_path).ok();
            let merged = Self::merge_auth_json(existing.as_deref(), payload)?;
            atomic_write_file(&auth_path, &merged, true)?;
            touched.push(auth_path);
        }

        if let Some(trust_raw) = payload.files.get(TRUST_FILE_KEY) {
            let trust_path = muse_dir.join("trust.json");
            write_snapshot_file(&trust_path, trust_raw, false)?;
            touched.push(trust_path);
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
        let xdg_data = instance_dir.join("data");
        let muse_cfg = xdg_cfg.join("muse");
        let muse_data = xdg_data.join("muse");
        fs::create_dir_all(&muse_cfg)?;
        fs::create_dir_all(&muse_data)?;

        if payload.files.contains_key(AUTH_FILE_KEY)
            || payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let merged = Self::merge_auth_json(None, payload)?;
            atomic_write_file(&muse_cfg.join("auth.json"), &merged, true)?;
        }

        if let Some(trust_raw) = payload.files.get(TRUST_FILE_KEY) {
            write_snapshot_file(&muse_cfg.join("trust.json"), trust_raw, false)?;
        } else {
            let live_trust = user_home.join(".config").join("muse").join("trust.json");
            if live_trust.exists() {
                if let Ok(bytes) = fs::read(&live_trust) {
                    let _ = atomic_write_file(&muse_cfg.join("trust.json"), &bytes, false);
                }
            }
        }

        let mut env = HashMap::new();
        env.insert("XDG_CONFIG_HOME".to_string(), xdg_cfg.display().to_string());
        env.insert("XDG_DATA_HOME".to_string(), xdg_data.display().to_string());
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("META_API_KEY".to_string(), api_key.trim().to_string());
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let auth_path = user_home.join(".config").join("muse").join("auth.json");
        if auth_path.exists() {
            if let Ok(bytes) = fs::read(&auth_path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(k) = Self::extract_api_key_from_auth(&val) {
                        return (true, format!("API Key ({})", mask_secret(&k)));
                    }
                }
            }
            return (true, "auth.json".to_string());
        }
        (false, "未检测到默认鉴权".to_string())
    }

    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult {
        let checked_at = now_iso();
        let mut details = HashMap::new();

        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            match decode_snapshot_bytes(auth_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => {
                    if let Some(k) = Self::extract_api_key_from_auth(&val) {
                        details.insert("authType".to_string(), "Muse auth.json".to_string());
                        details.insert("maskedKey".to_string(), mask_secret(&k));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Muse auth.json 凭据完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    if val.as_object().is_some_and(|o| !o.is_empty()) {
                        details.insert("authType".to_string(), "Muse auth.json".to_string());
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Muse auth.json 结构完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "Muse auth.json 缺少有效凭据字段".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Muse auth.json 解析失败: {e}"),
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
                message: "Muse API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Muse API Key 或 auth.json".to_string(),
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
    fn muse_apply_and_isolate_uses_xdg_and_meta_api_key() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("llm_muse_key_4321".into()),
            base_url: Some("https://muse.example.com".into()),
            model: Some("muse-1".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = MuseProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".config/muse/auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["api_key"], "llm_muse_key_4321");

        let inst_dir = tmp.path().join("inst-muse");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("XDG_CONFIG_HOME").map(String::as_str),
            Some(inst_dir.join("config").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XDG_DATA_HOME").map(String::as_str),
            Some(inst_dir.join("data").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("META_API_KEY").map(String::as_str),
            Some("llm_muse_key_4321")
        );
        assert!(inst_dir.join("config/muse/auth.json").exists());
        assert!(inst_dir.join("data/muse").is_dir());
    }
}
