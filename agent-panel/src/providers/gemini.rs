use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, format_expiry_status, inspect_jwt, mask_secret,
    now_iso, validate_api_key_basic, write_snapshot_file, AgentProvider,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const OAUTH_CREDS_KEY: &str = ".gemini/oauth_creds.json";
const SETTINGS_KEY: &str = ".gemini/settings.json";
const ENV_KEY: &str = ".gemini/.env";

pub struct GeminiProvider;

impl GeminiProvider {
    fn parse_dotenv(raw: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_string();
                let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
                if !key.is_empty() {
                    map.insert(key, val);
                }
            }
        }
        map
    }

    fn build_dotenv(payload: &SecretPayload, existing_env: Option<&str>) -> String {
        let mut vars = existing_env.map(Self::parse_dotenv).unwrap_or_default();
        let snap_vars = payload
            .files
            .get(ENV_KEY)
            .map(|s| Self::parse_dotenv(s))
            .unwrap_or_default();
        for (k, v) in &snap_vars {
            vars.insert(k.clone(), v.clone());
        }
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            vars.insert("GEMINI_API_KEY".to_string(), api_key.trim().to_string());
        } else if payload.files.contains_key(OAUTH_CREDS_KEY) {
            vars.remove("GEMINI_API_KEY");
        }
        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            vars.insert(
                "GOOGLE_GEMINI_BASE_URL".to_string(),
                base_url.trim().to_string(),
            );
        } else if !snap_vars.contains_key("GOOGLE_GEMINI_BASE_URL") {
            // Switching back to a profile without a base_url must not inherit
            // stale host values (snapshot-provided values are kept).
            vars.remove("GOOGLE_GEMINI_BASE_URL");
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            vars.insert("GEMINI_MODEL".to_string(), model.trim().to_string());
        } else if !snap_vars.contains_key("GEMINI_MODEL") {
            vars.remove("GEMINI_MODEL");
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                vars.insert(k.clone(), v.clone());
            }
        }

        let mut keys: Vec<String> = vars.keys().cloned().collect();
        keys.sort();
        let mut out = String::new();
        for k in keys {
            if let Some(v) = vars.get(&k) {
                out.push_str(&format!("{k}={v}\n"));
            }
        }
        out
    }

    fn merge_settings_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
        let mut root: Value = if let Some(bytes) = existing {
            serde_json::from_slice(bytes).unwrap_or_else(|_| json!({}))
        } else if let Some(snap) = payload.files.get(SETTINGS_KEY) {
            let bytes = decode_snapshot_bytes(snap)?;
            serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}))
        } else {
            json!({})
        };

        let selected_type = if payload.api_key.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            "gemini-api-key".to_string()
        } else {
            payload
                .files
                .get(SETTINGS_KEY)
                .and_then(|s| decode_snapshot_bytes(s).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| {
                    v.pointer("/security/auth/selectedType")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "oauth-personal".to_string())
        };

        let obj = root
            .as_object_mut()
            .context("Gemini settings.json root must be a JSON object")?;
        let security = obj
            .entry("security")
            .or_insert_with(|| Value::Object(Map::new()));
        if !security.is_object() {
            *security = Value::Object(Map::new());
        }
        let sec_obj = security.as_object_mut().expect("security is object");
        let auth = sec_obj
            .entry("auth")
            .or_insert_with(|| Value::Object(Map::new()));
        if !auth.is_object() {
            *auth = Value::Object(Map::new());
        }
        auth.as_object_mut()
            .expect("auth is object")
            .insert("selectedType".to_string(), Value::String(selected_type.to_string()));

        serde_json::to_vec_pretty(&root).context("failed to serialize Gemini settings.json")
    }

    pub fn extract_email_from_oauth(bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        if let Some(id_token) = val.get("id_token").and_then(Value::as_str) {
            if let Some((_, Some(email))) = inspect_jwt(id_token) {
                return Some(email);
            }
        }
        val.get("email").and_then(Value::as_str).map(str::to_string)
    }
}

