use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, format_expiry_status, inspect_jwt, mask_secret,
    now_iso, validate_api_key_basic, validate_rel_path, write_snapshot_file, AgentProvider,
};
use crate::backup::atomic_write_file;
use crate::models::{ProfileCheckResult, SecretPayload};
use aes_gcm::{aead::Aead, Aes256Gcm, KeyInit, Nonce};
use anyhow::{bail, Context, Result};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CREDENTIALS_KEY: &str = "v2/credentials.json";
pub const CREDENTIAL_SECRET_KEY: &str = "v2/credential-secret";
pub const TELEMETRY_STATE_KEY: &str = "v2/telemetry-state.json";
pub const CONFIG_KEY: &str = "v2/config.json";
pub const CLI_CONFIG_KEY: &str = "cli/config.json";
pub const DEFAULT_BASE_URL: &str = "https://open.bigmodel.cn/api/anthropic";

const V2_CAPTURE_FILES: &[&str] = &[
    "credentials.json",
    "credential-secret",
    "telemetry-state.json",
    "config.json",
    "provider_config.json",
    "setting.json",
];

pub struct ZcodeProvider;

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(input);
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn decode_b64url(s: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| URL_SAFE.decode(s))
        .ok()
}

fn open_aes_gcm(payload: &str, key: &[u8; 32]) -> Option<String> {
    let mut parts = payload.split('.');
    let iv = decode_b64url(parts.next()?)?;
    let tag = decode_b64url(parts.next()?)?;
    let ct = decode_b64url(parts.next()?)?;
    if parts.next().is_some() || iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    let mut combined = Vec::with_capacity(ct.len() + tag.len());
    combined.extend_from_slice(&ct);
    combined.extend_from_slice(&tag);
    let cipher = Aes256Gcm::new(key.into());
    let plain = cipher
        .decrypt(Nonce::from_slice(&iv), combined.as_slice())
        .ok()?;
    String::from_utf8(plain).ok()
}

impl ZcodeProvider {
    pub fn is_encrypted_value(val: &str) -> bool {
        let trimmed = val.trim();
        trimmed.starts_with("enc:v1:") || trimmed.starts_with("enc:v2:")
    }

    pub fn has_encrypted_credentials(val: &Value) -> bool {
        val.as_object().is_some_and(|obj| {
            obj.values()
                .filter_map(Value::as_str)
                .any(Self::is_encrypted_value)
        })
    }

    /// Decrypt a single ZCode `enc:v2:env:` or `enc:v1:` credential value using `v2/credential-secret`
    /// (or `ZCODE_CREDENTIAL_SECRET` env var). Returns `Some(plaintext)` on success or if already plaintext.
    pub fn decrypt_credential_value(raw: &str, secret_bytes: Option<&[u8]>) -> Option<String> {
        let trimmed = raw.trim();
        if !trimmed.starts_with("enc:") {
            return Some(trimmed.to_string());
        }
        let env_secret = std::env::var("ZCODE_CREDENTIAL_SECRET")
            .ok()
            .filter(|s| !s.is_empty())
            .map(String::into_bytes);
        let secret = secret_bytes
            .filter(|b| !b.is_empty())
            .or(env_secret.as_deref());

        if let Some(rest) = trimmed.strip_prefix("enc:v2:env:") {
            let (fp, payload) = rest.split_once(':')?;
            let sec = secret?;
            let key = sha256_bytes(sec);
            let fp_full = hex_lower(&sha256_bytes(&key));
            if fp != &fp_full[..24] {
                return None;
            }
            return open_aes_gcm(payload, &key);
        }

        if let Some(rest) = trimmed.strip_prefix("enc:v1:") {
            if let Some(sec) = secret {
                let k1 = sha256_bytes(sec);
                if let Some(plain) = open_aes_gcm(rest, &k1) {
                    return Some(plain);
                }
                if let Ok(sec_str) = std::str::from_utf8(sec) {
                    let trimmed_sec = sec_str.trim().as_bytes();
                    if trimmed_sec != sec {
                        let k2 = sha256_bytes(trimmed_sec);
                        if let Some(plain) = open_aes_gcm(rest, &k2) {
                            return Some(plain);
                        }
                    }
                }
            }
            return None;
        }

        None
    }

