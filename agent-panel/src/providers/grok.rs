use super::{
    decode_snapshot_bytes, encode_snapshot_bytes, format_expiry_status, inspect_jwt, mask_secret,
    now_iso, validate_api_key_basic, write_snapshot_file, AgentProvider, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use chrono::DateTime;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::{value, DocumentMut, Item, Table};

pub const AUTH_FILE_KEY: &str = "auth.json";
pub const CONFIG_FILE_KEY: &str = "config.toml";
pub const AUTH_REGISTRY_KEY: &str = "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828";

pub struct GrokProvider;

impl GrokProvider {
    pub fn find_auth_entry(val: &Value) -> Option<&serde_json::Map<String, Value>> {
        if let Some(entry) = val.get(AUTH_REGISTRY_KEY).and_then(Value::as_object) {
            return Some(entry);
        }
        if let Some(obj) = val.as_object() {
            for (k, v) in obj {
                if k.contains("auth.x.ai") {
                    if let Some(entry) = v.as_object() {
                        return Some(entry);
                    }
                }
            }
            return Some(obj);
        }
        None
    }

    pub fn extract_access_token(val: &Value) -> Option<String> {
        let entry = Self::find_auth_entry(val)?;
        entry
            .get("access_token")
            .or_else(|| entry.get("key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn extract_refresh_token(val: &Value) -> Option<String> {
        let entry = Self::find_auth_entry(val)?;
        entry
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn extract_api_key(val: &Value) -> Option<String> {
        let entry = Self::find_auth_entry(val)?;
        entry
            .get("xai_api_key")
            .or_else(|| entry.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub fn extract_hint_from_auth(bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        let entry = Self::find_auth_entry(&val)?;
        if let Some(email) = entry
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(email.to_string());
        }
        if let Some(tok) = Self::extract_access_token(&val) {
            if let Some((_, Some(email))) = inspect_jwt(&tok) {
                return Some(email);
            }
            return Some(format!("xAI OAuth ({})", mask_secret(&tok)));
        }
        if let Some(key) = Self::extract_api_key(&val) {
            return Some(mask_secret(&key));
        }
        None
    }

    /// 检查详情基础字段（baseUrl / model）。
    fn seed_check_details(payload: &SecretPayload) -> HashMap<String, String> {
        let mut details = HashMap::new();
        if let Some(url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("baseUrl".to_string(), url.to_string());
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            details.insert("model".to_string(), model.to_string());
        }
        details
    }

    /// D-017：解析零拷贝卡绑定的账号目录。具体路径恒优先；宿主默认哨兵仅在
    /// 调用层能提供面板 user_home 时解析（绝不猜进程真实 HOME）。
    fn bound_account_dir(payload: &SecretPayload, user_home: Option<&Path>) -> Option<PathBuf> {
        let raw = payload
            .extra_env
            .get(crate::account_dirs::ACCOUNT_DIR_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())?;
        if raw == crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL {
            return user_home.map(|home| home.join(".grok"));
        }
        Some(PathBuf::from(raw))
    }

    /// 只读检查绑定账号目录内 auth.json 活凭据状态（零网络）；缺失时给出
    /// 「待原生 CLI 登录」引导。
    fn check_account_dir_creds(
        dir: &Path,
        mut details: HashMap<String, String>,
        checked_at: String,
    ) -> ProfileCheckResult {
        details.insert("accountDir".to_string(), dir.display().to_string());
        let auth_path = dir.join("auth.json");
        let live = fs::read(&auth_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|val| {
                let has_api_key = ["api_key", "xai_api_key"]
                    .iter()
                    .any(|k| {
                        val.get(*k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                    });
                let has_registry = GrokProvider::find_auth_entry(&val).is_some();
                has_api_key || has_registry
            });
        let has_config_api = Self::config_toml_has_user_api(dir);
        if live == Some(true) || has_config_api {
            ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: if live == Some(true) {
                    "Grok 账号目录 auth.json 活凭据完整".to_string()
                } else {
                    "Grok 账号目录 config.toml API 配置可用".to_string()
                },
                details,
                checked_at,
            }
        } else {
            ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: "Grok 账号目录未配置：缺少 auth.json 有效凭证且 config.toml 无有效 [model.*] 配置，请通过「登录终端」用原版 grok CLI 完成登录或配置 API".to_string(),
                details,
                checked_at,
            }
        }
    }

    /// Stage 165 (B1): 只读检测 Grok 目录 `config.toml` 是否存在非空 `[model.*]`
    /// 或用户配置的模型/API 表（零网络、零凭据落盘）。
    pub(crate) fn config_toml_has_user_api(dir: &Path) -> bool {
        let Ok(raw) = fs::read_to_string(dir.join(CONFIG_FILE_KEY)) else {
            return false;
        };
        let Ok(doc) = raw.parse::<DocumentMut>() else {
            return false;
        };
        let has_model_table = doc
            .get("model")
            .and_then(|v| v.as_table_like())
            .is_some_and(|t| {
                t.iter().any(|(_, item)| {
                    item.as_table_like().is_some_and(|sub| !sub.is_empty())
                        || item.as_str().is_some_and(|s| !s.trim().is_empty())
                })
            });
        let has_models_table = doc
            .get("models")
            .and_then(|v| v.as_table_like())
            .is_some_and(|t| !t.is_empty());
        let has_providers_table = doc
            .get("providers")
            .and_then(|v| v.as_table_like())
            .is_some_and(|t| !t.is_empty());
        has_model_table || has_models_table || has_providers_table
    }

    /// Stage 165 (B1): 统一判断 Grok 目录是否已配置可用（auth.json 或 config.toml API）。
    pub(crate) fn account_dir_is_configured(dir: &Path) -> bool {
        let auth_path = dir.join("auth.json");
        let live = fs::read(&auth_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|val| {
                let has_api_key = ["api_key", "xai_api_key"]
                    .iter()
                    .any(|k| {
                        val.get(*k)
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                    });
                let has_registry = GrokProvider::find_auth_entry(&val).is_some();
                has_api_key || has_registry
            });
        live || Self::config_toml_has_user_api(dir)
    }

    /// D-017 S3 返工：面板侧检查通道（携带面板 user_home）：宿主默认哨兵与
    /// 具体目录都能只读检查绑定 account_dir 活凭据（零网络）；非零拷贝卡回退
    /// 既有 `check_payload`。
    pub(crate) fn check_payload_with_home(
        &self,
        payload: &SecretPayload,
        user_home: &Path,
    ) -> ProfileCheckResult {
        let checked_at = now_iso();
        let details = Self::seed_check_details(payload);
        if let Some(dir) = Self::bound_account_dir(payload, Some(user_home)) {
            return Self::check_account_dir_creds(&dir, details, checked_at);
        }
        self.check_payload(payload)
    }

    /// `profile_key` 取值顺序（C004 裁决 B）：`provider_options["grokProfileKey"]`
    /// → `provider_options["grokProfileName"]`（安全化）→ `"custom"`；
    /// 仅保留 `[A-Za-z0-9_-]`，清洗后为空则顺延下一来源。
    fn resolve_profile_key(payload: &SecretPayload) -> String {
        for key in ["grokProfileKey", "grokProfileName"] {
            if let Some(raw) = payload.provider_options.get(key) {
                let sanitized = Self::sanitize_profile_key(raw);
                if !sanitized.is_empty() {
                    return sanitized;
                }
            }
        }
        "custom".to_string()
    }

    fn sanitize_profile_key(raw: &str) -> String {
        raw.trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect()
    }

    fn merge_config_toml(existing_toml: Option<&str>, payload: &SecretPayload) -> Result<String> {
        let mut doc: DocumentMut = match existing_toml {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Grok config.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };

        let snapshot_doc = payload
            .files
            .get(CONFIG_FILE_KEY)
            .and_then(|s| s.parse::<DocumentMut>().ok());

        let mut effective_model = payload
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if effective_model.is_none() {
            if let Some(m) = snapshot_doc
                .as_ref()
                .and_then(|d| d.get("model"))
                .and_then(|v| v.as_str())
            {
                effective_model = Some(m.trim().to_string());
            }
        }

        let payload_base_url = payload
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if payload_base_url.is_none() {
            if let Some(bu) = snapshot_doc
                .as_ref()
                .and_then(|d| d.get("base_url"))
                .and_then(|v| v.as_str())
            {
                doc["base_url"] = value(bu);
            }
        }

        let profile_key = Self::resolve_profile_key(payload);

        if let Some(base_url) = payload_base_url {
            // C004 裁决 B：自定义 base_url ⇒ Grok Build CLI 多 profile 表
            // （[models] default + [model."<profile_key>"]，单数 `model.`）。
            // 顶层字符串 model 与 [model."<key>"] 表同键在 TOML v1.0 冲突，先移除非表 model。
            if doc.get("model").is_some_and(|item| !item.is_table()) {
                doc.remove("model");
            }
            if !doc.contains_table("models") {
                doc["models"] = Item::Table(Table::new());
            }
            let models_tbl = doc["models"]
                .as_table_mut()
                .context("models must be a TOML table")?;
            models_tbl["default"] = value(profile_key.clone());

            if !doc.contains_table("model") {
                doc["model"] = Item::Table(Table::new());
            }
            let model_tbl = doc["model"]
                .as_table_mut()
                .context("model must be a TOML table")?;
            if !model_tbl.contains_table(&profile_key) {
                model_tbl.insert(&profile_key, Item::Table(Table::new()));
            }
            let profile_tbl = model_tbl
                .get_mut(&profile_key)
                .and_then(Item::as_table_mut)
                .context("model.<profile_key> must be a TOML table")?;
            profile_tbl["model"] = value(
                effective_model
                    .clone()
                    .unwrap_or_else(|| "grok-4.7".to_string()),
            );
            profile_tbl["base_url"] = value(base_url);
            let display_name = payload
                .provider_options
                .get("grokProfileName")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| profile_key.clone());
            profile_tbl["name"] = value(display_name);
            if let Some(api_key) = payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                profile_tbl["api_key"] = value(api_key);
            }
            profile_tbl["api_backend"] = value("responses");
            profile_tbl["context_window"] = value(500000);

            doc["base_url"] = value(base_url);
            if !doc.contains_table("model_providers") {
                doc["model_providers"] = Item::Table(Table::new());
            }
            let providers_tbl = doc["model_providers"]
                .as_table_mut()
                .context("model_providers must be a TOML table")?;
            if !providers_tbl.contains_table("custom") {
                providers_tbl.insert("custom", Item::Table(Table::new()));
            }
            let custom_tbl = providers_tbl["custom"]
                .as_table_mut()
                .context("model_providers.custom must be a TOML table")?;
            custom_tbl["base_url"] = value(base_url);
            if let Some(model) = payload
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                custom_tbl["model"] = value(model);
            }
            if custom_tbl.get("env_key").is_none() {
                custom_tbl["env_key"] = value("XAI_API_KEY");
            }
        } else if let Some(model) = effective_model {
            // 无自定义 base_url：仅当 model 槽位不是表时才写顶层字符串 model（C004 裁决 B）。
            if !doc.get("model").is_some_and(Item::is_table) {
                doc["model"] = value(model);
            }
        }

        // Subagent 路由（S2）：写入 `[subagents.models].explore`。
        // `grokSubagentModel` 优先于通用键 `subagentModel`；`subagentModelClear`
        // 仅移除该槽位。`[subagents]` 下既有键（enabled / sampling_limit 等）原样保留。
        let subagent_clear = payload
            .provider_options
            .get("subagentModelClear")
            .map(|s| s.trim())
            .is_some_and(|s| s == "true");
        let subagent_model = payload
            .provider_options
            .get("grokSubagentModel")
            .or_else(|| payload.provider_options.get("subagentModel"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        if subagent_clear || subagent_model.is_some() {
            if !doc.contains_table("subagents") {
                doc["subagents"] = Item::Table(Table::new());
            }
            let sub_tbl = doc["subagents"]
                .as_table_mut()
                .context("subagents must be a TOML table")?;
            if subagent_clear {
                if let Some(models_tbl) = sub_tbl.get_mut("models").and_then(Item::as_table_mut) {
                    models_tbl.remove("explore");
                }
            } else if let Some(m) = subagent_model {
                if !sub_tbl.contains_table("models") {
                    sub_tbl.insert("models", Item::Table(Table::new()));
                }
                let models_tbl = sub_tbl
                    .get_mut("models")
                    .and_then(Item::as_table_mut)
                    .context("subagents.models must be a TOML table")?;
                models_tbl["explore"] = value(m);
            }
        }

        Ok(doc.to_string())
    }

    /// Pure-config channel: only `config.toml` is touched. `auth.json` is
    /// never read, written, created, or deleted here, and the
    /// `encrypted_payload` never enters this function. Grok's runtime surface
    /// is the `[subagents.models] explore` slot only; other `[subagents]` keys
    /// (enabled / sampling_limit / …) are preserved. Returns true when the
    /// file was written.
    fn apply_runtime_settings_to_config_path(
        config_path: &Path,
        settings: &ProfileRuntimeSettings,
    ) -> Result<bool> {
        Self::apply_runtime_settings_to_config_path_with_ctx(
            config_path,
            settings,
            &RuntimeApplyContext::default(),
        )
    }

    fn apply_runtime_settings_to_config_path_with_ctx(
        config_path: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<bool> {
        let had_file = config_path.exists();
        let existing_toml = fs::read_to_string(config_path).ok();
        let mut doc: DocumentMut = match existing_toml {
            Some(s) if !s.trim().is_empty() => s
                .parse::<DocumentMut>()
                .context("existing Grok config.toml is not valid TOML")?,
            _ => DocumentMut::new(),
        };
        let mut changed = false;

        let sub_model = if ctx.allows_subagent_model() {
            settings
                .subagent_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        } else {
            // 未提交子代理模型：跳过整段，磁盘槽位逐字保留。
            // 以 Some(哨兵) 配合下方已存在槽位检查不可行，故直接短路：
            if !had_file {
                return Ok(false);
            }
            // 文件已存在且未提交：不做任何改动直接返回内容不变。
            return Ok(false);
        };
        if let Some(model) = sub_model {
            if !doc.contains_table("subagents") {
                doc["subagents"] = Item::Table(Table::new());
            }
            let sub_tbl = doc["subagents"]
                .as_table_mut()
                .context("subagents must be a TOML table")?;
            if !sub_tbl.contains_table("models") {
                sub_tbl.insert("models", Item::Table(Table::new()));
            }
            let models_tbl = sub_tbl
                .get_mut("models")
                .and_then(Item::as_table_mut)
                .context("subagents.models must be a TOML table")?;
            models_tbl["explore"] = value(model);
            changed = true;
        } else if let Some(models_tbl) = doc
            .get_mut("subagents")
            .and_then(|v| v.as_table_mut())
            .and_then(|sub| sub.get_mut("models"))
            .and_then(Item::as_table_mut)
        {
            if models_tbl.remove("explore").is_some() {
                changed = true;
            }
        }

        if !changed && !had_file {
            return Ok(false);
        }
        atomic_write_file(config_path, doc.to_string().as_bytes(), true)?;
        Ok(changed)
    }

    /// D-017 零拷贝直写原语（阶段 062 S2）：把既有纯配置通道对准任意账号
    /// 目录的 `<dir>/config.toml`（`api/profiles.rs` S4 五平台直写接线，
    /// 接线落地前以 allow(dead_code) 保持零 warning）。仅触碰 `config.toml`，
    /// `auth.json` 与凭据零触碰；返回 true 表示文件已写。
    #[allow(dead_code)]
    pub(crate) fn apply_runtime_settings_to_dir(
        dir: &Path,
        settings: &ProfileRuntimeSettings,
    ) -> Result<bool> {
        Self::apply_runtime_settings_to_config_path(&dir.join("config.toml"), settings)
    }

    /// T582/I-305：带字段掩码的目录写入口（旧两参签名不变）。
    pub(crate) fn apply_runtime_settings_to_dir_with_ctx(
        dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<bool> {
        Self::apply_runtime_settings_to_config_path_with_ctx(
            &dir.join("config.toml"),
            settings,
            ctx,
        )
    }

    /// D-021：仅在 `grok_dir` 内写 `auth.json` + `config.toml`，宿主默认通道
    /// （`apply_to_default`）与单一共享 API 副本目录通道（S2 接线
    /// `accounts/grok/api-shared`）共用本核心逻辑，绝不触碰宿主目录。
    pub(crate) fn apply_to_dir(
        &self,
        grok_dir: &Path,
        payload: &SecretPayload,
    ) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        fs::create_dir_all(grok_dir)
            .with_context(|| format!("failed to create {}", grok_dir.display()))?;

        let auth_path = grok_dir.join("auth.json");
        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            write_snapshot_file(&auth_path, auth_raw, true)?;
            touched.push(auth_path);
        } else if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let auth_json = serde_json::to_vec_pretty(&json!({
                "api_key": api_key.trim(),
                "xai_api_key": api_key.trim(),
            }))?;
            atomic_write_file(&auth_path, &auth_json, true)?;
            touched.push(auth_path);
        }

        let config_path = grok_dir.join("config.toml");
        if payload.files.contains_key(CONFIG_FILE_KEY)
            || payload
                .model
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || payload
                .base_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || payload.provider_options.keys().any(|k| {
                k == "grokSubagentModel" || k == "subagentModel" || k == "subagentModelClear"
            })
        {
            let existing_toml = if config_path.exists() {
                Some(fs::read_to_string(&config_path)?)
            } else {
                None
            };
            let merged = Self::merge_config_toml(existing_toml.as_deref(), payload)?;
            atomic_write_file(&config_path, merged.as_bytes(), true)?;
            touched.push(config_path);
        }

        Ok(touched)
    }
}

impl AgentProvider for GrokProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let grok_dir = user_home.join(".grok");
        let auth_path = grok_dir.join("auth.json");
        let config_path = grok_dir.join("config.toml");

        let mut payload = SecretPayload::default();
        let mut hint = None;

        if auth_path.exists() {
            let bytes = fs::read(&auth_path)
                .with_context(|| format!("failed to read {}", auth_path.display()))?;
            hint = Self::extract_hint_from_auth(&bytes);
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if Self::extract_access_token(&val).is_none() {
                    if let Some(key) = Self::extract_api_key(&val) {
                        payload.api_key = Some(key);
                    }
                }
            }
            payload
                .files
                .insert(AUTH_FILE_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        if config_path.exists() {
            let toml_str = fs::read_to_string(&config_path)
                .with_context(|| format!("failed to read {}", config_path.display()))?;
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if let Some(m) = doc.get("model").and_then(|v| v.as_str()) {
                    payload.model = Some(m.to_string());
                }
                if let Some(bu) = doc.get("base_url").and_then(|v| v.as_str()).or_else(|| {
                    doc.get("model_providers")
                        .and_then(|v| v.as_table())
                        .and_then(|t| t.get("custom"))
                        .and_then(|v| v.as_table())
                        .and_then(|t| t.get("base_url"))
                        .and_then(|v| v.as_str())
                }) {
                    payload.base_url = Some(bu.to_string());
                }
            }
            payload.files.insert(CONFIG_FILE_KEY.to_string(), toml_str);
        }

        if payload.files.is_empty() && payload.api_key.is_none() {
            bail!(
                "未在本机检测到 Grok CLI 登录态或配置（~/.grok/auth.json 或 ~/.grok/config.toml）"
            );
        }

        Ok((payload, hint.unwrap_or_else(|| "Grok Snapshot".to_string())))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        let grok_dir = user_home.join(".grok");
        vec![grok_dir.join("auth.json"), grok_dir.join("config.toml")]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        self.apply_to_dir(&user_home.join(".grok"), payload)
    }

    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>> {
        // D-017 零拷贝账号卡（带 PANEL_ACCOUNT_DIR）：绝不把 auth.json/config.toml
        // 拷进 instances/，直接确保固定账号目录骨架并以目录环境（GROK_HOME +
        // GROK_SHIM_BYPASS）启动原版 CLI。
        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Grok, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir =
                crate::providers::claude::panel_data_dir_for_account_dir(AgentKind::Grok, &account_dir, user_home);
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_skeleton(
                    AgentKind::Grok,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Grok,
                &account_dir,
                is_host_default,
                &data_dir,
            ) {
                env.insert(k, v);
            }
            for (k, v) in &payload.extra_env {
                let kt = k.trim();
                if !kt.is_empty() && kt != crate::account_dirs::ACCOUNT_DIR_ENV {
                    env.insert(kt.to_string(), v.clone());
                }
            }
            return Ok(env);
        }

        let grok_dir = instance_dir.join("grok");
        fs::create_dir_all(&grok_dir)
            .with_context(|| format!("failed to create {}", grok_dir.display()))?;

        let auth_path = grok_dir.join("auth.json");
        if let Some(auth_raw) = payload.files.get(AUTH_FILE_KEY) {
            write_snapshot_file(&auth_path, auth_raw, true)?;
        } else if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let auth_json = serde_json::to_vec_pretty(&json!({
                "api_key": api_key.trim(),
                "xai_api_key": api_key.trim(),
            }))?;
            atomic_write_file(&auth_path, &auth_json, true)?;
        }

        let live_config = user_home.join(".grok").join("config.toml");
        let base_toml = if live_config.exists() {
            fs::read_to_string(&live_config).ok()
        } else {
            None
        };
        if base_toml.is_some()
            || payload.files.contains_key(CONFIG_FILE_KEY)
            || payload.model.is_some()
            || payload.base_url.is_some()
            || payload.provider_options.keys().any(|k| {
                k == "grokSubagentModel" || k == "subagentModel" || k == "subagentModelClear"
            })
        {
            let merged = Self::merge_config_toml(base_toml.as_deref(), payload)?;
            atomic_write_file(&grok_dir.join("config.toml"), merged.as_bytes(), true)?;
        }

        let mut env = HashMap::new();
        env.insert("GROK_HOME".to_string(), grok_dir.display().to_string());
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            env.insert("XAI_API_KEY".to_string(), trimmed.clone());
            env.insert("GROK_API_KEY".to_string(), trimmed);
        }
        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            env.insert("GROK_BASE_URL".to_string(), base_url.trim().to_string());
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        Ok(env)
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let grok_dir = user_home.join(".grok");
        let auth_path = grok_dir.join("auth.json");
        let config_path = grok_dir.join("config.toml");
        let mut parts = Vec::new();

        if auth_path.exists() {
            if let Ok(bytes) = fs::read(&auth_path) {
                if let Some(hint) = Self::extract_hint_from_auth(&bytes) {
                    parts.push(hint);
                } else {
                    parts.push("auth.json".to_string());
                }
            }
        }
        if let Ok(toml_str) = fs::read_to_string(&config_path) {
            if let Ok(doc) = toml_str.parse::<DocumentMut>() {
                if let Some(model) = doc.get("model").and_then(|v| v.as_str()) {
                    parts.push(model.to_string());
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
        let mut details = Self::seed_check_details(payload);

        // D-017：具体账号目录恒优先只读检查绑定 account_dir 活凭据（零网络）。
        // 宿主默认哨兵在本签名下无面板 user_home 可解析（绝不猜进程真实
        // HOME），由 `check_payload_with_home` 在持有 state 的调用层接线。
        if let Some(dir) = Self::bound_account_dir(payload, None) {
            return Self::check_account_dir_creds(&dir, details, checked_at);
        }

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
                    let has_refresh = Self::extract_refresh_token(&val).is_some();
                    details.insert("hasRefreshToken".to_string(), has_refresh.to_string());

                    if let Some(entry) = Self::find_auth_entry(&val) {
                        if let Some(email) = entry.get("email").and_then(Value::as_str) {
                            details.insert("account".to_string(), email.to_string());
                        }
                        if let Some(exp_str) = entry.get("expires_at").and_then(Value::as_str) {
                            if let Ok(dt) = DateTime::parse_from_rfc3339(exp_str) {
                                let (ok, status, msg, dt_s) =
                                    format_expiry_status(dt.timestamp(), has_refresh);
                                details.insert("authType".to_string(), "xAI OAuth".to_string());
                                details.insert("expiresAt".to_string(), dt_s);
                                return ProfileCheckResult {
                                    ok,
                                    status: status.to_string(),
                                    message: msg,
                                    details,
                                    checked_at,
                                };
                            }
                        }
                    }

                    if let Some(tok) = Self::extract_access_token(&val) {
                        details.insert("authType".to_string(), "xAI OAuth".to_string());
                        if let Some((Some(exp), email)) = inspect_jwt(&tok) {
                            if let Some(e) = email {
                                details.entry("account".to_string()).or_insert(e);
                            }
                            let (ok, status, msg, dt_s) = format_expiry_status(exp, has_refresh);
                            details.insert("expiresAt".to_string(), dt_s);
                            return ProfileCheckResult {
                                ok,
                                status: status.to_string(),
                                message: msg,
                                details,
                                checked_at,
                            };
                        }
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Grok OAuth 凭证完整".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    if let Some(key) = Self::extract_api_key(&val) {
                        details.insert("authType".to_string(), "API Key".to_string());
                        details.insert("maskedKey".to_string(), mask_secret(&key));
                        return ProfileCheckResult {
                            ok: true,
                            status: "valid".to_string(),
                            message: "Grok API Key 凭证完整".to_string(),
                            details,
                            checked_at,
                        };
                    }

                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: "Grok auth.json 缺少有效的 access_token 或 api_key".to_string(),
                        details,
                        checked_at,
                    };
                }
                Err(e) => {
                    return ProfileCheckResult {
                        ok: false,
                        status: "error".to_string(),
                        message: format!("Grok auth.json 解析失败: {e}"),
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
                message: "Grok API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Grok API Key 或 OAuth 凭证".to_string(),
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
        let config_path = user_home.join(".grok").join("config.toml");
        if Self::apply_runtime_settings_to_config_path_with_ctx(&config_path, settings, ctx)? {
            Ok(vec![config_path])
        } else {
            Ok(Vec::new())
        }
    }

    fn apply_runtime_settings_to_isolated_dir(
        &self,
        instance_dir: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        // prepare_isolated_dir keeps Grok state in `<instance_dir>/grok`.
        let config_path = instance_dir.join("grok").join("config.toml");
        Self::apply_runtime_settings_to_config_path_with_ctx(&config_path, settings, ctx)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn grok_apply_preserves_toml_and_isolates() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "theme = \"dark\"\n\n[mcp_servers.demo]\ncommand = \"echo\"\n",
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("xai-test-key-1234".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: Some("grok-code-fast-1".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = GrokProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let auth: Value =
            serde_json::from_str(&fs::read_to_string(grok_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["api_key"], "xai-test-key-1234");
        let toml_after = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("theme = \"dark\""));
        assert!(toml_after.contains("[mcp_servers.demo]"));
        assert!(toml_after.contains("[model_providers.custom]"));
        assert!(toml_after.contains("https://xai-relay.example.com/v1"));

        let inst_dir = tmp.path().join("inst-grok");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("GROK_HOME").map(String::as_str),
            Some(inst_dir.join("grok").to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("XAI_API_KEY").map(String::as_str),
            Some("xai-test-key-1234")
        );
        assert_eq!(
            env.get("GROK_API_KEY").map(String::as_str),
            Some("xai-test-key-1234")
        );
        assert_eq!(
            env.get("GROK_BASE_URL").map(String::as_str),
            Some("https://xai-relay.example.com/v1")
        );
        assert!(inst_dir.join("grok/auth.json").exists());
    }

    #[test]
    fn grok_base_url_writes_models_profile_and_removes_top_level_model() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "theme = \"dark\"\nmodel = \"stale-top-model\"\n\n[mcp_servers.demo]\ncommand = \"echo\"\n",
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("xai-test-key-5678".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("grok-5".into()),
            extra_env: HashMap::new(),
            provider_options: HashMap::from([
                ("grokProfileKey".to_string(), "Team Relay v2!".to_string()),
                ("grokProfileName".to_string(), "Team Relay".to_string()),
            ]),
            files: HashMap::new(),
            ..Default::default()
        };

        GrokProvider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        let doc = toml_after
            .parse::<DocumentMut>()
            .expect("merged Grok config.toml must parse as valid TOML");
        assert!(toml_after.contains("theme = \"dark\""));
        assert!(toml_after.contains("[mcp_servers.demo]"));

        // 顶层字符串 model 必须被移除（model 槽位变为 profile 表）
        assert!(doc.get("model").and_then(|v| v.as_str()).is_none());
        assert_eq!(
            doc.get("models")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("default"))
                .and_then(|v| v.as_str()),
            Some("TeamRelayv2")
        );
        let profile = doc
            .get("model")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("TeamRelayv2"))
            .and_then(|v| v.as_table())
            .expect("[model.\"TeamRelayv2\"] table");
        assert_eq!(
            profile.get("model").and_then(|v| v.as_str()),
            Some("grok-5")
        );
        assert_eq!(
            profile.get("base_url").and_then(|v| v.as_str()),
            Some("https://relay.example.com/v1")
        );
        assert_eq!(
            profile.get("name").and_then(|v| v.as_str()),
            Some("Team Relay")
        );
        assert_eq!(
            profile.get("api_key").and_then(|v| v.as_str()),
            Some("xai-test-key-5678")
        );
        assert_eq!(
            profile.get("api_backend").and_then(|v| v.as_str()),
            Some("responses")
        );
        assert_eq!(
            profile.get("context_window").and_then(|v| v.as_integer()),
            Some(500000)
        );

        // 顶层 base_url 与 [model_providers.custom] 保留（既有行为零回归）
        assert_eq!(
            doc.get("base_url").and_then(|v| v.as_str()),
            Some("https://relay.example.com/v1")
        );
        assert!(doc
            .get("model_providers")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("custom"))
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("base_url"))
            .and_then(|v| v.as_str())
            .is_some());
    }

    #[test]
    fn grok_base_url_profile_defaults_when_key_name_and_model_missing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("xai-test-key-0000".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: None,
            ..Default::default()
        };

        GrokProvider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(home.join(".grok/config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().expect("valid TOML");
        assert_eq!(
            doc.get("models")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("default"))
                .and_then(|v| v.as_str()),
            Some("custom")
        );
        let profile = doc
            .get("model")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("custom"))
            .and_then(|v| v.as_table())
            .expect("[model.\"custom\"] table");
        assert_eq!(
            profile.get("model").and_then(|v| v.as_str()),
            Some("grok-4.7")
        );
        assert_eq!(profile.get("name").and_then(|v| v.as_str()), Some("custom"));
        assert_eq!(
            profile.get("api_key").and_then(|v| v.as_str()),
            Some("xai-test-key-0000")
        );
        assert_eq!(
            profile.get("api_backend").and_then(|v| v.as_str()),
            Some("responses")
        );
        assert_eq!(
            profile.get("context_window").and_then(|v| v.as_integer()),
            Some(500000)
        );
    }

    #[test]
    fn grok_without_base_url_writes_top_level_model_string() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            model: Some("grok-code-fast-1".into()),
            ..Default::default()
        };

        GrokProvider.apply_to_default(&home, &payload).unwrap();

        let toml_after = fs::read_to_string(home.join(".grok/config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().expect("valid TOML");
        assert_eq!(
            doc.get("model").and_then(|v| v.as_str()),
            Some("grok-code-fast-1")
        );
        assert!(doc.get("models").is_none());
    }

    #[test]
    fn grok_without_base_url_skips_top_level_model_when_model_table_exists() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let with_relay = SecretPayload {
            api_key: Some("xai-test-key-1111".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: Some("grok-5".into()),
            ..Default::default()
        };
        GrokProvider.apply_to_default(&home, &with_relay).unwrap();

        let model_only = SecretPayload {
            model: Some("grok-code-fast-1".into()),
            ..Default::default()
        };
        GrokProvider.apply_to_default(&home, &model_only).unwrap();

        let toml_after = fs::read_to_string(home.join(".grok/config.toml")).unwrap();
        let doc = toml_after.parse::<DocumentMut>().expect("valid TOML");
        // model 槽位已是表 ⇒ 不得写顶层字符串 model
        assert!(doc.get("model").and_then(|v| v.as_str()).is_none());
        assert_eq!(
            doc.get("models")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("default"))
                .and_then(|v| v.as_str()),
            Some("custom")
        );
        assert_eq!(
            doc.get("model")
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("custom"))
                .and_then(|v| v.as_table())
                .and_then(|t| t.get("model"))
                .and_then(|v| v.as_str()),
            Some("grok-5")
        );
    }

    #[test]
    fn grok_subagent_model_writes_explore_and_preserves_subagents_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "theme = \"dark\"\n\n[subagents]\nenabled = true\nsampling_limit = 5\n",
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("grokSubagentModel".into(), "grok-5-mini".into());
        let payload = SecretPayload {
            api_key: Some("xai-sub-key-2000".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: Some("grok-5".into()),
            provider_options,
            ..Default::default()
        };
        GrokProvider.apply_to_default(&home, &payload).unwrap();

        let doc = fs::read_to_string(grok_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .expect("merged Grok config.toml must parse as valid TOML");
        let sub = doc
            .get("subagents")
            .and_then(|v| v.as_table())
            .expect("[subagents] table");
        // 既有键必须原样保留。
        assert_eq!(sub.get("enabled").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(sub.get("sampling_limit").and_then(|v| v.as_integer()), Some(5));
        let models_tbl = sub
            .get("models")
            .and_then(|v| v.as_table())
            .expect("[subagents.models] table");
        assert_eq!(
            models_tbl.get("explore").and_then(|v| v.as_str()),
            Some("grok-5-mini")
        );
        // 既有 relay profile 逻辑不受影响。
        assert!(doc.get("model").and_then(|v| v.as_table()).is_some());
        assert!(fs::read_to_string(grok_dir.join("config.toml"))
            .unwrap()
            .contains("theme = \"dark\""));
    }

    #[test]
    fn grok_subagent_model_clear_removes_explore_only() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "[subagents]\nenabled = true\n\n[subagents.models]\nexplore = \"old-model\"\nplan = \"keep-plan\"\n",
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        // 通用键 `subagentModel` 不设置、仅 clear：只移除 explore。
        provider_options.insert("subagentModelClear".into(), "true".into());
        let payload = SecretPayload {
            api_key: Some("xai-sub-key-2001".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: Some("grok-5".into()),
            provider_options,
            ..Default::default()
        };
        GrokProvider.apply_to_default(&home, &payload).unwrap();

        let doc = fs::read_to_string(grok_dir.join("config.toml"))
            .unwrap()
            .parse::<DocumentMut>()
            .expect("merged Grok config.toml must parse as valid TOML");
        let sub = doc
            .get("subagents")
            .and_then(|v| v.as_table())
            .expect("[subagents] table");
        assert_eq!(sub.get("enabled").and_then(|v| v.as_bool()), Some(true));
        let models_tbl = sub
            .get("models")
            .and_then(|v| v.as_table())
            .expect("[subagents.models] table kept");
        assert!(models_tbl.get("explore").is_none());
        assert_eq!(models_tbl.get("plan").and_then(|v| v.as_str()), Some("keep-plan"));
    }

    #[test]
    fn grok_runtime_settings_only_writes_explore_slot_never_auth() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(grok_dir.join("auth.json"), r#"{"api_key":"sk-grok-keep"}"#).unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "model = \"grok-4.7\"\n\n[subagents]\nenabled = true\nsampling_limit = 8\n\n[subagents.models]\nplan = \"keep-plan\"\n",
        )
        .unwrap();
        let stamp = |p: &Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };
        let auth_before = stamp(&grok_dir.join("auth.json"));

        let settings = ProfileRuntimeSettings {
            subagent_model: Some("grok-code-fast-1".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = GrokProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        assert_eq!(touched, vec![grok_dir.join("config.toml")]);

        let val = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        assert!(val.contains("explore = \"grok-code-fast-1\""));
        assert!(val.contains("enabled = true"));
        assert!(val.contains("sampling_limit = 8"));
        assert!(val.contains("plan = \"keep-plan\""));
        assert!(val.contains("model = \"grok-4.7\""));

        // AT2 red line: auth.json stays byte- and mtime-identical.
        assert_eq!(auth_before, stamp(&grok_dir.join("auth.json")));

        // Unset clears only the explore slot.
        GrokProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        let toml = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        assert!(!toml.contains("explore"));
        assert!(toml.contains("plan = \"keep-plan\""));
        assert!(toml.contains("enabled = true"));

        // Fresh home with no settings: no config.toml / auth.json created.
        let fresh = tempdir().unwrap();
        GrokProvider
            .apply_runtime_settings_only(fresh.path(), &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        assert!(!fresh.path().join(".grok").join("config.toml").exists());
        assert!(!fresh.path().join(".grok").join("auth.json").exists());
    }

    #[test]
    fn grok_runtime_settings_isolated_dir_targets_grok_subdir() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-grok-rt");
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        GrokProvider
            .apply_runtime_settings_to_isolated_dir(
                &inst_dir,
                &ProfileRuntimeSettings {
                    subagent_model: Some("grok-4".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let toml =
            fs::read_to_string(inst_dir.join("grok").join("config.toml")).unwrap();
        assert!(toml.contains("explore = \"grok-4\""));
        assert!(!inst_dir.join("grok").join("auth.json").exists());
    }
    /// D-017 S3：零拷贝卡 prepare_isolated_dir 只回 GROK_HOME/BYPASS 目录环境、
    /// 绝不拷 auth.json/config.toml 进 instances/，并确保固定账号目录骨架。
    #[test]
    fn grok_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"secret-access"}}"#,
        )
        .unwrap();
        let account_dir = tmp.path().join("accounts").join("grok-sub");

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        let env = GrokProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        assert_eq!(
            env.get("GROK_HOME").map(String::as_str),
            Some(account_dir.to_str().unwrap()),
        );
        assert_eq!(env.get("GROK_SHIM_BYPASS").map(String::as_str), Some("1"));
        assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
        // 零拷贝红线：instances/ 内绝不能有任何凭据/配置拷贝。
        assert!(!inst_dir.join("grok").join("auth.json").exists());
        assert!(!inst_dir.join("grok").join("config.toml").exists());
    }

    /// D-017 S3：check_payload 只读检查账号目录 auth.json 登录态（零网络）；
    /// 缺失时给出「待原生 CLI 登录」引导。
    #[test]
    fn grok_zero_copy_check_reads_account_dir_auth_readonly() {
        let tmp = tempdir().unwrap();
        let account_dir = tmp.path().join("grok-sub");
        fs::create_dir_all(&account_dir).unwrap();
        let payload_with = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };

        let pending = GrokProvider.check_payload(&payload_with());
        assert!(!pending.ok);
        assert!(
            pending.message.contains("账号目录未配置"),
            "{}",
            pending.message
        );

        fs::write(
            account_dir.join("auth.json"),
            json!({
                "https://auth.x.ai::b1a00492-073a-47ea-816f-4c329264a828": {
                    "access_token": "tok"
                }
            })
            .to_string(),
        )
        .unwrap();
        let ok = GrokProvider.check_payload(&payload_with());
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(account_dir.to_str().unwrap())
        );
    }
    /// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
    /// 只读检查 `~/.grok/auth.json`（绝不猜进程 HOME）。
    #[test]
    fn grok_check_with_home_resolves_host_default_sentinel() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let sentinel_payload = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };

        let pending = GrokProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(!pending.ok);
        assert!(
            pending.message.contains("账号目录未配置"),
            "{}",
            pending.message
        );

        fs::create_dir_all(home.join(".grok")).unwrap();
        fs::write(
            home.join(".grok").join("auth.json"),
            r#"{"api_key":"xai-test"}"#,
        )
        .unwrap();
        let ok = GrokProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(home.join(".grok").to_str().unwrap())
        );
    }

    /// Stage-062 (I-099) S4 wiring primitive: `apply_runtime_settings_to_dir`
    /// targets `<dir>/config.toml` (returns whether the file was written)
    /// while `auth.json` stays byte-identical.
    #[test]
    fn grok_apply_runtime_settings_to_dir_targets_dir_config_toml() {
        let tmp = tempdir().unwrap();
        let dir = tmp.path().join("acct");
        fs::create_dir_all(&dir).unwrap();
        let auth_bytes = br#"{"api_key":"xai-rt-dir"}"#;
        fs::write(dir.join("auth.json"), auth_bytes).unwrap();

        let changed = GrokProvider::apply_runtime_settings_to_dir(
            &dir,
            &ProfileRuntimeSettings {
                subagent_model: Some("grok-code-fast-1".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(changed);
        let val = fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(val.contains("explore = \"grok-code-fast-1\""));
        assert_eq!(fs::read(dir.join("auth.json")).unwrap(), auth_bytes);
    }

    /// D-021：`apply_to_dir` 只在目标目录内写 `auth.json` + `config.toml`，
    /// 绝不触碰宿主 `~/.grok/`；共享 API 副本目录（S2 接线）与宿主默认通道
    /// 共用本核心。
    #[test]
    fn grok_apply_to_dir_targets_dir_and_never_touches_host() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_grok = home.join(".grok");
        fs::create_dir_all(&host_grok).unwrap();
        fs::write(
            host_grok.join("auth.json"),
            r#"{"access_token":"oauth-stub","refresh_token":"rt-stub"}"#,
        )
        .unwrap();
        fs::write(host_grok.join("config.toml"), "model = \"grok-4\"\n").unwrap();
        let auth_before = file_stamp(&host_grok.join("auth.json"));
        let config_before = file_stamp(&host_grok.join("config.toml"));

        let api_shared = tmp.path().join("data/accounts/grok/api-shared");
        let payload = SecretPayload {
            api_key: Some("test-key-073".into()),
            base_url: Some("https://relay.example.com/v1".into()),
            model: Some("grok-4-fast".into()),
            ..Default::default()
        };
        let touched = GrokProvider.apply_to_dir(&api_shared, &payload).unwrap();

        assert!(touched.contains(&api_shared.join("auth.json")));
        assert!(touched.contains(&api_shared.join("config.toml")));
        let auth: Value =
            serde_json::from_str(&fs::read_to_string(api_shared.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["api_key"], "test-key-073");
        assert_eq!(auth["xai_api_key"], "test-key-073");
        let toml_after = fs::read_to_string(api_shared.join("config.toml")).unwrap();
        assert!(toml_after.contains("https://relay.example.com/v1"));
        // 宿主 `~/.grok/` 字节 + mtime 100% 零改动。
        assert_eq!(file_stamp(&host_grok.join("auth.json")), auth_before);
        assert_eq!(file_stamp(&host_grok.join("config.toml")), config_before);
    }

    #[test]
    fn grok_config_toml_mode_0600_via_apply_and_runtime_channels() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("xai-mode-6000".into()),
            base_url: Some("https://xai-relay.example.com/v1".into()),
            model: Some("grok-5".into()),
            ..Default::default()
        };
        GrokProvider.apply_to_default(&home, &payload).unwrap();
        let config_path = home.join(".grok/config.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let settings = ProfileRuntimeSettings {
            subagent_model: Some("grok-5-mini".into()),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        GrokProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