impl AgentProvider for GeminiProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let gemini_dir = user_home.join(".gemini");
        let oauth_path = gemini_dir.join("oauth_creds.json");
        let settings_path = gemini_dir.join("settings.json");
        let env_path = gemini_dir.join(".env");

        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        if oauth_path.exists() {
            let bytes = fs::read(&oauth_path)
                .with_context(|| format!("failed to read {}", oauth_path.display()))?;
            if let Some(email) = Self::extract_email_from_oauth(&bytes) {
                hints.push(email);
            } else {
                hints.push("Google OAuth".to_string());
            }
            payload
                .files
                .insert(OAUTH_CREDS_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if settings_path.exists() {
            let bytes = fs::read(&settings_path)
                .with_context(|| format!("failed to read {}", settings_path.display()))?;
            payload
                .files
                .insert(SETTINGS_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if env_path.exists() {
            let env_str = fs::read_to_string(&env_path)
                .with_context(|| format!("failed to read {}", env_path.display()))?;
            let vars = Self::parse_dotenv(&env_str);
            if let Some(key) = vars.get("GEMINI_API_KEY").filter(|s| !s.is_empty()) {
                payload.api_key = Some(key.clone());
                if hints.is_empty() {
                    hints.push(mask_secret(key));
                }
            }
            if let Some(url) = vars.get("GOOGLE_GEMINI_BASE_URL").filter(|s| !s.is_empty()) {
                payload.base_url = Some(url.clone());
            }
            if let Some(model) = vars.get("GEMINI_MODEL").filter(|s| !s.is_empty()) {
                payload.model = Some(model.clone());
            }
            payload.files.insert(ENV_KEY.to_string(), env_str);
        }

        if payload.files.is_empty() && payload.api_key.is_none() {
            bail!(
                "未在本机检测到 Gemini CLI 登录态或配置（~/.gemini/oauth_creds.json 或 ~/.gemini/.env）"
            );
        }

        let hint = if hints.is_empty() {
            "Gemini Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let gemini_dir = user_home.join(".gemini");
        vec![
            gemini_dir.join("oauth_creds.json"),
            gemini_dir.join("settings.json"),
            gemini_dir.join(".env"),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let gemini_dir = user_home.join(".gemini");
        fs::create_dir_all(&gemini_dir)?;

        if let Some(oauth_raw) = payload.files.get(OAUTH_CREDS_KEY) {
            let oauth_path = gemini_dir.join("oauth_creds.json");
            write_snapshot_file(&oauth_path, oauth_raw, true)?;
            touched.push(oauth_path);
        }

        let settings_path = gemini_dir.join("settings.json");
        let existing_settings = if settings_path.exists() {
            Some(fs::read(&settings_path)?)
        } else {
            None
        };
        let merged_settings = Self::merge_settings_json(existing_settings.as_deref(), payload)?;
        atomic_write_file(&settings_path, &merged_settings, false)?;
        touched.push(settings_path);

        let env_path = gemini_dir.join(".env");
        let existing_env = if env_path.exists() {
            fs::read_to_string(&env_path).ok()
        } else {
            None
        };
        if payload.api_key.is_some()
            || payload.base_url.is_some()
            || payload.model.is_some()
            || !payload.extra_env.is_empty()
            || payload.files.contains_key(ENV_KEY)
            || existing_env.is_some()
        {
            let env_content = Self::build_dotenv(payload, existing_env.as_deref());
            atomic_write_file(&env_path, env_content.as_bytes(), true)?;
            touched.push(env_path);
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let gemini_dir = instance_dir.join(".gemini");
        fs::create_dir_all(&gemini_dir)?;

        if let Some(oauth_raw) = payload.files.get(OAUTH_CREDS_KEY) {
            write_snapshot_file(&gemini_dir.join("oauth_creds.json"), oauth_raw, true)?;
        }

        let live_settings = user_home.join(".gemini").join("settings.json");
        let existing_settings = if live_settings.exists() {
            fs::read(&live_settings).ok()
        } else {
            None
        };
        let merged_settings = Self::merge_settings_json(existing_settings.as_deref(), payload)?;
        atomic_write_file(&gemini_dir.join("settings.json"), &merged_settings, false)?;

        let env_content = Self::build_dotenv(payload, None);
        if !env_content.is_empty() {
            atomic_write_file(&gemini_dir.join(".env"), env_content.as_bytes(), true)?;
        }

        let mut env = HashMap::new();
        env.insert(
            "GEMINI_CLI_HOME".to_string(),
            instance_dir.display().to_string(),
        );
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("GEMINI_API_KEY".to_string(), api_key.trim().to_string());
        }
        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert(
                "GOOGLE_GEMINI_BASE_URL".to_string(),
                base_url.trim().to_string(),
            );
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("GEMINI_MODEL".to_string(), model.trim().to_string());
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let gemini_dir = user_home.join(".gemini");
        let mut parts = Vec::new();

        let env_path = gemini_dir.join(".env");
        if env_path.exists() {
            if let Ok(raw) = fs::read_to_string(&env_path) {
                let vars = Self::parse_dotenv(&raw);
                if let Some(key) = vars.get("GEMINI_API_KEY").filter(|s| !s.is_empty()) {
                    parts.push(format!("API Key ({})", mask_secret(key)));
                }
            }
        }

        let oauth_path = gemini_dir.join("oauth_creds.json");
        if oauth_path.exists() {
            if let Ok(bytes) = fs::read(&oauth_path) {
                if let Some(email) = Self::extract_email_from_oauth(&bytes) {
                    parts.push(format!("OAuth ({email})"));
                } else {
                    parts.push("OAuth (oauth_creds.json)".to_string());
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

        if let Some(url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("baseUrl".to_string(), url.to_string());
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("model".to_string(), model.to_string());
        }

        if let Some(oauth_raw) = payload.files.get(OAUTH_CREDS_KEY) {
            details.insert("authType".to_string(), "Google OAuth".to_string());
            match decode_snapshot_bytes(oauth_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => {
                    let has_refresh = val
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());
                    let has_access = val
                        .get("access_token")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.trim().is_empty());

                    details.insert("hasRefreshToken".to_string(), has_refresh.to_string());
                    details.insert("hasAccessToken".to_string(), has_access.to_string());

                    if let Some(id_token) = val.get("id_token").and_then(Value::as_str) {
                        if let Some((_, Some(email))) = inspect_jwt(id_token) {
                            details.insert("account".to_string(), email);
                        }
                    }

                    if let Some(exp) = val.get("expiry_date").and_then(Value::as_i64) {
                        let (ok, status, msg, dt_str) =
                            format_expiry_status(exp, has_refresh);
                        details.insert("expiresAt".to_string(), dt_str);
                        return ProfileCheckResult {
                            ok,
                            status: status.to_string(),
                            message: msg,
                            details,
                            checked_at,
                        };
                    }

                    if has_access || has_refresh {
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Gemini OAuth 凭证结构完整".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "Gemini oauth_creds.json 缺少有效的 token 字段".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Gemini oauth_creds.json 解析失败: {e}"),
                        details,
                        checked_at,
                    };
                }
            }
        }

        if let Some(api_key) = payload.api_key.as_deref() {
            details.insert("authType".to_string(), "Gemini API Key".to_string());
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
                message: "Gemini API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Gemini API Key 或 OAuth 凭证".to_string(),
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
    fn gemini_apply_and_isolate_preserves_settings() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let gemini_dir = home.join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::write(
            gemini_dir.join("settings.json"),
            r#"{"theme":"Default","security":{"auth":{"selectedType":"oauth-personal"}}}"#,
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("AIzaSyTest1234567890".into()),
            base_url: None,
            model: Some("gemini-2.5-pro".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = GeminiProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(gemini_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(updated["theme"], "Default");
        assert_eq!(updated["security"]["auth"]["selectedType"], "gemini-api-key");

        let env_str = fs::read_to_string(gemini_dir.join(".env")).unwrap();
        assert!(env_str.contains("GEMINI_API_KEY=AIzaSyTest1234567890"));

        let inst_dir = tmp.path().join("inst-gemini");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("GEMINI_CLI_HOME").map(String::as_str),
            Some(inst_dir.to_string_lossy().as_ref())
        );
        assert!(inst_dir.join(".gemini").join(".env").exists());
    }

    #[test]
    fn gemini_switch_back_clears_stale_dotenv_url_and_model() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let gemini_dir = home.join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::write(
            gemini_dir.join(".env"),
            "GEMINI_API_KEY=old-key\nGOOGLE_GEMINI_BASE_URL=https://relay.example.com\nGEMINI_MODEL=gemini-old\nOTHER_KEEP=1\n",
        )
        .unwrap();

        // OAuth snapshot profile: no api_key / base_url / model.
        let mut files = HashMap::new();
        files.insert(
            OAUTH_CREDS_KEY.to_string(),
            json!({
                "access_token": "ga",
                "refresh_token": "gr",
                "id_token": "x"
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        GeminiProvider.apply_to_default(&home, &payload).unwrap();
        let env_str = fs::read_to_string(gemini_dir.join(".env")).unwrap();
        assert!(!env_str.contains("GOOGLE_GEMINI_BASE_URL"));
        assert!(!env_str.contains("GEMINI_MODEL="));
        assert!(env_str.contains("OTHER_KEEP=1"));
        assert!(!env_str.contains("GEMINI_API_KEY"));

        // Snapshot-provided URL/model are part of the profile and survive.
        let mut files2 = HashMap::new();
        files2.insert(
            ENV_KEY.to_string(),
            "GOOGLE_GEMINI_BASE_URL=https://snap.example.com\nGEMINI_MODEL=gemini-snap\n".to_string(),
        );
        let payload2 = SecretPayload {
            files: files2,
            ..Default::default()
        };
        GeminiProvider.apply_to_default(&home, &payload2).unwrap();
        let env_str2 = fs::read_to_string(gemini_dir.join(".env")).unwrap();
        assert!(env_str2.contains("GOOGLE_GEMINI_BASE_URL=https://snap.example.com"));
        assert!(env_str2.contains("GEMINI_MODEL=gemini-snap"));
    }

    #[test]
    fn gemini_settings_selected_type_from_snapshot_without_leak() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let gemini_dir = home.join(".gemini");
        fs::create_dir_all(&gemini_dir).unwrap();
        fs::write(
            gemini_dir.join("settings.json"),
            r#"{"theme":"Default","security":{"auth":{"selectedType":"oauth-personal"}}}"#,
        )
        .unwrap();

        // OAuth snapshot whose settings.json carries gemini-api-key: merged output
        // must honor it (and no leak: repeated calls stay correct).
        let mut files = HashMap::new();
        files.insert(
            OAUTH_CREDS_KEY.to_string(),
            json!({"access_token": "ga", "refresh_token": "gr"}).to_string(),
        );
        files.insert(
            SETTINGS_KEY.to_string(),
            r#"{"security":{"auth":{"selectedType":"gemini-api-key"}}}"#.to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        let provider = GeminiProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let updated: Value = serde_json::from_str(
            &fs::read_to_string(gemini_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(updated["theme"], "Default");
        assert_eq!(updated["security"]["auth"]["selectedType"], "gemini-api-key");

        // API-key profile still selects gemini-api-key (leak-free code path).
        let payload_key = SecretPayload {
            api_key: Some("AIzaSyTest9999".into()),
            ..Default::default()
        };
        provider.apply_to_default(&home, &payload_key).unwrap();
        let updated_key: Value = serde_json::from_str(
            &fs::read_to_string(gemini_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(updated_key["security"]["auth"]["selectedType"], "gemini-api-key");
    }
}