    /// Return a decrypted view of `v2/credentials.json` (in-memory only; never mutates stored snapshot).
    pub fn decrypt_credentials_value(val: &Value, secret_bytes: Option<&[u8]>) -> Value {
        let Some(obj) = val.as_object() else {
            return val.clone();
        };
        let mut out = Map::with_capacity(obj.len());
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if Self::is_encrypted_value(s) {
                    if let Some(plain) = Self::decrypt_credential_value(s, secret_bytes) {
                        out.insert(k.clone(), Value::String(plain));
                        continue;
                    }
                }
            }
            out.insert(k.clone(), v.clone());
        }
        Value::Object(out)
    }

    pub fn decode_secret_from_payload(payload: &SecretPayload) -> Option<Vec<u8>> {
        payload
            .files
            .get(CREDENTIAL_SECRET_KEY)
            .and_then(|raw| decode_snapshot_bytes(raw).ok())
            .filter(|b| !b.is_empty())
    }

    pub fn extract_device_mid(payload: &SecretPayload, user_home: Option<&Path>) -> String {
        if let Some(raw) = payload.files.get(TELEMETRY_STATE_KEY) {
            if let Ok(bytes) = decode_snapshot_bytes(raw) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(mid) = val
                        .get("deviceMid")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return mid.to_string();
                    }
                }
            }
        }
        if let Some(home) = user_home {
            let p = home.join(".zcode").join("v2").join("telemetry-state.json");
            if let Ok(bytes) = fs::read(p) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(mid) = val
                        .get("deviceMid")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        return mid.to_string();
                    }
                }
            }
        }
        "00000000-0000-4000-8000-000000000001".to_string()
    }

    pub fn extract_oauth_access_token(val: &Value) -> Option<(String, String)> {
        let obj = val.as_object()?;
        let active = obj
            .get("oauth:active_provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !Self::is_encrypted_value(s));

        if let Some(provider) = active {
            let key = format!("oauth:{provider}:access_token");
            if let Some(tok) = obj
                .get(&key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !Self::is_encrypted_value(s))
            {
                return Some((provider.to_string(), tok.to_string()));
            }
        }
        for provider in ["bigmodel", "zai"] {
            let key = format!("oauth:{provider}:access_token");
            if let Some(tok) = obj
                .get(&key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !Self::is_encrypted_value(s))
            {
                return Some((provider.to_string(), tok.to_string()));
            }
        }
        None
    }

    pub fn extract_plaintext_jwt(val: &Value) -> Option<String> {
        let raw = val
            .get("zcodejwttoken")
            .or_else(|| val.get("zcode_jwt_token"))
            .or_else(|| val.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !Self::is_encrypted_value(s))?;
        Some(raw.to_string())
    }

    pub fn extract_hint_from_credentials(bytes: &[u8]) -> Option<String> {
        Self::extract_hint_from_credentials_with_secret(bytes, None)
    }

    pub fn extract_hint_from_credentials_with_secret(
        bytes: &[u8],
        secret_bytes: Option<&[u8]>,
    ) -> Option<String> {
        let raw_val: Value = serde_json::from_slice(bytes).ok()?;
        let val = Self::decrypt_credentials_value(&raw_val, secret_bytes);
        let obj = val.as_object()?;
        if let Some(active) = obj
            .get("oauth:active_provider")
            .and_then(Value::as_str)
            .filter(|s| !Self::is_encrypted_value(s))
        {
            let user_key = format!("oauth:{active}:user_info");
            if let Some(raw_info) = obj.get(&user_key).and_then(Value::as_str) {
                if let Ok(info) = serde_json::from_str::<Value>(raw_info) {
                    for field in ["email", "displayName", "username", "nickname", "name"] {
                        if let Some(label) = info
                            .get(field)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            return Some(format!("{label} ({active})"));
                        }
                    }
                }
            }
        }
        for key in ["email", "user_email"] {
            if let Some(email) = obj
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && !Self::is_encrypted_value(s))
            {
                return Some(email.to_string());
            }
        }
        if let Some(jwt) = Self::extract_plaintext_jwt(&val) {
            if let Some((_, Some(email))) = inspect_jwt(&jwt) {
                return Some(email);
            }
            return Some(format!("ZCode JWT ({})", mask_secret(&jwt)));
        }
        if let Some((provider, tok)) = Self::extract_oauth_access_token(&val) {
            return Some(format!("ZCode {provider} ({})", mask_secret(&tok)));
        }
        if Self::has_encrypted_credentials(&val) {
            return Some("ZCode 加密凭据快照".to_string());
        }
        None
    }

    fn extract_api_fields_from_config(val: &Value) -> (Option<String>, Option<String>, Option<String>) {
        let mut api_key = val
            .get("apiKey")
            .or_else(|| val.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut base_url = val
            .get("baseUrl")
            .or_else(|| val.get("baseURL"))
            .or_else(|| val.get("base_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let model = val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        if api_key.is_none() {
            if let Some(providers) = val.get("provider").and_then(Value::as_object) {
                for pid in ["builtin:bigmodel", "builtin:zai"] {
                    if let Some(opts) = providers.get(pid).and_then(|p| p.get("options")) {
                        if api_key.is_none() {
                            api_key = opts
                                .get("apiKey")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                        }
                        if base_url.is_none() {
                            base_url = opts
                                .get("baseURL")
                                .or_else(|| opts.get("baseUrl"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                        }
                    }
                }
            }
        }
        (api_key, base_url, model)
    }

    fn merge_api_config_json(existing: Option<&[u8]>, payload: &SecretPayload) -> Result<Vec<u8>> {
        let mut root: Value = match existing {
            Some(bytes) if !bytes.is_empty() => serde_json::from_slice(bytes)
                .context("existing ZCode v2/config.json is not valid JSON")?,
            _ => json!({}),
        };
        let obj = root
            .as_object_mut()
            .context("ZCode v2/config.json root must be a JSON object")?;

        let api_key = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let base_url = payload
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BASE_URL);
        let provider_name = if base_url.contains("api.z.ai") {
            "zai"
        } else if base_url.contains("bigmodel") {
            "bigmodel"
        } else {
            "custom"
        };

        if let Some(existing_provider) = obj.get_mut("provider").and_then(Value::as_object_mut) {
            let pid = if provider_name == "zai" {
                "builtin:zai"
            } else {
                "builtin:bigmodel"
            };
            let entry = existing_provider
                .entry(pid.to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Some(p_obj) = entry.as_object_mut() {
                p_obj.insert("enabled".to_string(), Value::Bool(true));
                let opts = p_obj
                    .entry("options".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !opts.is_object() {
                    *opts = Value::Object(Map::new());
                }
                if let Some(opts_obj) = opts.as_object_mut() {
                    if !api_key.is_empty() {
                        opts_obj.insert("apiKey".to_string(), Value::String(api_key.to_string()));
                    }
                    opts_obj.insert("baseURL".to_string(), Value::String(base_url.to_string()));
                }
            }
        } else {
            obj.insert(
                "provider".to_string(),
                Value::String(provider_name.to_string()),
            );
        }

        if !api_key.is_empty() {
            obj.insert("apiKey".to_string(), Value::String(api_key.to_string()));
        }
        obj.insert("baseUrl".to_string(), Value::String(base_url.to_string()));
        if let Some(model) = payload.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("model".to_string(), Value::String(model.to_string()));
        }

        serde_json::to_vec_pretty(&root).context("failed to serialize ZCode v2/config.json")
    }
}

impl AgentProvider for ZcodeProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let zcode_dir = user_home.join(".zcode");
        let v2_dir = zcode_dir.join("v2");
        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();
        let live_secret = fs::read(v2_dir.join("credential-secret")).ok();

        for name in V2_CAPTURE_FILES {
            let path = v2_dir.join(name);
            if path.exists() && path.is_file() {
                let bytes = fs::read(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                let key = format!("v2/{name}");
                if *name == "credentials.json" {
                    if let Some(h) = Self::extract_hint_from_credentials_with_secret(
                        &bytes,
                        live_secret.as_deref(),
                    ) {
                        hints.push(h);
                    }
                } else if *name == "config.json" {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        let (ak, bu, m) = Self::extract_api_fields_from_config(&val);
                        if payload.api_key.is_none() {
                            if let Some(ref k) = ak {
                                if hints.is_empty() {
                                    hints.push(format!("API Key ({})", mask_secret(k)));
                                }
                            }
                            payload.api_key = ak;
                        }
                        if payload.base_url.is_none() {
                            payload.base_url = bu;
                        }
                        if payload.model.is_none() {
                            payload.model = m;
                        }
                    }
                }
                payload.files.insert(key, encode_snapshot_bytes(&bytes));
            }
        }

        let cli_cfg = zcode_dir.join("cli").join("config.json");
        if cli_cfg.exists() && cli_cfg.is_file() {
            let bytes = fs::read(&cli_cfg)
                .with_context(|| format!("failed to read {}", cli_cfg.display()))?;
            payload
                .files
                .insert(CLI_CONFIG_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if payload.files.is_empty() {
            bail!(
                "未在本机检测到 ZCode 凭据或配置（~/.zcode/v2/ 或 ~/.zcode/cli/config.json）"
            );
        }

        let hint = if hints.is_empty() {
            "ZCode Snapshot (App/CLI 共享 ~/.zcode/v2)".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let zcode_dir = user_home.join(".zcode");
        let v2_dir = zcode_dir.join("v2");
        let mut targets: Vec<PathBuf> = V2_CAPTURE_FILES.iter().map(|f| v2_dir.join(f)).collect();
        targets.push(zcode_dir.join("cli").join("config.json"));
        targets
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        let zcode_dir = user_home.join(".zcode");
        let v2_dir = zcode_dir.join("v2");
        fs::create_dir_all(&v2_dir)
            .with_context(|| format!("failed to create {}", v2_dir.display()))?;

        for (rel, content) in &payload.files {
            validate_rel_path(Path::new(rel))?;
            let dst = zcode_dir.join(rel);
            let mode_0600 = rel == CREDENTIALS_KEY || rel == CREDENTIAL_SECRET_KEY || rel == CONFIG_KEY;
            write_snapshot_file(&dst, content, mode_0600)?;
            touched.push(dst);
        }

        if payload
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            let config_path = v2_dir.join("config.json");
            let existing = if config_path.exists() {
                Some(fs::read(&config_path)?)
            } else {
                None
            };
            let merged = Self::merge_api_config_json(existing.as_deref(), payload)?;
            atomic_write_file(&config_path, &merged, true)?;
            if !touched.contains(&config_path) {
                touched.push(config_path);
            }
        }

        Ok(touched)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        let data_dir = instance_dir.join("data");
        let zcode_root = data_dir.join(".zcode");
        let v2_dir = zcode_root.join("v2");
        let electron_dir = instance_dir.join("electron");
        let session_dir = instance_dir.join("session");

        fs::create_dir_all(&v2_dir)?;
        fs::create_dir_all(&electron_dir)?;
        fs::create_dir_all(&session_dir)?;

        for (rel, content) in &payload.files {
            validate_rel_path(Path::new(rel))?;
            let dst = zcode_root.join(rel);
            let mode_0600 = rel == CREDENTIALS_KEY || rel == CREDENTIAL_SECRET_KEY || rel == CONFIG_KEY;
            write_snapshot_file(&dst, content, mode_0600)?;
        }

        if payload
            .api_key
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            let cfg_dst = v2_dir.join("config.json");
            let base = if cfg_dst.exists() {
                fs::read(&cfg_dst).ok()
            } else {
                let live_cfg = user_home.join(".zcode").join("v2").join("config.json");
                if live_cfg.exists() {
                    fs::read(&live_cfg).ok()
                } else {
                    None
                }
            };
            let merged = Self::merge_api_config_json(base.as_deref(), payload)?;
            atomic_write_file(&cfg_dst, &merged, true)?;
        }

        // Shallow isolation: share ~/.zcode/cli/db via symlink while keeping credentials/config isolated.
        let zcode_cli_dir = zcode_root.join("cli");
        fs::create_dir_all(&zcode_cli_dir)?;
        super::symlink_if_target_exists(
            &user_home.join(".zcode").join("cli").join("db"),
            &zcode_cli_dir.join("db"),
        )?;
        super::link_host_dev_env(user_home, &data_dir)?;

        let mut env = HashMap::new();
        let data_str = data_dir.display().to_string();
        env.insert("ZCODE_DATA_BASE_DIR".to_string(), data_str.clone());
        env.insert("ZCODE_HOME".to_string(), zcode_root.display().to_string());
        env.insert(
            "ZCODE_CREDENTIALS_FILE".to_string(),
            v2_dir.join("credentials.json").display().to_string(),
        );
        env.insert(
            "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE".to_string(),
            v2_dir.join("provider_config.json").display().to_string(),
        );
        let secret_file = v2_dir.join("credential-secret");
        if secret_file.exists() {
            env.insert(
                "ZCODE_CREDENTIAL_SECRET_FILE".to_string(),
                secret_file.display().to_string(),
            );
        }
        env.insert("ZCODE_DESKTOP_HOME_DIR".to_string(), data_str.clone());
        env.insert(
            "ZCODE_DESKTOP_USER_DATA_DIR".to_string(),
            electron_dir.display().to_string(),
        );
        env.insert(
            "ZCODE_DESKTOP_SESSION_DATA_DIR".to_string(),
            session_dir.display().to_string(),
        );
        env.insert("HOME".to_string(), data_str);

        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("ANTHROPIC_API_KEY".to_string(), api_key.trim().to_string());
            env.insert("ZCODE_API_KEY".to_string(), api_key.trim().to_string());
        }
        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert(
                "ANTHROPIC_BASE_URL".to_string(),
                base_url.trim().to_string(),
            );
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let v2_dir = user_home.join(".zcode").join("v2");
        let creds_path = v2_dir.join("credentials.json");
        let config_path = v2_dir.join("config.json");
        let provider_config_path = v2_dir.join("provider_config.json");

        let mut parts = Vec::new();
        let live_secret = fs::read(v2_dir.join("credential-secret")).ok();
        if creds_path.exists() {
            if let Ok(bytes) = fs::read(&creds_path) {
                if let Some(hint) = Self::extract_hint_from_credentials_with_secret(
                    &bytes,
                    live_secret.as_deref(),
                ) {
                    parts.push(hint);
                } else {
                    parts.push("credentials.json".to_string());
                }
            }
        }
        if config_path.exists() {
            if let Ok(bytes) = fs::read(&config_path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    let (ak, _, _) = Self::extract_api_fields_from_config(&val);
                    if let Some(key) = ak {
                        parts.push(format!("API Key ({})", mask_secret(&key)));
                    } else if parts.is_empty() {
                        parts.push("config.json".to_string());
                    }
                }
            }
        }
        if parts.is_empty() && provider_config_path.exists() {
            parts.push("provider_config.json".to_string());
        }

        if parts.is_empty() {
            (false, "未检测到默认鉴权".to_string())
        } else {
            (true, format!("{}（App/CLI 共享 ~/.zcode/v2）", parts.join(" · ")))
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

        if let Some(creds_raw) = payload.files.get(CREDENTIALS_KEY) {
            let secret_bytes = Self::decode_secret_from_payload(payload);
            match decode_snapshot_bytes(creds_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(raw_val) => {
                    let was_encrypted = Self::has_encrypted_credentials(&raw_val);
                    let val = Self::decrypt_credentials_value(&raw_val, secret_bytes.as_deref());
                    if let Some(hint) = decode_snapshot_bytes(creds_raw)
                        .ok()
                        .and_then(|b| {
                            Self::extract_hint_from_credentials_with_secret(
                                &b,
                                secret_bytes.as_deref(),
                            )
                        })
                        .filter(|h| !h.contains("加密凭据快照"))
                    {
                        details.insert("account".to_string(), hint);
                    }
                    if let Some((provider, tok)) = Self::extract_oauth_access_token(&val) {
                        details.insert(
                            "authType".to_string(),
                            if was_encrypted {
                                format!("ZCode OAuth ({provider}, 已解密)")
                            } else {
                                format!("ZCode OAuth ({provider})")
                            },
                        );
                        details.insert("maskedToken".to_string(), mask_secret(&tok));
                        if let Some(jwt) = Self::extract_plaintext_jwt(&val) {
                            if let Some((Some(exp_ts), _)) = inspect_jwt(&jwt) {
                                let has_refresh = val
                                    .as_object()
                                    .is_some_and(|o| o.keys().any(|k| k.ends_with("refresh_token")));
                                let (ok, status, msg, dt_str) =
                                    format_expiry_status(exp_ts, has_refresh);
                                details.insert("expiresAt".to_string(), dt_str);
                                return ProfileCheckResult {
                                    ok,
                                    status: status.to_string(),
                                    message: msg,
                                    details,
                                    checked_at,
                                };
                            }
                        }
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: if was_encrypted {
                                format!("ZCode {provider} 加密凭据已通过 credential-secret 解密，支持换号与配额查询")
                            } else {
                                format!("ZCode {provider} OAuth 凭据完整")
                            },
                            details,
                            checked_at,
                        };
                    }

                    if let Some(jwt) = Self::extract_plaintext_jwt(&val) {
                        details.insert("authType".to_string(), "ZCode JWT".to_string());
                        if let Some((exp, email)) = inspect_jwt(&jwt) {
                            if let Some(e) = email {
                                details.insert("account".to_string(), e);
                            }
                            if let Some(exp_ts) = exp {
                                let has_refresh = val
                                    .as_object()
                                    .is_some_and(|o| o.keys().any(|k| k.ends_with("refresh_token")));
                                let (ok, status, msg, dt_str) =
                                    format_expiry_status(exp_ts, has_refresh);
                                details.insert("expiresAt".to_string(), dt_str);
                                return ProfileCheckResult {
                                    ok,
                                    status: status.to_string(),
                                    message: msg,
                                    details,
                                    checked_at,
                                };
                            }
                        }
                        details.insert("maskedToken".to_string(), mask_secret(&jwt));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: if was_encrypted {
                                "ZCode 加密凭据已解密（JWT 完整）".to_string()
                            } else {
                                "ZCode 明文 JWT 凭据完整".to_string()
                            },
                            details,
                            checked_at,
                        };
                    }

                    if Self::has_encrypted_credentials(&val) {
                        details.insert("authType".to_string(), "Encrypted Snapshot".to_string());
                        return ProfileCheckResult {
                            ok: true,
                            status: "warning".to_string(),
                            message: "检测到 ZCode enc:v1/enc:v2 密文格式且缺少对应解密密钥（可切换还原，远程配额需本机 v2/credential-secret 或明文 JWT）".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "ZCode v2/credentials.json 未包含有效的 JWT 或 OAuth 凭据字段".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("ZCode v2/credentials.json 解析失败: {e}"),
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
                message: "ZCode API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        if let Some(cfg_raw) = payload.files.get(CONFIG_KEY) {
            if let Ok(bytes) = decode_snapshot_bytes(cfg_raw) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    let (ak, _, _) = Self::extract_api_fields_from_config(&val);
                    if let Some(key) = ak {
                        details.insert("authType".to_string(), "Config Snapshot".to_string());
                        details.insert("maskedKey".to_string(), mask_secret(&key));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "ZCode v2/config.json API Key 快照完整".to_string(),
                            details,
                            checked_at,
                        };
                    }
                }
            }
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 ZCode 凭据或 API Key".to_string(),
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
    fn zcode_capture_apply_isolate_and_check_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let v2_dir = home.join(".zcode").join("v2");
        let cli_dir = home.join(".zcode").join("cli");
        fs::create_dir_all(&v2_dir).unwrap();
        fs::create_dir_all(&cli_dir).unwrap();
        fs::write(
            v2_dir.join("credentials.json"),
            r#"{"zcodejwttoken":"enc:v2:deadbeef"}"#,
        )
        .unwrap();
        fs::write(
            v2_dir.join("config.json"),
            r#"{"theme":"dark","customKeep":true}"#,
        )
        .unwrap();
        fs::write(cli_dir.join("config.json"), r#"{"cliMode":"tui"}"#).unwrap();

        let provider = ZcodeProvider;
        let (detected, summary) = provider.detect_live_summary(&home);
        assert!(detected);
        assert!(summary.contains("~/.zcode/v2"));

        let (captured, _) = provider.capture_live(&home).unwrap();
        assert!(captured.files.contains_key(CREDENTIALS_KEY));
        assert!(captured.files.contains_key(CLI_CONFIG_KEY));

        let check_enc = provider.check_payload(&captured);
        assert!(check_enc.ok);
        assert_eq!(check_enc.status, "warning");

        let api_payload = SecretPayload {
            api_key: Some("zcode-key-123456".into()),
            base_url: None,
            model: Some("glm-4.5".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };
        provider.apply_to_default(&home, &api_payload).unwrap();
        let updated: Value =
            serde_json::from_str(&fs::read_to_string(v2_dir.join("config.json")).unwrap()).unwrap();
        assert_eq!(updated["theme"], "dark");
        assert_eq!(updated["customKeep"], true);
        assert_eq!(updated["apiKey"], "zcode-key-123456");
        assert_eq!(updated["baseUrl"], DEFAULT_BASE_URL);
        assert_eq!(updated["model"], "glm-4.5");

        let inst_dir = tmp.path().join("inst-zcode");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &api_payload)
            .unwrap();
        assert_eq!(
            env.get("ZCODE_DATA_BASE_DIR").map(String::as_str),
            Some(inst_dir.join("data").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ZCODE_HOME").map(String::as_str),
            Some(inst_dir.join("data/.zcode").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ZCODE_CREDENTIALS_FILE").map(String::as_str),
            Some(
                inst_dir
                    .join("data/.zcode/v2/credentials.json")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            env.get("ZCODE_DESKTOP_USER_DATA_DIR").map(String::as_str),
            Some(inst_dir.join("electron").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ZCODE_DESKTOP_SESSION_DATA_DIR").map(String::as_str),
            Some(inst_dir.join("session").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ZCODE_API_KEY").map(String::as_str),
            Some("zcode-key-123456")
        );
        assert!(inst_dir.join("data/.zcode/v2/config.json").exists());
    }

    #[test]
    fn zcode_shallow_isolation_symlinks_cli_db_and_safe_cleanup() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_db = home.join(".zcode").join("cli").join("db");
        fs::create_dir_all(&host_db).unwrap();
        fs::write(host_db.join("db.sqlite"), b"sqlite").unwrap();

        let payload = SecretPayload {
            api_key: Some("zcode-key-abc".into()),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst-zcode-shallow");
        ZcodeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let inst_db = inst_dir.join("data/.zcode/cli/db");
        #[cfg(unix)]
        assert!(fs::symlink_metadata(&inst_db)
            .unwrap()
            .file_type()
            .is_symlink());

        fs::remove_dir_all(&inst_dir).unwrap();
        assert!(host_db.join("db.sqlite").exists());
    }

    #[test]
    fn zcode_enc_v2_env_credentials_decrypt_cleanly() {
        fn encrypt_v2_env(plaintext: &str, secret: &[u8], iv: [u8; 12]) -> String {
            let key = sha256_bytes(secret);
            let fp_full = hex_lower(&sha256_bytes(&key));
            let fp24 = &fp_full[..24];
            let cipher = Aes256Gcm::new((&key).into());
            let combined = cipher
                .encrypt(Nonce::from_slice(&iv), plaintext.as_bytes())
                .unwrap();
            let (ct, tag) = combined.split_at(combined.len() - 16);
            format!(
                "enc:v2:env:{fp24}:{}.{}.{}",
                URL_SAFE_NO_PAD.encode(iv),
                URL_SAFE_NO_PAD.encode(tag),
                URL_SAFE_NO_PAD.encode(ct)
            )
        }

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let v2_dir = home.join(".zcode").join("v2");
        fs::create_dir_all(&v2_dir).unwrap();

        let secret = b"mock-zcode-credential-secret-2026";
        fs::write(v2_dir.join("credential-secret"), secret).unwrap();

        let user_info = r#"{"email":"zcode-user@bigmodel.cn","displayName":"ZCode User"}"#;
        let access_token = "bm-oauth-access-token-xyz123456";
        let jwt_payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"u1","email":"zcode-user@bigmodel.cn","exp":4102444800}"#);
        let jwt_token = format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#),
            jwt_payload,
            URL_SAFE_NO_PAD.encode(b"sig")
        );

        let creds_json = json!({
            "oauth:active_provider": encrypt_v2_env("bigmodel", secret, [1u8; 12]),
            "oauth:bigmodel:user_info": encrypt_v2_env(user_info, secret, [2u8; 12]),
            "oauth:bigmodel:access_token": encrypt_v2_env(access_token, secret, [3u8; 12]),
            "zcodejwttoken": encrypt_v2_env(&jwt_token, secret, [4u8; 12]),
        });
        fs::write(
            v2_dir.join("credentials.json"),
            serde_json::to_vec(&creds_json).unwrap(),
        )
        .unwrap();

        let provider = ZcodeProvider;

        let (detected, summary) = provider.detect_live_summary(&home);
        assert!(detected);
        assert!(
            summary.contains("zcode-user@bigmodel.cn (bigmodel)"),
            "unexpected summary: {summary}"
        );

        let (captured, hint) = provider.capture_live(&home).unwrap();
        assert!(captured.files.contains_key(CREDENTIALS_KEY));
        assert!(captured.files.contains_key(CREDENTIAL_SECRET_KEY));
        assert!(hint.contains("zcode-user@bigmodel.cn (bigmodel)"));

        let check = provider.check_payload(&captured);
        assert!(check.ok, "unexpected check failure: {}", check.message);
        assert_eq!(check.status, "valid");
        assert_eq!(
            check.details.get("account").map(String::as_str),
            Some("zcode-user@bigmodel.cn (bigmodel)")
        );
        assert_eq!(
            check.details.get("authType").map(String::as_str),
            Some("ZCode OAuth (bigmodel, 已解密)")
        );

        let raw_creds: Value = serde_json::from_slice(
            &decode_snapshot_bytes(captured.files.get(CREDENTIALS_KEY).unwrap()).unwrap(),
        )
        .unwrap();
        let decoded_secret = ZcodeProvider::decode_secret_from_payload(&captured).unwrap();
        let decrypted =
            ZcodeProvider::decrypt_credentials_value(&raw_creds, Some(&decoded_secret));
        assert_eq!(
            ZcodeProvider::extract_oauth_access_token(&decrypted),
            Some(("bigmodel".to_string(), access_token.to_string()))
        );
        assert_eq!(
            ZcodeProvider::extract_plaintext_jwt(&decrypted),
            Some(jwt_token)
        );
    }
}
