use super::{
    copy_path_materialized, decode_snapshot_bytes, encode_snapshot_bytes,
    ensure_empty_dir_materialized, ensure_empty_file_materialized, format_expiry_status,
    inspect_jwt, mask_secret, now_iso, validate_api_key_basic, write_snapshot_file, AgentProvider,
    IsolatedDirOptions, RuntimeApplyContext,
};
use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const CREDENTIALS_KEY: &str = ".claude/.credentials.json";
pub const OAUTH_ACCOUNT_KEY: &str = ".claude.json#oauthAccount";

/// D-017：providers 层拿不到 `AppState`，零拷贝骨架/清单热更新加载所需的
/// panel 数据目录按与 `AppConfig::resolve` / `agent-shim.sh` 同源的规则推导
/// （`AGENT_PANEL_DATA_DIR` 优先，否则 `<user_home>/.agent-panel`）。
pub(crate) fn effective_account_data_dir(user_home: &Path) -> PathBuf {
    std::env::var_os("AGENT_PANEL_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".agent-panel"))
}

/// D-017 S3 返工：面板创建的独立副号目录固定为
/// `<data_dir>/accounts/<agent>/account-*`，据此从 account_dir 反推真实
/// panel data_dir —— CLI 以自定义 `--data-dir` 启动时热更清单依然生效。
/// 非面板层级（含宿主默认哨兵解析出的 `~/.claude` 等，basename 不满足
/// `account-*`）回退 `effective_account_data_dir`，绝不做无依据猜测。
fn path_tail_name(p: &Path) -> Option<&str> {
    p.file_name().and_then(|s| s.to_str())
}

pub(crate) fn panel_data_dir_for_account_dir(
    agent: AgentKind,
    account_dir: &Path,
    user_home: &Path,
) -> PathBuf {
    let agent_dir = account_dir.parent();
    let accounts_dir = agent_dir.and_then(Path::parent);
    let is_panel_layout = path_tail_name(account_dir).is_some_and(|n| n.starts_with("account-"))
        && agent_dir.is_some_and(|p| path_tail_name(p) == Some(agent.as_str()))
        && accounts_dir.is_some_and(|p| path_tail_name(p) == Some("accounts"));
    if is_panel_layout {
        if let Some(data_dir) = accounts_dir.and_then(Path::parent) {
            return data_dir.to_path_buf();
        }
    }
    effective_account_data_dir(user_home)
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

/// Per-model effort ladder written to
/// `modelSettings.<model>.effortLevel` (D3 claude). `max` is deliberately
/// excluded: it may only reach Claude through `env.CLAUDE_CODE_EFFORT_LEVEL`,
/// because it locks every model to max.
pub const CLAUDE_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh"];
/// Default/global effort ladder. `max` stays valid here, but it is applied
/// only via `env.CLAUDE_CODE_EFFORT_LEVEL` — never as a `modelSettings` key.
pub const CLAUDE_GLOBAL_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// `env.CLAUDE_CODE_SUBAGENT_EFFORT` accepts the effort ladder. `inherit` is
/// no longer a selectable level: clearing the key means inherit.
pub const CLAUDE_SUBAGENT_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// Claude rejects `autoCompactWindow` values below this floor.
pub const CLAUDE_MIN_COMPACT_WINDOW: u64 = 100_000;

pub struct ClaudeProvider;

impl ClaudeProvider {
    pub fn resolve_live_credentials_path(user_home: &Path) -> PathBuf {
        let primary = user_home.join(".claude").join(".credentials.json");
        let secondary = user_home
            .join(".config")
            .join("claude")
            .join(".credentials.json");
        if secondary.exists() && !primary.exists() {
            secondary
        } else {
            primary
        }
    }

    fn resolve_live_settings_path(user_home: &Path) -> PathBuf {
        let primary = user_home.join(".claude").join("settings.json");
        let secondary = user_home
            .join(".config")
            .join("claude")
            .join("settings.json");
        if secondary.exists() && !primary.exists() {
            secondary
        } else {
            primary
        }
    }

    pub fn extract_email_from_creds(creds_bytes: &[u8]) -> Option<String> {
        let val: Value = serde_json::from_slice(creds_bytes).ok()?;
        val.pointer("/claudeAiOauth/email")
            .or_else(|| val.pointer("/account/email"))
            .or_else(|| val.pointer("/account/emailAddress"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                val.pointer("/claudeAiOauth/accessToken")
                    .or_else(|| val.get("accessToken"))
                    .and_then(Value::as_str)
                    .and_then(inspect_jwt)
                    .and_then(|(_, email)| email)
            })
    }

    /// Claude `.credentials.json` 结构化分析（快照与 D-017 零拷贝磁盘活凭据
    /// 共用；纯本地 JSON/JWT 判读，零网络）。
    fn analyze_claude_credential_value(
        val: Value,
        mut details: HashMap<String, String>,
        checked_at: String,
        valid_message: &str,
    ) -> ProfileCheckResult {
        let oauth = val.get("claudeAiOauth").unwrap_or(&val);
        let has_access = oauth
            .get("accessToken")
            .or_else(|| oauth.get("oauthToken"))
            .or_else(|| oauth.get("token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let has_refresh = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());

        details.insert("hasAccessToken".to_string(), has_access.to_string());
        details.insert("hasRefreshToken".to_string(), has_refresh.to_string());

        if let Some(email) = oauth.get("email").and_then(Value::as_str).or_else(|| {
            oauth
                .get("accessToken")
                .and_then(Value::as_str)
                .and_then(inspect_jwt)
                .and_then(|(_, e)| e)
                .as_deref()
                .map(|_| "")
        }) {
            if !email.is_empty() {
                details.insert("account".to_string(), email.to_string());
            }
        }

        let exp = oauth.get("expiresAt").and_then(Value::as_i64).or_else(|| {
            oauth
                .get("accessToken")
                .and_then(Value::as_str)
                .and_then(inspect_jwt)
                .and_then(|(e, _)| e)
        });

        if let Some(exp_val) = exp {
            let (ok, status, msg, dt_str) = format_expiry_status(exp_val, has_refresh);
            details.insert("expiresAt".to_string(), dt_str);
            return ProfileCheckResult {
                ok,
                status: status.to_string(),
                message: msg,
                details,
                checked_at,
            };
        }

        if has_access {
            return ProfileCheckResult {
                ok: true,
                status: "valid".to_string(),
                message: valid_message.to_string(),
                details,
                checked_at,
            };
        }
        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "Claude OAuth 凭证缺少有效的 accessToken".to_string(),
            details,
            checked_at,
        }
    }

    fn is_auth_token_mode(payload: &SecretPayload) -> bool {
        payload
            .provider_options
            .get("claudeAuthMode")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("auth_token"))
    }

    /// Strip a trailing `[...]` marker suffix (e.g. `[1M]` / `[1m]`) from a model id.
    fn strip_model_bracket_suffix(raw: &str) -> &str {
        if raw.ends_with(']') {
            if let Some(open) = raw.rfind('[') {
                return &raw[..open];
            }
        }
        raw
    }

    /// Append the `[1M]` long-context marker when enabled and the model id does
    /// not already carry a bracket suffix; otherwise keep it unchanged.
    fn apply_1m_suffix_if_enabled(raw: &str, enabled: bool) -> String {
        if enabled && !raw.contains('[') {
            format!("{raw}[1M]")
        } else {
            raw.to_string()
        }
    }

    fn collect_claude_env_pairs(payload: &SecretPayload) -> Vec<(String, String)> {
        let enable_1m = payload
            .provider_options
            .get("claudeEnable1mSuffix")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        let mut pairs = Vec::new();
        if let Some(base_url) = payload.base_url.as_deref().filter(|s| !s.trim().is_empty()) {
            pairs.push((
                "ANTHROPIC_BASE_URL".to_string(),
                base_url.trim().to_string(),
            ));
        }
        if let Some(model) = payload.model.as_deref().filter(|s| !s.trim().is_empty()) {
            pairs.push((
                "ANTHROPIC_MODEL".to_string(),
                Self::apply_1m_suffix_if_enabled(model.trim(), enable_1m),
            ));
        }
        // Tiered model slots: the slot env carries the `[1M]` marker per
        // `claudeEnable1mSuffix`, while `_MODEL_NAME` prefers an independent
        // custom display name (`claude<Slot>ModelName`, trimmed non-empty) and
        // otherwise falls back to the plain id with any bracket suffix stripped.
        for (opt_key, name_opt_key, slot_env, name_env) in [
            (
                "claudeHaikuModel",
                "claudeHaikuModelName",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            ),
            (
                "claudeSonnetModel",
                "claudeSonnetModelName",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            ),
            (
                "claudeOpusModel",
                "claudeOpusModelName",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            ),
            (
                "claudeFableModel",
                "claudeFableModelName",
                "ANTHROPIC_DEFAULT_FABLE_MODEL",
                "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
            ),
        ] {
            if let Some(val) = payload
                .provider_options
                .get(opt_key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                let display_name = payload
                    .provider_options
                    .get(name_opt_key)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| Self::strip_model_bracket_suffix(val).to_string());
                pairs.push((
                    slot_env.to_string(),
                    Self::apply_1m_suffix_if_enabled(val, enable_1m),
                ));
                pairs.push((name_env.to_string(), display_name));
            }
        }
        if let Some(val) = payload
            .provider_options
            .get("claudeSmallFastModel")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            pairs.push((
                "ANTHROPIC_SMALL_FAST_MODEL".to_string(),
                Self::apply_1m_suffix_if_enabled(val, enable_1m),
            ));
        }
        for (opt_key, env_key) in [
            ("claudeTimeoutMs", "API_TIMEOUT_MS"),
            ("claudeMaxContextTokens", "CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
            ("claudeAutoCompactWindow", "CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        ] {
            if let Some(val) = payload
                .provider_options
                .get(opt_key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                pairs.push((env_key.to_string(), val.to_string()));
            }
        }
        // Sub-agent model override; falls back to the generic `subagentModel` key.
        if let Some(val) = payload
            .provider_options
            .get("claudeSubagentModel")
            .or_else(|| payload.provider_options.get("subagentModel"))
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            pairs.push((
                "CLAUDE_CODE_SUBAGENT_MODEL".to_string(),
                Self::apply_1m_suffix_if_enabled(val, enable_1m),
            ));
        }
        if payload
            .provider_options
            .get("claudeDisableTelemetry")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
        {
            pairs.push((
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(),
                "1".to_string(),
            ));
        }
        pairs
    }

    fn merge_settings_json(
        existing: Option<&[u8]>,
        payload: &SecretPayload,
        strip_old_auth: bool,
    ) -> Result<Vec<u8>> {
        let mut root: Value = parse_existing_json_object(
            existing,
            "existing Claude settings.json is not valid JSON",
        )?;

        let obj = root
            .as_object_mut()
            .context("Claude settings.json root must be a JSON object")?;

        let env_val = obj
            .entry("env")
            .or_insert_with(|| Value::Object(Map::new()));
        if !env_val.is_object() {
            *env_val = Value::Object(Map::new());
        }
        let env_map = env_val.as_object_mut().expect("env is object");

        if strip_old_auth {
            for key in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "ANTHROPIC_DEFAULT_SONNET_MODEL",
                "ANTHROPIC_DEFAULT_OPUS_MODEL",
                "ANTHROPIC_DEFAULT_FABLE_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
                "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
                "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
                "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "CLAUDE_CODE_SUBAGENT_MODEL",
                "API_TIMEOUT_MS",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
                "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            ] {
                env_map.remove(key);
            }
        }

        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            if Self::is_auth_token_mode(payload) {
                env_map.insert("ANTHROPIC_AUTH_TOKEN".to_string(), Value::String(trimmed));
                env_map.remove("ANTHROPIC_API_KEY");
            } else {
                env_map.insert("ANTHROPIC_API_KEY".to_string(), Value::String(trimmed));
                env_map.remove("ANTHROPIC_AUTH_TOKEN");
            }
        }

        for (k, v) in Self::collect_claude_env_pairs(payload) {
            env_map.insert(k, Value::String(v));
        }

        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env_map.insert(k.clone(), Value::String(v.clone()));
            }
        }

        serde_json::to_vec_pretty(&root).context("failed to serialize Claude settings.json")
    }

    /// Stage-094 (S4a)：隔离目录身份/配置文件写入（API 卡分支共用）。凭据仅
    /// 来自卡片 payload（绝不从宿主复制），`.claude.json` 与 `settings.json`
    /// 均为真实文件。
    fn write_isolated_identity_files(
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<()> {
        if let Some(creds_raw) = payload.files.get(CREDENTIALS_KEY) {
            write_snapshot_file(&instance_dir.join(".credentials.json"), creds_raw, true)?;
        }

        // I-094 / D-017 S3 返工：隔离目录 `.claude.json` 无论卡片带不带
        // OAUTH_ACCOUNT_KEY snippet 都读取宿主 `~/.claude.json` 模板并净化：
        // 带 snippet → strip=false（宿主 oauthAccount 随即被卡片自己的 snippet
        // 覆盖）并写入 hasCompletedOnboarding；无 snippet → strip=true 连宿主
        // oauthAccount 一并剥离，仅保留 theme/projects 等非身份偏好；宿主无
        // 模板或净化后为空对象时不造文件。
        let oauth_account = payload
            .files
            .get(OAUTH_ACCOUNT_KEY)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|snippet| snippet.get("oauthAccount").cloned());
        if let Some(oauth_account) = oauth_account {
            // Preserve host's trusted project dialogs and UI/terminal preferences from ~/.claude.json
            let template_path = user_home.join(".claude.json");
            let mut root = parse_existing_json_object(
                read_existing_file_bytes(&template_path)?.as_deref(),
                "existing .claude.json is not valid JSON",
            )?;
            // 宿主模板绝不能把 userID 等身份指纹带进副号隔离目录；oauthAccount
            // 无需在此剥离——下面即用卡片自己的 snippet 覆盖宿主值。
            crate::account_dirs::sanitize_claude_json_value(&mut root, false);
            let obj = root
                .as_object_mut()
                .context(".claude.json root must be a JSON object")?;
            obj.insert("oauthAccount".to_string(), oauth_account);
            obj.insert("hasCompletedOnboarding".to_string(), Value::Bool(true));
            let content = serde_json::to_vec_pretty(&root)?;
            atomic_write_file(&instance_dir.join(".claude.json"), &content, true)?;
        } else {
            let template = user_home.join(".claude.json");
            if template.is_file() {
                let mut root = parse_existing_json_object(
                    read_existing_file_bytes(&template)?.as_deref(),
                    "existing .claude.json is not valid JSON",
                )?;
                // 无 snippet：连宿主 oauthAccount 一并剥离（I-094 副号绝不
                // 共享宿主登录态/身份指纹）。
                crate::account_dirs::sanitize_claude_json_value(&mut root, true);
                if root.as_object().is_some_and(|o| !o.is_empty()) {
                    let content = serde_json::to_vec_pretty(&root)?;
                    atomic_write_file(&instance_dir.join(".claude.json"), &content, true)?;
                }
            }
        }

        let base_settings_path = Self::resolve_live_settings_path(user_home);
        let base_bytes = read_existing_file_bytes(&base_settings_path)?;
        let merged = Self::merge_settings_json(base_bytes.as_deref(), payload, true)?;
        atomic_write_file(&instance_dir.join("settings.json"), &merged, true)?;
        Ok(())
    }

    /// Stage-094 (S4a)：两种隔离目录布局共用的启动环境。
    fn build_isolated_env(
        instance_dir: &Path,
        payload: &SecretPayload,
    ) -> HashMap<String, String> {
        let mut env = HashMap::new();
        env.insert(
            "CLAUDE_CONFIG_DIR".to_string(),
            instance_dir.display().to_string(),
        );
        // Prevent `--resume` from reconnecting to the host's primary Claude supervisor daemon.
        env.insert(
            "CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(),
            "1".to_string(),
        );
        if let Some(api_key) = payload.api_key.as_deref().filter(|s| !s.trim().is_empty()) {
            let trimmed = api_key.trim().to_string();
            if Self::is_auth_token_mode(payload) {
                env.insert("ANTHROPIC_AUTH_TOKEN".to_string(), trimmed);
            } else {
                env.insert("ANTHROPIC_API_KEY".to_string(), trimmed);
            }
        }
        for (k, v) in Self::collect_claude_env_pairs(payload) {
            env.insert(k, v);
        }
        for (k, v) in &payload.extra_env {
            if !k.trim().is_empty() {
                env.insert(k.clone(), v.clone());
            }
        }
        env
    }

    fn effort_level_in(level: &str, ladder: &[&str]) -> bool {
        ladder
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(level))
    }

    fn env_map_mut(obj: &mut Map<String, Value>) -> Option<&mut Map<String, Value>> {
        obj.get_mut("env").and_then(Value::as_object_mut)
    }

    fn env_map_or_create(obj: &mut Map<String, Value>) -> &mut Map<String, Value> {
        let env = obj.entry("env".to_string()).or_insert_with(|| json!({}));
        if !env.is_object() {
            *env = json!({});
        }
        env.as_object_mut().expect("env is a JSON object")
    }

    fn upsert_model_setting(obj: &mut Map<String, Value>, model: &str, key: &str, value: Value) {
        let settings = obj
            .entry("modelSettings".to_string())
            .or_insert_with(|| json!({}));
        if !settings.is_object() {
            *settings = json!({});
        }
        let settings = settings
            .as_object_mut()
            .expect("modelSettings is a JSON object");
        let entry = settings
            .entry(model.to_string())
            .or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        entry
            .as_object_mut()
            .expect("modelSettings entry is a JSON object")
            .insert(key.to_string(), value);
    }

    /// The settings snapshot is the single source of truth: models dropped
    /// from model_thinking_levels / model_compact_overrides must not keep
    /// stale modelSettings overrides (their keys go back to "follow global").
    /// Unknown keys inside each modelSettings entry are kept; emptied entries
    /// (and an emptied modelSettings) are removed.
    fn cleanup_stale_model_settings(
        obj: &mut Map<String, Value>,
        settings: &ProfileRuntimeSettings,
    ) {
        let Some(model_settings) = obj.get_mut("modelSettings").and_then(Value::as_object_mut)
        else {
            return;
        };
        // D3 claude: the default thinking level lands in the default model's
        // per-model key, so exempt it from cleanup even when there is no
        // explicit model_thinking_levels entry. `max` is env-only and never
        // keeps a modelSettings effort key.
        let default_model = settings
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let default_plain_effort = settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .is_some_and(|level| Self::effort_level_in(level, CLAUDE_EFFORT_LEVELS));
        let entries: Vec<String> = model_settings.keys().cloned().collect();
        for model in entries {
            let keep_effort = settings.model_thinking_levels.iter().any(|(k, v)| {
                k.trim() == model && Self::effort_level_in(v.trim(), CLAUDE_EFFORT_LEVELS)
            }) || (default_plain_effort
                && default_model.is_some_and(|default| default == model));
            let keep_compact = settings
                .model_compact_overrides
                .keys()
                .any(|k| k.trim() == model);
            let entry_empty = match model_settings
                .get_mut(&model)
                .and_then(Value::as_object_mut)
            {
                Some(entry) => {
                    if !keep_effort {
                        entry.remove("effortLevel");
                    }
                    if !keep_compact {
                        entry.remove("autoCompactWindow");
                    }
                    entry.is_empty()
                }
                None => false,
            };
            if entry_empty {
                model_settings.remove(&model);
            }
        }
        if model_settings.is_empty() {
            obj.remove("modelSettings");
        }
    }

    /// Pure-config channel: only `settings_path` is read and written.
    /// `.credentials.json` and `.claude.json` are never opened, created, or
    /// modified here, and the `encrypted_payload` never enters this function.
    /// Returns true when the file was written.
    pub(crate) fn apply_runtime_settings_to_file(
        settings_path: &Path,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
    ) -> Result<bool> {
        let had_file = settings_path.exists();
        let existing = read_existing_file_bytes(settings_path)?;
        let mut root: Value = parse_existing_json_object(
            existing.as_deref(),
            "existing Claude settings.json is not valid JSON",
        )?;
        let obj = root
            .as_object_mut()
            .context("Claude settings.json root must be a JSON object")?;

        // default_model: third-party API presets route through
        // `env.ANTHROPIC_MODEL`; official OAuth profiles use top-level `model`.
        let default_model = settings
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(model) = default_model {
            if ctx.is_third_party_api {
                Self::env_map_or_create(obj).insert(
                    "ANTHROPIC_MODEL".to_string(),
                    Value::String(model.to_string()),
                );
            } else {
                obj.insert("model".to_string(), Value::String(model.to_string()));
                // A leftover env.ANTHROPIC_MODEL from a previous third-party
                // profile would override official routing — clean it up.
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("ANTHROPIC_MODEL");
                }
            }
        }

        // D3 claude: default thinking is stored under the default model's
        // per-model key, never as top-level `effortLevel` (legacy key always
        // removed). `max` is env-only because it locks every model.
        obj.remove("effortLevel");
        match settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) if level.eq_ignore_ascii_case("max") => {
                Self::env_map_or_create(obj).insert(
                    "CLAUDE_CODE_EFFORT_LEVEL".to_string(),
                    Value::String("max".to_string()),
                );
            }
            Some(level) if Self::effort_level_in(level, CLAUDE_EFFORT_LEVELS) => {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("CLAUDE_CODE_EFFORT_LEVEL");
                }
                // An explicit model_thinking_levels entry for the same model
                // is written below and therefore wins over this default.
                if let Some(model) = default_model {
                    Self::upsert_model_setting(
                        obj,
                        model,
                        "effortLevel",
                        Value::String(level.to_ascii_lowercase()),
                    );
                }
            }
            Some(_) => {
                // Invalid ladder value: ignored here; the API layer rejects it
                // with 400 before persisting.
            }
            None => {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("CLAUDE_CODE_EFFORT_LEVEL");
                }
            }
        }

        // Per-model effort: only values inside the Claude 2.1.329 Zod ladder.
        for (model, level) in &settings.model_thinking_levels {
            let model = model.trim();
            let level = level.trim();
            if model.is_empty() || !Self::effort_level_in(level, CLAUDE_EFFORT_LEVELS) {
                continue;
            }
            Self::upsert_model_setting(
                obj,
                model,
                "effortLevel",
                Value::String(level.to_ascii_lowercase()),
            );
        }

        // Subagent model + "include built-in subagents" switch (D3 claude).
        // Force defaults to enabled, so Explore/Plan also use the configured
        // model; disabling it clears the force flag so only the main-session
        // override remains.
        let force_builtin_subagents = settings.effective_subagent_model_force();
        match settings
            .subagent_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(model) => {
                let env = Self::env_map_or_create(obj);
                env.insert(
                    "CLAUDE_CODE_SUBAGENT_MODEL".to_string(),
                    Value::String(model.to_string()),
                );
                if force_builtin_subagents {
                    env.insert(
                        "CLAUDE_CODE_SUBAGENT_MODEL_FORCE".to_string(),
                        Value::String("1".to_string()),
                    );
                } else {
                    env.remove("CLAUDE_CODE_SUBAGENT_MODEL_FORCE");
                }
            }
            None => {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("CLAUDE_CODE_SUBAGENT_MODEL");
                    env.remove("CLAUDE_CODE_SUBAGENT_MODEL_FORCE");
                }
            }
        }
        // Subagent thinking: `inherit`/unset clear the env key; the ladder is
        // written verbatim (lowercase) otherwise.
        match settings
            .subagent_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(level) if level.eq_ignore_ascii_case("inherit") => {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("CLAUDE_CODE_SUBAGENT_EFFORT");
                }
            }
            Some(level) if Self::effort_level_in(level, CLAUDE_SUBAGENT_EFFORT_LEVELS) => {
                Self::env_map_or_create(obj).insert(
                    "CLAUDE_CODE_SUBAGENT_EFFORT".to_string(),
                    Value::String(level.to_ascii_lowercase()),
                );
            }
            Some(_) => {}
            None => {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("CLAUDE_CODE_SUBAGENT_EFFORT");
                }
            }
        }

        // Auto-compact master switch (D3 claude): top-level
        // `autoCompactEnabled` bool; the legacy env flag is always cleared.
        // `None` leaves a user-provided top-level value untouched.
        if let Some(env) = Self::env_map_mut(obj) {
            env.remove("DISABLE_AUTO_COMPACT");
        }
        if let Some(enabled) = settings.auto_compact_enabled {
            obj.insert("autoCompactEnabled".to_string(), Value::Bool(enabled));
        }

        // Compaction windows: values below Claude's 100000 floor are ignored
        // (the API layer already rejects them with 400).
        match settings.auto_compact_trigger_tokens {
            Some(tokens) if tokens >= CLAUDE_MIN_COMPACT_WINDOW => {
                obj.insert("autoCompactWindow".to_string(), Value::from(tokens));
            }
            _ => {
                obj.remove("autoCompactWindow");
            }
        }
        for (model, tokens) in &settings.model_compact_overrides {
            let model = model.trim();
            if model.is_empty() || *tokens < CLAUDE_MIN_COMPACT_WINDOW {
                continue;
            }
            Self::upsert_model_setting(obj, model, "autoCompactWindow", Value::from(*tokens));
        }

        Self::cleanup_stale_model_settings(obj, settings);

        let obj_after = root.as_object().expect("root is a JSON object");
        if obj_after.is_empty() && !had_file {
            return Ok(false);
        }
        let bytes =
            serde_json::to_vec_pretty(&root).context("failed to serialize Claude settings.json")?;
        atomic_write_file(settings_path, &bytes, true)?;
        Ok(true)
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
    /// 调用层能提供面板 user_home 时解析（Claude 沿 live 凭据路径解析，含
    /// `.config/claude` 回退；绝不猜进程真实 HOME）。
    fn bound_account_dir(payload: &SecretPayload, user_home: Option<&Path>) -> Option<PathBuf> {
        let raw = payload
            .extra_env
            .get(crate::account_dirs::ACCOUNT_DIR_ENV)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())?;
        if raw == crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL {
            return user_home.map(|home| {
                Self::resolve_live_credentials_path(home)
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| home.join(".claude"))
            });
        }
        Some(PathBuf::from(raw))
    }

    /// 只读检查绑定账号目录内 `.credentials.json` 登录态（零网络）；缺失时
    /// 给出「待原生 CLI 登录」引导。
    fn check_account_dir_creds(
        dir: &Path,
        mut details: HashMap<String, String>,
        checked_at: String,
    ) -> ProfileCheckResult {
        details.insert("accountDir".to_string(), dir.display().to_string());
        let creds_path = dir.join(".credentials.json");
        let Some(bytes) = fs::read(&creds_path).ok().filter(|b| !b.is_empty()) else {
            return ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: "Claude 账号目录待原生 CLI 登录：尚无 .credentials.json，请通过「登录终端」用原版 claude CLI 完成登录".to_string(),
                details,
                checked_at,
            };
        };
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(val) => Self::analyze_claude_credential_value(
                val,
                details,
                checked_at,
                "Claude 账号目录 OAuth 凭证结构完整",
            ),
            Err(e) => ProfileCheckResult {
                ok: false,
                status: "error".to_string(),
                message: format!("Claude 账号目录 .credentials.json 解析失败: {e}"),
                details,
                checked_at,
            },
        }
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

    /// D-021：仅在 `claude_dir` 内写 `settings.json`（及可选 `.credentials.json`
    /// 快照），严禁触碰 `user_home/.claude.json` 或宿主 `~/.claude/`。宿主默认
    /// 通道（`apply_to_default`，另保留旧快照 `.claude.json` oauthAccount 兼容
    /// 分支）与单一共享 API 副本目录通道（S2 接线 `accounts/claude/api-shared`）
    /// 共用本核心逻辑。
    pub(crate) fn apply_to_dir(
        &self,
        claude_dir: &Path,
        payload: &SecretPayload,
    ) -> Result<Vec<PathBuf>> {
        let mut touched = Vec::new();
        fs::create_dir_all(claude_dir)
            .with_context(|| format!("failed to create {}", claude_dir.display()))?;

        let settings_path = claude_dir.join("settings.json");
        let existing_bytes = read_existing_file_bytes(&settings_path)?;
        // Merge before writing anything: a corrupt existing settings
        // file aborts the whole write with the original bytes intact.
        // Strip old auth env keys so switching between API key and OAuth snapshot is clean
        let updated_settings = Self::merge_settings_json(existing_bytes.as_deref(), payload, true)?;

        if let Some(creds_raw) = payload.files.get(CREDENTIALS_KEY) {
            let creds_path = claude_dir.join(".credentials.json");
            write_snapshot_file(&creds_path, creds_raw, true)?;
            touched.push(creds_path);
        }

        atomic_write_file(&settings_path, &updated_settings, true)?;
        touched.push(settings_path);

        Ok(touched)
    }

}

impl AgentProvider for ClaudeProvider {
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)> {
        let mut payload = SecretPayload::default();
        let mut hints = Vec::new();

        let creds_path = Self::resolve_live_credentials_path(user_home);
        if creds_path.exists() {
            let bytes = fs::read(&creds_path)
                .with_context(|| format!("failed to read {}", creds_path.display()))?;
            if let Some(email) = Self::extract_email_from_creds(&bytes) {
                hints.push(email);
            } else {
                hints.push("OAuth Credentials".to_string());
            }
            payload
                .files
                .insert(CREDENTIALS_KEY.to_string(), encode_snapshot_bytes(&bytes));
        }

        let claude_json_path = user_home.join(".claude.json");
        if claude_json_path.exists() {
            if let Ok(bytes) = fs::read(&claude_json_path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(oauth_account) = val.get("oauthAccount") {
                        if let Some(email) = oauth_account
                            .get("emailAddress")
                            .or_else(|| oauth_account.get("email"))
                            .and_then(Value::as_str)
                        {
                            if hints.iter().all(|h| h == "OAuth Credentials") {
                                hints.clear();
                                hints.push(email.to_string());
                            }
                        }
                        let snippet = json!({ "oauthAccount": oauth_account });
                        payload.files.insert(
                            OAUTH_ACCOUNT_KEY.to_string(),
                            serde_json::to_string_pretty(&snippet)?,
                        );
                    }
                }
            }
        }

        let settings_path = Self::resolve_live_settings_path(user_home);
        if settings_path.exists() {
            let bytes = fs::read(&settings_path)
                .with_context(|| format!("failed to read {}", settings_path.display()))?;
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(env_obj) = val.get("env").and_then(Value::as_object) {
                    if let Some(key) = env_obj
                        .get("ANTHROPIC_API_KEY")
                        .or_else(|| env_obj.get("ANTHROPIC_AUTH_TOKEN"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        payload.api_key = Some(key.to_string());
                        if env_obj.contains_key("ANTHROPIC_AUTH_TOKEN")
                            && !env_obj.contains_key("ANTHROPIC_API_KEY")
                        {
                            payload
                                .extra_env
                                .insert("ANTHROPIC_AUTH_TOKEN".to_string(), key.to_string());
                        }
                        if hints.is_empty() {
                            hints.push(mask_secret(key));
                        }
                    }
                    if let Some(url) = env_obj
                        .get("ANTHROPIC_BASE_URL")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        payload.base_url = Some(url.to_string());
                    }
                    if let Some(model) = env_obj
                        .get("ANTHROPIC_MODEL")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        payload.model = Some(model.to_string());
                    }
                    for (k, v) in env_obj {
                        if !matches!(
                            k.as_str(),
                            "ANTHROPIC_API_KEY" | "ANTHROPIC_BASE_URL" | "ANTHROPIC_MODEL"
                        ) && k.starts_with("ANTHROPIC_")
                        {
                            if let Some(s) = v.as_str() {
                                payload.extra_env.insert(k.clone(), s.to_string());
                            }
                        }
                    }
                }
            }
        }

        if payload.files.is_empty() && payload.api_key.is_none() && payload.extra_env.is_empty() {
            bail!(
                "未在本机检测到 Claude Code 登录态或 API Key 配置（~/.claude/.credentials.json 或 ~/.claude/settings.json）"
            );
        }

        let hint = if hints.is_empty() {
            "Claude Snapshot".to_string()
        } else {
            hints.join(" · ")
        };
        Ok((payload, hint))
    }

    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf> {
        vec![
            Self::resolve_live_credentials_path(user_home),
            user_home.join(".claude").join("settings.json"),
            user_home.join(".claude.json"),
        ]
    }

    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>> {
        let mut touched = self.apply_to_dir(&user_home.join(".claude"), payload)?;

        // 旧快照的 `.claude.json` oauthAccount 兼容分支：仅宿主默认通道保留
        // （共享副本目录/副号通道严禁触碰 `user_home/.claude.json`）。
        if let Some(oauth_snippet_raw) = payload.files.get(OAUTH_ACCOUNT_KEY) {
            if let Ok(snippet) = serde_json::from_str::<Value>(oauth_snippet_raw) {
                if let Some(oauth_account) = snippet.get("oauthAccount") {
                    let claude_json_path = user_home.join(".claude.json");
                    let mut root: Value = parse_existing_json_object(
                        read_existing_file_bytes(&claude_json_path)?.as_deref(),
                        "existing .claude.json is not valid JSON",
                    )?;
                    let obj = root
                        .as_object_mut()
                        .context(".claude.json root must be a JSON object")?;
                    obj.insert("oauthAccount".to_string(), oauth_account.clone());
                    let bytes = serde_json::to_vec_pretty(&root)?;
                    atomic_write_file(&claude_json_path, &bytes, true)?;
                    touched.push(claude_json_path);
                }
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
        // D-017 零拷贝账号卡（带 PANEL_ACCOUNT_DIR）：绝不把任何凭据拷进
        // instances/，直接确保固定账号目录骨架并以目录环境（CLAUDE_CONFIG_DIR
        // + CLAUDE_SHIM_BYPASS + CLAUDE_CODE_DISABLE_AGENT_VIEW）启动原版 CLI。
        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Claude, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir = panel_data_dir_for_account_dir(AgentKind::Claude, &account_dir, user_home);
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_skeleton(
                    AgentKind::Claude,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Claude,
                &account_dir,
                is_host_default,
                &data_dir,
            ) {
                env.insert(k, v);
            }
            // 卡片绑定键已在上解析；哨兵/具体路径绝不泄入子进程环境。
            for (k, v) in &payload.extra_env {
                let kt = k.trim();
                if !kt.is_empty() && kt != crate::account_dirs::ACCOUNT_DIR_ENV {
                    env.insert(kt.to_string(), v.clone());
                }
            }
            return Ok(env);
        }

        fs::create_dir_all(instance_dir)
            .with_context(|| format!("failed to create {}", instance_dir.display()))?;

        Self::write_isolated_identity_files(instance_dir, user_home, payload)?;

        // Shallow isolation: share conversation history & session metadata via symlinks.
        let host_claude_dir = user_home.join(".claude");
        for item in ["projects", "todos", "shell-snapshots", "sessions"] {
            super::symlink_if_target_exists(&host_claude_dir.join(item), &instance_dir.join(item))?;
        }

        Ok(Self::build_isolated_env(instance_dir, payload))
    }

    /// Stage-094 (S4a): `full_copy == true` keeps the zero-copy account-card
    /// branch (with a materialized account skeleton) and turns the API-card /
    /// isolated-dir branch into a real copy: session data starts empty, config
    /// artifacts are materialized, and no symlink into `~/.claude` is created.
    fn prepare_isolated_dir_with_options(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
        options: IsolatedDirOptions,
    ) -> Result<HashMap<String, String>> {
        if !options.full_copy {
            return self.prepare_isolated_dir(instance_dir, user_home, payload);
        }

        if let Some(resolved) =
            crate::account_dirs::resolve_account_dir(AgentKind::Claude, payload, user_home)
        {
            let (account_dir, is_host_default) = resolved?;
            let data_dir = panel_data_dir_for_account_dir(AgentKind::Claude, &account_dir, user_home);
            if !is_host_default {
                crate::account_dirs::ensure_account_dir_full_copy_skeleton(
                    AgentKind::Claude,
                    &account_dir,
                    user_home,
                    &data_dir,
                )?;
            }
            let mut env = HashMap::new();
            for (k, v) in crate::account_dirs::build_account_launch_env(
                AgentKind::Claude,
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

        fs::create_dir_all(instance_dir)
            .with_context(|| format!("failed to create {}", instance_dir.display()))?;

        Self::write_isolated_identity_files(instance_dir, user_home, payload)?;

        // 会话数据类：建空不复制（先摘旧软链，绝不镜像宿主历史）。
        for item in [
            "projects",
            "todos",
            "shell-snapshots",
            "sessions",
            "session-env",
            "file-history",
        ] {
            ensure_empty_dir_materialized(&instance_dir.join(item))?;
        }
        ensure_empty_file_materialized(&instance_dir.join("history.jsonl"))?;

        // 非凭据配置类：从宿主实体复制为真实文件/目录（凭据保护词在复制器内
        // 统一跳过，绝不复制 `.credentials.json` 或任何凭据文件）。
        let host_claude_dir = user_home.join(".claude");
        for item in ["CLAUDE.md", "skills", "agents", "plugins"] {
            copy_path_materialized(&host_claude_dir.join(item), &instance_dir.join(item))?;
        }

        Ok(Self::build_isolated_env(instance_dir, payload))
    }

    fn detect_live_summary(&self, user_home: &Path) -> (bool, String) {
        let creds_path = Self::resolve_live_credentials_path(user_home);
        let mut parts = Vec::new();

        let settings_path = Self::resolve_live_settings_path(user_home);
        if settings_path.exists() {
            if let Ok(bytes) = fs::read(&settings_path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(env) = val.get("env").and_then(Value::as_object) {
                        if let Some(key) = env
                            .get("ANTHROPIC_API_KEY")
                            .or_else(|| env.get("ANTHROPIC_AUTH_TOKEN"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            parts.push(format!("API Key ({})", mask_secret(key)));
                        }
                        if let Some(url) = env
                            .get("ANTHROPIC_BASE_URL")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            parts.push(url.to_string());
                        }
                    }
                }
            }
        }

        if creds_path.exists() {
            if let Ok(bytes) = fs::read(&creds_path) {
                if let Some(email) = Self::extract_email_from_creds(&bytes) {
                    parts.push(format!("OAuth ({email})"));
                } else {
                    parts.push("OAuth (.credentials.json)".to_string());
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

        if let Some(creds_raw) = payload.files.get(CREDENTIALS_KEY) {
            details.insert("authType".to_string(), "OAuth Snapshot".to_string());
            return match decode_snapshot_bytes(creds_raw)
                .and_then(|b| serde_json::from_slice::<Value>(&b).map_err(Into::into))
            {
                Ok(val) => Self::analyze_claude_credential_value(
                    val,
                    details,
                    checked_at,
                    "Claude OAuth 凭证文件结构完整",
                ),
                Err(e) => ProfileCheckResult {
                    ok: false,
                    status: "error".to_string(),
                    message: format!("Claude 凭证 JSON 解析失败: {e}"),
                    details,
                    checked_at,
                },
            };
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
                message: "Claude API Key 格式校验通过".to_string(),
                details,
                checked_at,
            };
        }

        if let Some(token) = payload.extra_env.get("ANTHROPIC_AUTH_TOKEN") {
            if !token.trim().is_empty() {
                details.insert("authType".to_string(), "Auth Token".to_string());
                details.insert("maskedKey".to_string(), mask_secret(token));
                return ProfileCheckResult {
                    ok: true,
                    status: "valid".to_string(),
                    message: "Claude ANTHROPIC_AUTH_TOKEN 校验通过".to_string(),
                    details,
                    checked_at,
                };
            }
        }

        ProfileCheckResult {
            ok: false,
            status: "error".to_string(),
            message: "未配置可用的 Claude API Key 或 OAuth 凭证".to_string(),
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
        let settings_path = user_home.join(".claude").join("settings.json");
        if Self::apply_runtime_settings_to_file(&settings_path, settings, ctx)? {
            Ok(vec![settings_path])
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
        // prepare_isolated_dir keeps Claude state flat in `<instance_dir>`.
        let settings_path = instance_dir.join("settings.json");
        Self::apply_runtime_settings_to_file(&settings_path, settings, ctx)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn claude_apply_preserves_unrelated_settings_and_isolates() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"preToolUse":[]},"permissions":{"allow":["Bash"]},"env":{"OTHER_VAR":"keep-me","ANTHROPIC_API_KEY":"old"}}"#,
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-ant-new-9999".into()),
            base_url: Some("https://relay.example.com".into()),
            model: Some("claude-opus-4".into()),
            extra_env: HashMap::new(),
            files: HashMap::new(),
            ..Default::default()
        };

        let provider = ClaudeProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(updated["permissions"]["allow"][0], "Bash");
        assert!(updated["hooks"].is_object());
        assert_eq!(updated["env"]["OTHER_VAR"], "keep-me");
        assert_eq!(updated["env"]["ANTHROPIC_API_KEY"], "sk-ant-new-9999");
        assert_eq!(
            updated["env"]["ANTHROPIC_BASE_URL"],
            "https://relay.example.com"
        );

        let inst_dir = tmp.path().join("inst1");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(inst_dir.to_string_lossy().as_ref())
        );
        assert_eq!(
            env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-new-9999")
        );
        assert!(inst_dir.join("settings.json").exists());
    }

    #[test]
    fn claude_apply_oauth_strips_api_key_env_and_preserves_other_settings() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"hooks":{"stop":[]},"env":{"OTHER_VAR":"keep","ANTHROPIC_API_KEY":"old-key","ANTHROPIC_AUTH_TOKEN":"old-tok","ANTHROPIC_BASE_URL":"https://relay.test"}}"#,
        )
        .unwrap();

        let mut files = HashMap::new();
        files.insert(
            CREDENTIALS_KEY.to_string(),
            json!({
                "claudeAiOauth": {
                    "accessToken": "claude-acc",
                    "refreshToken": "claude-ref",
                    "expiresAt": 4102444800000i64,
                    "scopes": ["user:inference"]
                }
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        let provider = ClaudeProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        assert!(claude_dir.join(".credentials.json").exists());
        let updated: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(updated["hooks"].is_object());
        assert_eq!(updated["env"]["OTHER_VAR"], "keep");
        assert!(updated["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(updated["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(updated["env"].get("ANTHROPIC_BASE_URL").is_none());
    }

    #[test]
    fn claude_provider_options_auth_token_model_slots_timeout_and_telemetry() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_API_KEY":"stale-api-key","ANTHROPIC_DEFAULT_HAIKU_MODEL":"stale-haiku","KEEP_ME":"1"}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("claudeAuthMode".into(), "auth_token".into());
        provider_options.insert("claudeHaikuModel".into(), "deepseek-chat".into());
        provider_options.insert("claudeSonnetModel".into(), "deepseek-chat".into());
        provider_options.insert("claudeOpusModel".into(), "deepseek-reasoner".into());
        provider_options.insert("claudeSmallFastModel".into(), "deepseek-chat".into());
        provider_options.insert("claudeTimeoutMs".into(), "600000".into());
        provider_options.insert("claudeDisableTelemetry".into(), "true".into());

        let payload = SecretPayload {
            api_key: Some("ds-token-8888".into()),
            base_url: Some("https://api.deepseek.com/anthropic".into()),
            model: Some("deepseek-chat".into()),
            extra_env: HashMap::from([(
                "ANTHROPIC_SMALL_FAST_MODEL".into(),
                "override-fast".into(),
            )]),
            files: HashMap::new(),
            provider_options,
        };

        let provider = ClaudeProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(updated["env"]["KEEP_ME"], "1");
        assert!(updated["env"].get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(updated["env"]["ANTHROPIC_AUTH_TOKEN"], "ds-token-8888");
        assert_eq!(
            updated["env"]["ANTHROPIC_BASE_URL"],
            "https://api.deepseek.com/anthropic"
        );
        assert_eq!(updated["env"]["ANTHROPIC_MODEL"], "deepseek-chat");
        assert_eq!(
            updated["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"],
            "deepseek-chat"
        );
        assert_eq!(
            updated["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "deepseek-chat"
        );
        assert_eq!(
            updated["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"],
            "deepseek-reasoner"
        );
        assert_eq!(
            updated["env"]["ANTHROPIC_SMALL_FAST_MODEL"],
            "override-fast"
        );
        assert_eq!(updated["env"]["API_TIMEOUT_MS"], "600000");
        assert_eq!(
            updated["env"]["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"],
            "1"
        );

        let inst_dir = tmp.path().join("inst-auth-token");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert_eq!(
            env.get("ANTHROPIC_AUTH_TOKEN").map(String::as_str),
            Some("ds-token-8888")
        );
        assert_eq!(
            env.get("ANTHROPIC_DEFAULT_HAIKU_MODEL").map(String::as_str),
            Some("deepseek-chat")
        );
        assert_eq!(
            env.get("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .map(String::as_str),
            Some("deepseek-chat")
        );
        assert_eq!(
            env.get("ANTHROPIC_DEFAULT_OPUS_MODEL").map(String::as_str),
            Some("deepseek-reasoner")
        );
        assert_eq!(
            env.get("ANTHROPIC_SMALL_FAST_MODEL").map(String::as_str),
            Some("override-fast")
        );
        assert_eq!(
            env.get("API_TIMEOUT_MS").map(String::as_str),
            Some("600000")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC")
                .map(String::as_str),
            Some("1")
        );

        // Switching back to api_key mode strips old ANTHROPIC_AUTH_TOKEN and old model slots
        let api_key_payload = SecretPayload {
            api_key: Some("sk-ant-back-1234".into()),
            base_url: Some("https://api.anthropic.com".into()),
            provider_options: HashMap::from([("claudeAuthMode".into(), "api_key".into())]),
            ..Default::default()
        };
        provider.apply_to_default(&home, &api_key_payload).unwrap();
        let switched: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(switched["env"]["ANTHROPIC_API_KEY"], "sk-ant-back-1234");
        assert!(switched["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(switched["env"]
            .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .is_none());
        assert!(switched["env"].get("ANTHROPIC_MODEL").is_none());
    }

    #[test]
    fn claude_shallow_isolation_symlinks_disable_agent_view_and_safe_cleanup() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_claude = home.join(".claude");
        fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
        fs::create_dir_all(host_claude.join("sessions")).unwrap();
        fs::write(
            host_claude.join("projects").join("p1").join("s1.jsonl"),
            "{}\n",
        )
        .unwrap();
        fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
        fs::write(host_claude.join("settings.json"), r#"{"env":{}}"#).unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-ant-test-123".into()),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst-claude-shallow");
        let env = ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW")
                .map(String::as_str),
            Some("1")
        );
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(inst_dir.join("projects"))
                .unwrap()
                .file_type()
                .is_symlink());
            assert!(fs::symlink_metadata(inst_dir.join("sessions"))
                .unwrap()
                .file_type()
                .is_symlink());
        }
        assert!(!fs::symlink_metadata(inst_dir.join("settings.json"))
            .unwrap()
            .file_type()
            .is_symlink());

        // Safe cleanup leaves host files intact
        fs::remove_dir_all(&inst_dir).unwrap();
        assert!(host_claude
            .join("projects")
            .join("p1")
            .join("s1.jsonl")
            .exists());
        assert!(host_claude.join("sessions").join("123.json").exists());

        // extra_env can override CLAUDE_CODE_DISABLE_AGENT_VIEW
        let mut override_payload = payload;
        override_payload
            .extra_env
            .insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".into(), "0".into());
        let env2 = ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &override_payload)
            .unwrap();
        assert_eq!(
            env2.get("CLAUDE_CODE_DISABLE_AGENT_VIEW")
                .map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn claude_oauth_switch_cleans_tuning_env_keys() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"API_TIMEOUT_MS":"600000","CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1","CLAUDE_CODE_MAX_CONTEXT_TOKENS":"200000","CLAUDE_CODE_AUTO_COMPACT_WINDOW":"160000","KEEP_ME":"yes"}}"#,
        )
        .unwrap();

        let mut files = HashMap::new();
        files.insert(
            CREDENTIALS_KEY.to_string(),
            json!({
                "claudeAiOauth": {
                    "accessToken": "claude-acc-2",
                    "refreshToken": "claude-ref-2",
                    "expiresAt": 4102444800000i64
                }
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };

        ClaudeProvider.apply_to_default(&home, &payload).unwrap();
        let updated: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        let env = updated["env"].as_object().unwrap();
        for key in [
            "API_TIMEOUT_MS",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
        ] {
            assert!(
                !env.contains_key(key),
                "stale {key} must be cleaned on OAuth switch"
            );
        }
        assert_eq!(env.get("KEEP_ME").and_then(Value::as_str), Some("yes"));
    }

    #[test]
    fn claude_max_context_options_passthrough_to_env() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("claudeMaxContextTokens".into(), "262144".into());
        provider_options.insert("claudeAutoCompactWindow".into(), "262144".into());
        let payload = SecretPayload {
            api_key: Some("sk-kimi-claude-666".into()),
            base_url: Some("https://api.kimi.com/coding/".into()),
            model: Some("kimi-for-coding".into()),
            provider_options,
            ..Default::default()
        };

        let provider = ClaudeProvider;
        provider.apply_to_default(&home, &payload).unwrap();
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings["env"]["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "262144");
        assert_eq!(settings["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"], "262144");

        let inst_dir = tmp.path().join("inst-claude-ctx");
        let env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            env.get("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .map(String::as_str),
            Some("262144")
        );
        assert_eq!(
            env.get("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .map(String::as_str),
            Some("262144")
        );
    }

    #[test]
    fn claude_model_bracket_suffix_helpers() {
        assert_eq!(
            ClaudeProvider::strip_model_bracket_suffix("glm-4.7[1M]"),
            "glm-4.7"
        );
        assert_eq!(
            ClaudeProvider::strip_model_bracket_suffix("glm-4.7[1m]"),
            "glm-4.7"
        );
        assert_eq!(
            ClaudeProvider::strip_model_bracket_suffix("glm-4.7"),
            "glm-4.7"
        );
        // Only the last trailing bracket group is stripped.
        assert_eq!(
            ClaudeProvider::strip_model_bracket_suffix("a[b][1M]"),
            "a[b]"
        );
        assert_eq!(
            ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7", true),
            "glm-4.7[1M]"
        );
        assert_eq!(
            ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7", false),
            "glm-4.7"
        );
        // An existing bracket suffix is kept verbatim, never double-appended.
        assert_eq!(
            ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7[1m]", true),
            "glm-4.7[1m]"
        );
        assert_eq!(
            ClaudeProvider::apply_1m_suffix_if_enabled("glm-4.7[1M]", false),
            "glm-4.7[1M]"
        );
    }

    #[test]
    fn claude_1m_suffix_and_model_name_slots_written_and_stripped_on_switch() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_DEFAULT_SONNET_MODEL_NAME":"stale-sonnet-name","CLAUDE_CODE_SUBAGENT_MODEL":"stale-sub","KEEP_ME":"yes"}}"#,
        )
        .unwrap();

        let mut provider_options = HashMap::new();
        provider_options.insert("claudeEnable1mSuffix".into(), "true".into());
        provider_options.insert("claudeHaikuModel".into(), "haiku-fast[1m]".into());
        provider_options.insert("claudeSonnetModel".into(), "sonnet-main".into());
        provider_options.insert("claudeOpusModel".into(), "opus-heavy".into());
        provider_options.insert("claudeFableModel".into(), "fable-slot".into());
        provider_options.insert("claudeSmallFastModel".into(), "small-fast".into());
        provider_options.insert("claudeSubagentModel".into(), "sub-agent".into());

        let payload = SecretPayload {
            api_key: Some("sk-ant-1m-7777".into()),
            base_url: Some("https://relay.example.com".into()),
            model: Some("main-model".into()),
            provider_options,
            ..Default::default()
        };

        let provider = ClaudeProvider;
        provider.apply_to_default(&home, &payload).unwrap();

        let updated: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        let env = updated["env"].as_object().unwrap();

        // Main model carries the [1M] marker when enabled.
        assert_eq!(env["ANTHROPIC_MODEL"], "main-model[1M]");
        // Already-suffixed slot value stays verbatim; plain values get [1M] appended.
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-fast[1m]");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "haiku-fast");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-main[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"], "sonnet-main");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "opus-heavy[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"], "opus-heavy");
        assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-slot[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"], "fable-slot");
        assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "small-fast[1M]");
        assert_eq!(env["CLAUDE_CODE_SUBAGENT_MODEL"], "sub-agent[1M]");
        assert_eq!(env["KEEP_ME"], "yes");

        let inst_dir = tmp.path().join("inst-claude-1m");
        let inst_env = provider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        assert_eq!(
            inst_env
                .get("ANTHROPIC_DEFAULT_FABLE_MODEL_NAME")
                .map(String::as_str),
            Some("fable-slot")
        );
        assert_eq!(
            inst_env
                .get("CLAUDE_CODE_SUBAGENT_MODEL")
                .map(String::as_str),
            Some("sub-agent[1M]")
        );

        // Switching to a bare api_key payload strips every slot/subagent/1M env key.
        let bare = SecretPayload {
            api_key: Some("sk-ant-back-2222".into()),
            ..Default::default()
        };
        provider.apply_to_default(&home, &bare).unwrap();
        let switched: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        let switched_env = switched["env"].as_object().unwrap();
        for key in [
            "ANTHROPIC_MODEL",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_FABLE_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_NAME",
            "ANTHROPIC_DEFAULT_OPUS_MODEL_NAME",
            "ANTHROPIC_DEFAULT_FABLE_MODEL_NAME",
            "ANTHROPIC_SMALL_FAST_MODEL",
            "CLAUDE_CODE_SUBAGENT_MODEL",
        ] {
            assert!(
                !switched_env.contains_key(key),
                "stale {key} must be stripped on switch"
            );
        }
        assert_eq!(switched_env["ANTHROPIC_API_KEY"], "sk-ant-back-2222");
        assert_eq!(switched_env["KEEP_ME"], "yes");
    }

    #[test]
    fn claude_subagent_model_falls_back_to_generic_key_and_name_slots_without_1m() {
        // Generic `subagentModel` fallback still writes CLAUDE_CODE_SUBAGENT_MODEL.
        let fallback_payload = SecretPayload {
            api_key: Some("sk-ant-sub-3333".into()),
            provider_options: HashMap::from([("subagentModel".into(), "generic-sub".into())]),
            ..Default::default()
        };
        let merged = ClaudeProvider::merge_settings_json(None, &fallback_payload, true).unwrap();
        let doc: Value = serde_json::from_slice(&merged).unwrap();
        assert_eq!(doc["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "generic-sub");

        // Without claudeEnable1mSuffix the marker is never appended, but the
        // plain _MODEL_NAME slots are still auto-written.
        let plain_payload = SecretPayload {
            api_key: Some("sk-ant-plain-4444".into()),
            model: Some("main-model".into()),
            provider_options: HashMap::from([
                ("claudeSonnetModel".into(), "sonnet-main".into()),
                ("claudeFableModel".into(), "fable-slot".into()),
            ]),
            ..Default::default()
        };
        let merged_plain = ClaudeProvider::merge_settings_json(None, &plain_payload, true).unwrap();
        let doc_plain: Value = serde_json::from_slice(&merged_plain).unwrap();
        assert_eq!(doc_plain["env"]["ANTHROPIC_MODEL"], "main-model");
        assert_eq!(
            doc_plain["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"],
            "sonnet-main"
        );
        assert_eq!(
            doc_plain["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"],
            "sonnet-main"
        );
        assert_eq!(
            doc_plain["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"],
            "fable-slot"
        );
        assert_eq!(
            doc_plain["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"],
            "fable-slot"
        );
        assert!(doc_plain["env"]
            .as_object()
            .unwrap()
            .get("CLAUDE_CODE_SUBAGENT_MODEL")
            .is_none());
    }

    #[test]
    fn claude_mixed_1m_slots_keep_own_markers_and_custom_display_names() {
        // Mixed 1M profile with `claudeEnable1mSuffix` unset: every slot keeps
        // its own stored `[1M]` marker verbatim (no blanket append/stripping),
        // while `_MODEL_NAME` slots prefer an independent custom display name
        // and fall back to auto-stripping when the custom key is blank/absent.
        let payload = SecretPayload {
            api_key: Some("sk-ant-mixed-5555".into()),
            model: Some("main-model".into()),
            provider_options: HashMap::from([
                ("claudeHaikuModel".into(), "haiku-x".into()),
                ("claudeHaikuModelName".into(), "  Haiku Custom  ".into()),
                ("claudeSonnetModel".into(), "sonnet-x[1M]".into()),
                ("claudeOpusModel".into(), "glm-5.4[1M]".into()),
                ("claudeOpusModelName".into(), "GLM-5.4 Custom".into()),
                ("claudeFableModel".into(), "fable-x[1M]".into()),
                ("claudeFableModelName".into(), "   ".into()),
            ]),
            ..Default::default()
        };
        let merged = ClaudeProvider::merge_settings_json(None, &payload, true).unwrap();
        let doc: Value = serde_json::from_slice(&merged).unwrap();
        let env = doc["env"].as_object().unwrap();

        assert_eq!(env["ANTHROPIC_MODEL"], "main-model");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-x");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME"], "Haiku Custom");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-x[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL_NAME"], "sonnet-x");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "glm-5.4[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL_NAME"], "GLM-5.4 Custom");
        assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-x[1M]");
        assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"], "fable-x");
        assert!(env.get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
    }

    fn claude_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn claude_runtime_settings_official_vs_third_party_and_effort_rules() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"permissions":{"allow":["Read"]},"env":{"ANTHROPIC_API_KEY":"sk-ant-claude-rt"},"modelThinkingLevels":{"glm-5.4":{"effortLevel":"medium"}}}"#,
        )
        .unwrap();

        // Third-party API card: default model goes to env.ANTHROPIC_MODEL;
        // xhigh effort clears the env fallback; per-model effort merges into
        // modelSettings without clobbering existing entries.
        let third_party = ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            default_thinking_level: Some("xhigh".into()),
            model_thinking_levels: HashMap::from([
                ("glm-5.4".to_string(), "high".to_string()),
                ("glm-5.3".to_string(), "not-a-level".to_string()),
            ]),
            subagent_model: Some("claude-haiku-4-5".into()),
            subagent_thinking_level: Some("inherit".into()),
            auto_compact_trigger_tokens: Some(600_000),
            model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 200_000)]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = ClaudeProvider
            .apply_runtime_settings_only(&home, &third_party, &ctx)
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);

        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["permissions"]["allow"][0], "Read");
        assert_eq!(val["env"]["ANTHROPIC_MODEL"], "glm-5.4");
        assert!(val.get("model").is_none());
        assert!(
            val.get("effortLevel").is_none(),
            "default_thinking_level 不再写顶层 effortLevel"
        );
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        // Explicit per-model value wins over the default thinking level.
        assert_eq!(val["modelSettings"]["glm-5.4"]["effortLevel"], "high");
        // Invalid effort values must not create a modelSettings entry.
        assert!(val["modelSettings"].get("glm-5.3").is_none());
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        // Force defaults to enabled; `inherit` clears the effort env key.
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
        assert_eq!(val["autoCompactWindow"], 600_000);
        assert_eq!(
            val["modelSettings"]["glm-5.4"]["autoCompactWindow"],
            200_000
        );

        // Official OAuth card: default model goes to top-level `model`.
        let official = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4-5".into()),
            default_thinking_level: Some("max".into()),
            subagent_thinking_level: Some("low".into()),
            ..Default::default()
        };
        let ctx_official = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_only(&home, &official, &ctx_official)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["model"], "claude-sonnet-4-5");
        assert!(val["env"].get("ANTHROPIC_MODEL").is_none());
        // max is env-only and never lands in top-level effortLevel or
        // modelSettings; stale per-model effort entries are cleaned up.
        assert!(val.get("effortLevel").is_none());
        assert_eq!(val["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
        assert!(val.get("modelSettings").is_none());
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "low");
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());

        // Plain-ladder effort removes the env fallback; unset settings clear
        // both slots plus the compaction window.
        let cleared = ProfileRuntimeSettings::default();
        ClaudeProvider
            .apply_runtime_settings_only(&home, &cleared, &ctx_official)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        // default_model has no None-delete semantics: the last written model
        // stays (the auth channel owns the fallback on activation).
        assert_eq!(val["model"], "claude-sonnet-4-5");
        assert!(val.get("effortLevel").is_none());
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());
        assert!(val.get("autoCompactWindow").is_none());
    }

    #[test]
    fn claude_runtime_settings_cleanup_drops_stale_model_settings() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"modelSettings":{"glm-5.4":{"effortLevel":"high","autoCompactWindow":200000,"customVendorKey":"keep-me"},"glm-5.3":{"effortLevel":"low"}}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // Thinking level kept for glm-5.4 but its compact override was
        // dropped (follow global): only autoCompactWindow disappears;
        // glm-5.3 is gone from the snapshot entirely and gets fully
        // cleaned; the unknown vendor key inside glm-5.4 survives.
        let drop_compact = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([("glm-5.4".to_string(), "high".to_string())]),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_only(&home, &drop_compact, &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["modelSettings"]["glm-5.4"]["effortLevel"], "high");
        assert!(val["modelSettings"]["glm-5.4"]
            .get("autoCompactWindow")
            .is_none());
        assert_eq!(
            val["modelSettings"]["glm-5.4"]["customVendorKey"],
            "keep-me"
        );
        assert!(val["modelSettings"].get("glm-5.3").is_none());

        // Dropping the last managed per-model key (follow global) removes
        // effortLevel too, while unknown keys under modelSettings still win
        // over the empty-map removal.
        let drop_effort = ProfileRuntimeSettings::default();
        ClaudeProvider
            .apply_runtime_settings_only(&home, &drop_effort, &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val["modelSettings"]["glm-5.4"].get("effortLevel").is_none());
        assert_eq!(
            val["modelSettings"]["glm-5.4"]["customVendorKey"],
            "keep-me"
        );

        // An entry whose managed keys are all cleared collapses and an
        // emptied modelSettings map is removed entirely.
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"modelSettings":{"glm-5.4":{"autoCompactWindow":150000}}}"#,
        )
        .unwrap();
        ClaudeProvider
            .apply_runtime_settings_only(&home, &drop_effort, &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("modelSettings").is_none());
    }

    #[test]
    fn claude_runtime_settings_never_touches_credentials_or_claude_json() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"jwt-token-keep"}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#,
        )
        .unwrap();
        let creds_before = claude_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = claude_stamp(&home.join(".claude.json"));

        let settings = ProfileRuntimeSettings {
            default_model: Some("claude-sonnet-4-5".into()),
            default_thinking_level: Some("high".into()),
            subagent_model: Some("claude-haiku-4-5".into()),
            auto_compact_trigger_tokens: Some(400_000),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();

        // AT2 red line: byte- and mtime-identical credential files.
        assert_eq!(
            creds_before,
            claude_stamp(&claude_dir.join(".credentials.json"))
        );
        assert_eq!(claude_json_before, claude_stamp(&home.join(".claude.json")));

        // Fresh home: no credential files must be created by the config channel.
        let fresh = tempdir().unwrap();
        ClaudeProvider
            .apply_runtime_settings_only(fresh.path(), &settings, &ctx)
            .unwrap();
        assert!(!fresh
            .path()
            .join(".claude")
            .join(".credentials.json")
            .exists());
        assert!(!fresh.path().join(".claude.json").exists());
        assert!(fresh.path().join(".claude").join("settings.json").exists());
        // Values below Claude's 100000 floor are ignored (API layer rejects).
        let tiny = ProfileRuntimeSettings {
            auto_compact_trigger_tokens: Some(50_000),
            model_compact_overrides: HashMap::from([("glm-5.4".to_string(), 10_000)]),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_only(&home, &tiny, &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("autoCompactWindow").is_none());
        assert!(val["modelSettings"]["glm-5.4"]
            .get("autoCompactWindow")
            .is_none());
    }

    #[test]
    fn claude_runtime_settings_isolated_dir_targets_instance_root() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-claude-rt");
        fs::create_dir_all(&inst_dir).unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_to_isolated_dir(
                &inst_dir,
                &ProfileRuntimeSettings {
                    default_model: Some("claude-sonnet-4-5".into()),
                    default_thinking_level: Some("medium".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(inst_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("effortLevel").is_none());
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert_eq!(
            val["modelSettings"]["claude-sonnet-4-5"]["effortLevel"],
            "medium"
        );
        assert!(!inst_dir.join(".credentials.json").exists());
        assert!(!inst_dir.join(".claude.json").exists());
    }

    #[test]
    fn claude_runtime_settings_per_model_max_effort_is_ignored_and_stale_key_cleaned() {
        // D3 claude: per-model "max" is never persisted into modelSettings
        // (max only locks every model via env.CLAUDE_CODE_EFFORT_LEVEL), and
        // stale effort keys written by older builds are cleaned up.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"modelSettings":{"glm-5.4":{"effortLevel":"high"},"GLM-5.3":{"effortLevel":"max"}}}"#,
        )
        .unwrap();
        let settings = ProfileRuntimeSettings {
            model_thinking_levels: HashMap::from([
                ("glm-5.4".to_string(), "max".to_string()),
                ("GLM-5.3".to_string(), "MAX".to_string()),
                ("glm-keep".to_string(), "not-a-level".to_string()),
                ("glm-valid".to_string(), "HIGH".to_string()),
            ]),
            ..Default::default()
        };
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        ClaudeProvider
            .apply_runtime_settings_only(&home, &settings, &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        // No modelSettings entry keeps "max"; stale keys collapse away.
        assert!(val["modelSettings"].get("glm-5.4").is_none());
        assert!(val["modelSettings"].get("GLM-5.3").is_none());
        assert!(val["modelSettings"].get("glm-keep").is_none());
        assert!(!val.to_string().contains("\"max\""));
        // Only the valid plain ladder value is written, lowercased.
        assert_eq!(val["modelSettings"]["glm-valid"]["effortLevel"], "high");
        assert!(val.get("effortLevel").is_none());
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
    }

    #[test]
    fn claude_effort_ladder_constants_match_d3_contract() {
        assert_eq!(
            CLAUDE_EFFORT_LEVELS.to_vec(),
            vec!["low", "medium", "high", "xhigh"]
        );
        assert!(!CLAUDE_EFFORT_LEVELS
            .iter()
            .any(|level| level.eq_ignore_ascii_case("max")));
        assert_eq!(
            CLAUDE_GLOBAL_EFFORT_LEVELS.to_vec(),
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert!(!CLAUDE_SUBAGENT_EFFORT_LEVELS
            .iter()
            .any(|level| level.eq_ignore_ascii_case("inherit")));
        assert!(CLAUDE_SUBAGENT_EFFORT_LEVELS.contains(&"max"));
    }

    #[test]
    fn claude_runtime_settings_default_thinking_uses_default_model_key_and_cleans_legacy_keys() {
        // D3 claude: default thinking is written to
        // modelSettings.<default model>.effortLevel, never to top-level
        // effortLevel; the default-model entry is exempt from cleanup.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"effortLevel":"low","env":{"CLAUDE_CODE_EFFORT_LEVEL":"low","KEEP_ME":"yes"},"modelSettings":{"default-model":{"effortLevel":"high","customVendorKey":"keep-me"},"stale-model":{"effortLevel":"low"}}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        let touched = ClaudeProvider
            .apply_runtime_settings_only(
                &home,
                &ProfileRuntimeSettings {
                    default_model: Some("default-model".into()),
                    default_thinking_level: Some("medium".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("effortLevel").is_none());
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert_eq!(val["env"]["KEEP_ME"], "yes");
        // Written by default_thinking_level and kept by cleanup even though
        // model_thinking_levels has no entry for this model.
        assert_eq!(
            val["modelSettings"]["default-model"]["effortLevel"],
            "medium"
        );
        assert_eq!(
            val["modelSettings"]["default-model"]["customVendorKey"],
            "keep-me"
        );
        // Models absent from the snapshot lose stale effort keys.
        assert!(val["modelSettings"].get("stale-model").is_none());

        // An explicit per-model value wins over the default thinking level.
        ClaudeProvider
            .apply_runtime_settings_only(
                &home,
                &ProfileRuntimeSettings {
                    default_model: Some("default-model".into()),
                    default_thinking_level: Some("medium".into()),
                    model_thinking_levels: HashMap::from([(
                        "default-model".to_string(),
                        "xhigh".to_string(),
                    )]),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            val["modelSettings"]["default-model"]["effortLevel"],
            "xhigh"
        );

        // None clears the legacy top-level/env keys and the default-model
        // effort key (unknown vendor keys survive).
        ClaudeProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("effortLevel").is_none());
        assert!(val["env"].get("CLAUDE_CODE_EFFORT_LEVEL").is_none());
        assert!(val["modelSettings"]["default-model"]
            .get("effortLevel")
            .is_none());
        assert_eq!(
            val["modelSettings"]["default-model"]["customVendorKey"],
            "keep-me"
        );
    }

    #[test]
    fn claude_runtime_settings_default_thinking_max_is_env_only_and_clears_model_settings() {
        // D3 claude: max may only be expressed through
        // env.CLAUDE_CODE_EFFORT_LEVEL (it locks every model); top-level
        // effortLevel and per-model effort keys must not persist it.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"effortLevel":"high","env":{"CLAUDE_CODE_EFFORT_LEVEL":"high","KEEP_ME":"yes"},"modelSettings":{"default-model":{"effortLevel":"high","customVendorKey":"keep-me"},"other-model":{"effortLevel":"low"}}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let touched = ClaudeProvider
            .apply_runtime_settings_only(
                &home,
                &ProfileRuntimeSettings {
                    default_model: Some("default-model".into()),
                    default_thinking_level: Some("max".into()),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(val.get("effortLevel").is_none());
        assert_eq!(val["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
        assert_eq!(val["env"]["KEEP_ME"], "yes");
        assert!(val["modelSettings"]["default-model"]
            .get("effortLevel")
            .is_none());
        assert!(val["modelSettings"].get("other-model").is_none());
        assert!(!val["modelSettings"].to_string().contains("max"));
        assert_eq!(
            val["modelSettings"]["default-model"]["customVendorKey"],
            "keep-me"
        );
    }

    #[test]
    fn claude_runtime_settings_subagent_model_force_defaults_on_and_can_be_disabled() {
        // D3 claude: the "include built-in subagents" switch defaults to on
        // and writes CLAUDE_CODE_SUBAGENT_MODEL_FORCE=1 next to the model;
        // Some(false) removes only the force flag, None removes both keys.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"CLAUDE_CODE_SUBAGENT_MODEL":"stale","CLAUDE_CODE_SUBAGENT_MODEL_FORCE":"0","CLAUDE_CODE_SUBAGENT_EFFORT":"low","KEEP_ME":"yes"}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let apply = |settings: ProfileRuntimeSettings| {
            let touched = ClaudeProvider
                .apply_runtime_settings_only(&home, &settings, &ctx)
                .unwrap();
            assert_eq!(touched, vec![claude_dir.join("settings.json")]);
            serde_json::from_str::<Value>(
                &fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
            )
            .unwrap()
        };

        // subagentModelForce unset -> effective true (default on).
        let val = apply(ProfileRuntimeSettings {
            subagent_model: Some("claude-haiku-4-5".into()),
            subagent_thinking_level: Some("low".into()),
            ..Default::default()
        });
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "low");
        assert_eq!(val["env"]["KEEP_ME"], "yes");

        // Explicit false -> built-in subagents follow the main session model.
        let val = apply(ProfileRuntimeSettings {
            subagent_model: Some("claude-sonnet-4-5".into()),
            subagent_model_force: Some(false),
            subagent_thinking_level: Some("low".into()),
            ..Default::default()
        });
        assert_eq!(
            val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"],
            "claude-sonnet-4-5"
        );
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());

        // Explicit true -> force flag comes back.
        let val = apply(ProfileRuntimeSettings {
            subagent_model: Some("claude-opus-4-5".into()),
            subagent_model_force: Some(true),
            ..Default::default()
        });
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-opus-4-5");
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");

        // No subagent model -> both env keys are removed.
        let val = apply(ProfileRuntimeSettings::default());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_MODEL_FORCE").is_none());
        assert_eq!(val["env"]["KEEP_ME"], "yes");
    }

    #[test]
    fn claude_runtime_settings_subagent_effort_inherit_clears_env_and_max_writes_env() {
        // D3 claude: `inherit`/None clear env.CLAUDE_CODE_SUBAGENT_EFFORT;
        // max is a legal subagent effort and is written to env.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"CLAUDE_CODE_SUBAGENT_EFFORT":"low","KEEP_ME":"yes"}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: true,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        let apply = |settings: ProfileRuntimeSettings| {
            let touched = ClaudeProvider
                .apply_runtime_settings_only(&home, &settings, &ctx)
                .unwrap();
            assert_eq!(touched, vec![claude_dir.join("settings.json")]);
            serde_json::from_str::<Value>(
                &fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
            )
            .unwrap()
        };

        let val = apply(ProfileRuntimeSettings {
            subagent_thinking_level: Some("inherit".into()),
            ..Default::default()
        });
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
        assert_eq!(val["env"]["KEEP_ME"], "yes");

        let val = apply(ProfileRuntimeSettings {
            subagent_thinking_level: Some("max".into()),
            ..Default::default()
        });
        assert_eq!(val["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "max");

        let val = apply(ProfileRuntimeSettings {
            subagent_thinking_level: Some("INHERIT".into()),
            ..Default::default()
        });
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());

        let val = apply(ProfileRuntimeSettings {
            subagent_thinking_level: None,
            ..Default::default()
        });
        assert!(val["env"].get("CLAUDE_CODE_SUBAGENT_EFFORT").is_none());
        assert_eq!(val["env"]["KEEP_ME"], "yes");
    }

    #[test]
    fn claude_runtime_settings_auto_compact_toggle_writes_top_level_bool_and_clears_legacy_env() {
        // D3 claude: the master switch is top-level `autoCompactEnabled`
        // (bool). The legacy env.DISABLE_AUTO_COMPACT flag is always cleared;
        // None leaves a user-provided top-level value untouched.
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{"autoCompactEnabled":true,"env":{"DISABLE_AUTO_COMPACT":"1","CUSTOM_KEEP":"yes"},"permissions":{"allow":["Read"]}}"#,
        )
        .unwrap();
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };

        // Some(false): top-level bool lands, legacy env flag is removed,
        // neighbours survive.
        let touched = ClaudeProvider
            .apply_runtime_settings_only(
                &home,
                &ProfileRuntimeSettings {
                    auto_compact_enabled: Some(false),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        assert_eq!(touched, vec![claude_dir.join("settings.json")]);
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["autoCompactEnabled"], false);
        assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
        assert_eq!(val["env"]["CUSTOM_KEEP"], "yes");
        assert_eq!(val["permissions"]["allow"][0], "Read");

        // None: the panel did not express a preference — the existing
        // top-level value stays put, only the legacy env flag is cleared.
        ClaudeProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["autoCompactEnabled"], false);
        assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());

        // Some(true): flips the same top-level bool back on.
        ClaudeProvider
            .apply_runtime_settings_only(
                &home,
                &ProfileRuntimeSettings {
                    auto_compact_enabled: Some(true),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(val["autoCompactEnabled"], true);
        assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
        assert_eq!(val["env"]["CUSTOM_KEEP"], "yes");

        // Fresh home: the toggle only creates settings.json — credential
        // files (.credentials.json / .claude.json) are never created.
        let fresh = tempdir().unwrap();
        ClaudeProvider
            .apply_runtime_settings_only(
                fresh.path(),
                &ProfileRuntimeSettings {
                    auto_compact_enabled: Some(false),
                    ..Default::default()
                },
                &ctx,
            )
            .unwrap();
        assert!(!fresh.path().join(".claude/.credentials.json").exists());
        assert!(!fresh.path().join(".claude.json").exists());
        let val: Value = serde_json::from_str(
            &fs::read_to_string(fresh.path().join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(val["autoCompactEnabled"], false);
        assert!(val["env"].get("DISABLE_AUTO_COMPACT").is_none());
    }

    /// I-094 / D-017 S3：隔离目录 `.claude.json` 绝不能携带宿主身份指纹
    /// （userID / anonymousId / cachedGrowthBookFeatures），oauthAccount 用卡片
    /// 自己的 snippet 覆盖。
    #[test]
    fn claude_isolated_claude_json_strips_host_identity_fingerprints() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"userID":"host-user-123","anonymousId":"anon-456","cachedGrowthBookFeatures":{"flag":true},"oauthAccount":{"emailAddress":"host@example.com"},"hasCompletedOnboarding":true,"theme":"dark","projects":{}}
"#,
        )
        .unwrap();

        let snippet = json!({"oauthAccount": {"emailAddress": "sub@example.com"}});
        let payload = SecretPayload {
            files: HashMap::from([(
                OAUTH_ACCOUNT_KEY.to_string(),
                serde_json::to_string(&snippet).unwrap(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let isolated: Value =
            serde_json::from_str(&fs::read_to_string(inst_dir.join(".claude.json")).unwrap())
                .unwrap();
        assert!(
            isolated.get("userID").is_none(),
            "宿主 userID 绝不能进入副号隔离目录"
        );
        assert!(isolated.get("anonymousId").is_none());
        assert!(isolated.get("cachedGrowthBookFeatures").is_none());
        assert_eq!(
            isolated["oauthAccount"]["emailAddress"],
            "sub@example.com",
            "oauthAccount 必须是卡片自己的 snippet，不是宿主的"
        );
        // 非身份偏好保留。
        assert_eq!(isolated["theme"], "dark");
        assert_eq!(isolated["hasCompletedOnboarding"], true);
    }

    /// D-017 S3：零拷贝卡 prepare_isolated_dir 只回目录环境、绝不拷凭据进
    /// instances/，并确保固定账号目录骨架。
    #[test]
    fn claude_zero_copy_prepare_returns_account_dir_env_without_copying_secrets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"secret-access"}}"#,
        )
        .unwrap();
        let account_dir = tmp.path().join("accounts").join("claude-sub");

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        let env = ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        assert_eq!(
            env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(account_dir.to_str().unwrap()),
        );
        assert_eq!(env.get("CLAUDE_SHIM_BYPASS").map(String::as_str), Some("1"));
        assert_eq!(
            env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW").map(String::as_str),
            Some("1")
        );
        assert!(account_dir.is_dir(), "固定账号目录骨架必须已确保");
        // 零拷贝红线：instances/ 内绝不能有任何凭据文件。
        assert!(!inst_dir.join(".credentials.json").exists());
        assert!(!inst_dir.join(".claude.json").exists());
    }

    /// D-017 S3：check_payload 只读检查账号目录 `.credentials.json` 登录态
    /// （零网络）；缺失时给出「待原生 CLI 登录」引导。
    #[test]
    fn claude_zero_copy_check_reads_account_dir_credentials_readonly() {
        let tmp = tempdir().unwrap();
        let account_dir = tmp.path().join("claude-sub");
        fs::create_dir_all(&account_dir).unwrap();
        let payload_with = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };

        // 未登录：明确待登录引导。
        let pending = ClaudeProvider.check_payload(&payload_with());
        assert!(!pending.ok);
        assert!(
            pending.message.contains("待原生 CLI 登录"),
            "{}",
            pending.message
        );

        // 已登录：valid + 账号目录详情。
        fs::write(
            account_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
        )
        .unwrap();
        let ok = ClaudeProvider.check_payload(&payload_with());
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(account_dir.to_str().unwrap())
        );
    }
    /// S3 返工项 1：面板创建的 `<data_dir>/accounts/<agent>/account-*` 层级
    /// 必须反推出真实 data_dir —— CLI 自定义 `--data-dir` 时热更清单依然生效
    /// （此测试不依赖 AGENT_PANEL_DATA_DIR 环境，路径形状即权威）。
    #[test]
    fn claude_zero_copy_prepare_reads_hot_manifest_from_panel_account_dir_layout() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("custom-data");
        let account_dir = data.join("accounts").join("claude").join("account-abcd1234");
        // 热更清单：新增 shared 条目（内置默认不含）。
        let mut m = crate::account_dirs::builtin_manifest(AgentKind::Claude).unwrap();
        m.shared.push("custom-hot-dir".to_string());
        crate::account_dirs::save_manifest(&data, AgentKind::Claude, &m).unwrap();
        // 宿主侧存在该条目目录：仅热更清单命中才会软链共享。
        fs::create_dir_all(home.join(".claude").join("custom-hot-dir")).unwrap();

        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();
        let linked = account_dir.join("custom-hot-dir");
        assert!(
            linked.symlink_metadata().is_ok(),
            "自定义 data_dir 的热更清单必须生效（custom-hot-dir 应被软链共享）"
        );
    }

    /// S3 返工项 2：宿主默认哨兵卡 check_payload_with_home 沿面板 user_home
    /// 只读检查宿主目录活凭据（绝不猜进程 HOME）；已登录 → valid，未登录 →
    /// 「待原生 CLI 登录」引导。
    #[test]
    fn claude_check_with_home_resolves_host_default_sentinel() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let sentinel_payload = || SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                crate::account_dirs::HOST_DEFAULT_DIR_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };

        let pending = ClaudeProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(!pending.ok);
        assert!(
            pending.message.contains("待原生 CLI 登录"),
            "{}",
            pending.message
        );

        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
        )
        .unwrap();
        let ok = ClaudeProvider.check_payload_with_home(&sentinel_payload(), &home);
        assert!(ok.ok);
        assert_eq!(ok.status, "valid");
        assert_eq!(
            ok.details.get("accountDir").map(String::as_str),
            Some(home.join(".claude").to_str().unwrap())
        );
    }

    /// S3 返工项 3：无 OAUTH_ACCOUNT_KEY snippet（如 API 卡）的隔离目录同样
    /// 必须净化宿主 `.claude.json` 模板 —— strip=true 连 oauthAccount 一并剥离，
    /// 保留 theme/projects 等非身份偏好；宿主无模板时不造文件。
    #[test]
    fn claude_legacy_prepare_strips_host_identity_even_without_oauth_snippet() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"userID":"host-user-123","anonymousId":"anon-456","cachedGrowthBookFeatures":{"flag":true},"oauthAccount":{"emailAddress":"host@example.com"},"hasCompletedOnboarding":true,"theme":"dark","projects":{"/work":{"allowedTools":["Bash"]}}}"#,
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-ant-test-fixture".into()),
            ..Default::default()
        };
        let inst_dir = tmp.path().join("inst");
        ClaudeProvider
            .prepare_isolated_dir(&inst_dir, &home, &payload)
            .unwrap();

        let isolated: Value =
            serde_json::from_str(&fs::read_to_string(inst_dir.join(".claude.json")).unwrap())
                .unwrap();
        assert!(isolated.get("userID").is_none(), "userID 必须被剥离");
        assert!(isolated.get("anonymousId").is_none());
        assert!(isolated.get("cachedGrowthBookFeatures").is_none());
        assert!(
            isolated.get("oauthAccount").is_none(),
            "无 snippet 时连宿主 oauthAccount 也必须剥离"
        );
        // 非身份偏好保留。
        assert_eq!(isolated["theme"], "dark");
        assert_eq!(isolated["hasCompletedOnboarding"], true);
        assert_eq!(
            isolated["projects"]["/work"]["allowedTools"][0],
            "Bash"
        );

        // 宿主无模板：不造文件（对齐既有 API 卡行为）。
        let fresh_home = tmp.path().join("home2");
        fs::create_dir_all(&fresh_home).unwrap();
        let inst2 = tmp.path().join("inst2");
        ClaudeProvider
            .prepare_isolated_dir(&inst2, &fresh_home, &payload)
            .unwrap();
        assert!(!inst2.join(".claude.json").exists());
    }

    /// D-021：`apply_to_dir` 只在目标目录内写 `settings.json`（及可选
    /// `.credentials.json`），绝不触碰 `user_home/.claude.json` 或宿主
    /// `~/.claude/`；共享 API 副本目录（S2 接线）与宿主默认通道共用本核心。
    #[test]
    fn claude_apply_to_dir_targets_dir_and_never_touches_host() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_claude = home.join(".claude");
        fs::create_dir_all(&host_claude).unwrap();
        fs::write(host_claude.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(host_claude.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        let host_creds_before = claude_stamp(&host_claude.join(".credentials.json"));
        let host_settings_before = claude_stamp(&host_claude.join("settings.json"));
        let claude_json_before = claude_stamp(&home.join(".claude.json"));

        let api_shared = tmp.path().join("data/accounts/claude/api-shared");
        let mut payload = SecretPayload {
            api_key: Some("test-key-073".into()),
            ..Default::default()
        };
        payload.files.insert(
            CREDENTIALS_KEY.to_string(),
            encode_snapshot_bytes(b"{\"api-account\":true}"),
        );
        let touched = ClaudeProvider.apply_to_dir(&api_shared, &payload).unwrap();

        assert!(touched.contains(&api_shared.join("settings.json")));
        assert!(touched.contains(&api_shared.join(".credentials.json")));
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(api_shared.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "test-key-073");
        assert_eq!(
            fs::read_to_string(api_shared.join(".credentials.json")).unwrap(),
            "{\"api-account\":true}"
        );
        // 宿主 `~/.claude/` 与 `~/.claude.json` 字节 + mtime 100% 零改动。
        assert_eq!(
            claude_stamp(&host_claude.join(".credentials.json")),
            host_creds_before
        );
        assert_eq!(
            claude_stamp(&host_claude.join("settings.json")),
            host_settings_before
        );
        assert_eq!(claude_stamp(&home.join(".claude.json")), claude_json_before);
    }

    fn claude_collect_symlinks_claude(root: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                out.push(path);
            } else if meta.is_dir() {
                claude_collect_symlinks_claude(&path, out);
            }
        }
    }

    /// Stage-094 (S4a)：API 卡 `full_copy=true` vs `full_copy=false` 对比 ——
    /// 会话数据建空、配置实体复制、凭据绝不复制、旧软链安全摘除，旧路浅软链零退化。
    #[test]
    fn claude_full_copy_api_card_materializes_config_and_empties_session_data() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_claude = home.join(".claude");
        fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
        fs::create_dir_all(host_claude.join("todos")).unwrap();
        fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
        fs::create_dir_all(host_claude.join("sessions")).unwrap();
        fs::create_dir_all(host_claude.join("session-env")).unwrap();
        fs::create_dir_all(host_claude.join("file-history")).unwrap();
        fs::create_dir_all(host_claude.join("skills").join("skill-a")).unwrap();
        fs::create_dir_all(host_claude.join("agents")).unwrap();
        fs::create_dir_all(host_claude.join("plugins").join("plug-a")).unwrap();
        fs::write(host_claude.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
        fs::write(host_claude.join("todos").join("t1.json"), "{}").unwrap();
        fs::write(host_claude.join("shell-snapshots").join("snap.sh"), "#!/bin/sh\n").unwrap();
        fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
        fs::write(host_claude.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
        fs::write(
            host_claude.join("skills").join("skill-a").join("SKILL.md"),
            "skill-body\n",
        )
        .unwrap();
        fs::write(host_claude.join("agents").join("agent-a.md"), "agent-body\n").unwrap();
        fs::write(
            host_claude.join("plugins").join("plug-a").join("plugin.json"),
            "{\"plugin\":1}",
        )
        .unwrap();
        fs::write(
            host_claude.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(host_claude.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"userID":"host-id","theme":"dark","hasCompletedOnboarding":false}"#,
        )
        .unwrap();

        let payload = SecretPayload {
            api_key: Some("sk-ant-test-123".into()),
            ..Default::default()
        };

        // 旧路（full_copy=false）：原有浅软链行为。
        let inst_shallow = tmp.path().join("inst-shallow");
        let shallow_env = ClaudeProvider
            .prepare_isolated_dir_with_options(
                &inst_shallow,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: false },
            )
            .unwrap();
        assert_eq!(
            shallow_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(inst_shallow.to_string_lossy().as_ref())
        );
        #[cfg(unix)]
        for item in ["projects", "todos", "shell-snapshots", "sessions"] {
            assert!(
                fs::symlink_metadata(inst_shallow.join(item))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{item} must stay a symlink on the legacy path"
            );
        }

        // 新路（full_copy=true），并预置旧软链模拟升级。
        let inst_full = tmp.path().join("inst-full");
        fs::create_dir_all(&inst_full).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(host_claude.join("projects"), inst_full.join("projects"))
                .unwrap();
            std::os::unix::fs::symlink(host_claude.join("CLAUDE.md"), inst_full.join("CLAUDE.md"))
                .unwrap();
        }
        let full_env = ClaudeProvider
            .prepare_isolated_dir_with_options(
                &inst_full,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: true },
            )
            .unwrap();
        assert_eq!(
            full_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(inst_full.to_string_lossy().as_ref())
        );
        assert_eq!(
            full_env.get("CLAUDE_CODE_DISABLE_AGENT_VIEW").map(String::as_str),
            Some("1")
        );
        assert_eq!(
            full_env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-ant-test-123")
        );

        // 会话数据：空真实目录 / 空真实文件。
        for item in [
            "projects",
            "todos",
            "shell-snapshots",
            "sessions",
            "session-env",
            "file-history",
        ] {
            let path = inst_full.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be a real dir");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = inst_full.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        // 配置类：真实副本。
        let claude_md = inst_full.join("CLAUDE.md");
        assert!(!fs::symlink_metadata(&claude_md).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&claude_md).unwrap(), "# host rules\n");
        assert_eq!(
            fs::read_to_string(
                inst_full.join("skills").join("skill-a").join("SKILL.md")
            )
            .unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(inst_full.join("agents").join("agent-a.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(
                inst_full.join("plugins").join("plug-a").join("plugin.json")
            )
            .unwrap(),
            "{\"plugin\":1}"
        );

        // 真实 .claude.json / settings.json；宿主凭据绝不复制。
        let claude_json: Value = serde_json::from_str(
            &fs::read_to_string(inst_full.join(".claude.json")).unwrap(),
        )
        .unwrap();
        assert!(claude_json.get("userID").is_none());
        assert_eq!(claude_json["theme"], "dark");
        // 无 OAUTH_ACCOUNT_KEY snippet：宿主模板的其余偏好原样保留（净化仅剥离身份指纹）。
        assert_eq!(claude_json["hasCompletedOnboarding"], false);
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(inst_full.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-test-123");
        assert!(!inst_full.join(".credentials.json").exists());

        // 副本树零指向宿主 `.claude` 的软链；宿主数据原样。
        #[cfg(unix)]
        {
            let mut links = Vec::new();
            claude_collect_symlinks_claude(&inst_full, &mut links);
            let host_canonical = fs::canonicalize(&host_claude).unwrap();
            for link in &links {
                let target = fs::read_link(link).unwrap();
                let resolved = if target.is_absolute() {
                    target
                } else {
                    link.parent().unwrap().join(target)
                };
                let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
                assert!(
                    !canonical.starts_with(&host_canonical),
                    "symlink {} must not point into host .claude",
                    link.display()
                );
            }
        }
        assert_eq!(
            fs::read_to_string(host_claude.join(".credentials.json")).unwrap(),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_claude.join("projects").join("p1").join("s1.jsonl")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            fs::read_to_string(host_claude.join("history.jsonl")).unwrap(),
            "host-history\n"
        );
        assert_eq!(
            fs::read_to_string(host_claude.join("CLAUDE.md")).unwrap(),
            "# host rules\n"
        );
    }

    /// Stage-094 (S4a)：零拷贝账号卡 full_copy 走
    /// `account_dirs::ensure_account_dir_full_copy_skeleton` —— 配置实体复制、
    /// 会话数据建空、核心凭据只摘软链、settings 种子剥离第三方 env。
    #[test]
    fn claude_full_copy_zero_copy_account_card_materializes_skeleton() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_claude = home.join(".claude");
        fs::create_dir_all(host_claude.join("projects").join("p1")).unwrap();
        fs::create_dir_all(host_claude.join("sessions")).unwrap();
        fs::create_dir_all(host_claude.join("session-env")).unwrap();
        fs::create_dir_all(host_claude.join("file-history")).unwrap();
        fs::create_dir_all(host_claude.join("todos")).unwrap();
        fs::create_dir_all(host_claude.join("shell-snapshots")).unwrap();
        fs::create_dir_all(host_claude.join("skills")).unwrap();
        fs::create_dir_all(host_claude.join("agents")).unwrap();
        fs::create_dir_all(host_claude.join("plugins")).unwrap();
        fs::write(host_claude.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
        fs::write(host_claude.join("sessions").join("123.json"), "{}").unwrap();
        fs::write(host_claude.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_claude.join("CLAUDE.md"), "# host rules\n").unwrap();
        fs::write(host_claude.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_claude.join("agents").join("a.md"), "agent-body\n").unwrap();
        fs::write(host_claude.join("plugins").join("p.json"), "{}").unwrap();
        fs::write(
            host_claude.join("settings.json"),
            r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"https://third-party.example","KEEP":"yes"}}"#,
        )
        .unwrap();
        fs::write(
            host_claude.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
        )
        .unwrap();

        let data_dir = tmp.path().join("data");
        let account_dir = data_dir.join("accounts").join("claude").join("account-abcd1234");
        let payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::account_dirs::ACCOUNT_DIR_ENV.to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let inst = tmp.path().join("inst-account");
        let env = ClaudeProvider
            .prepare_isolated_dir_with_options(
                &inst,
                &home,
                &payload,
                IsolatedDirOptions { full_copy: true },
            )
            .unwrap();

        assert_eq!(
            env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(account_dir.to_string_lossy().as_ref())
        );
        assert_eq!(env.get("CLAUDE_SHIM_BYPASS").map(String::as_str), Some("1"));
        // 会话数据建空。
        for item in [
            "projects",
            "sessions",
            "session-env",
            "file-history",
            "todos",
            "shell-snapshots",
        ] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);
        // 配置实体复制。
        assert_eq!(
            fs::read_to_string(account_dir.join("CLAUDE.md")).unwrap(),
            "# host rules\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("a.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("plugins").join("p.json")).unwrap(),
            "{}"
        );
        // 核心凭据绝不复制/软链。
        assert!(fs::symlink_metadata(account_dir.join(".credentials.json")).is_err());
        assert!(fs::symlink_metadata(account_dir.join(".claude.json")).is_err());
        // settings 种子：真实文件，第三方 env 剥离，其余偏好保留。
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(account_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["theme"], "dark");
        assert!(settings["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(settings["env"]["KEEP"], "yes");
        // 副本顶层零指向宿主 `.claude` 的软链；宿主凭据原样。
        #[cfg(unix)]
        {
            let mut links = Vec::new();
            claude_collect_symlinks_claude(&account_dir, &mut links);
            let host_canonical = fs::canonicalize(&host_claude).unwrap();
            for link in &links {
                let target = fs::read_link(link).unwrap();
                let resolved = if target.is_absolute() {
                    target
                } else {
                    link.parent().unwrap().join(target)
                };
                let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
                assert!(
                    !canonical.starts_with(&host_canonical),
                    "symlink {} must not point into host .claude",
                    link.display()
                );
            }
        }
        assert_eq!(
            fs::read_to_string(host_claude.join(".credentials.json")).unwrap(),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_claude.join("history.jsonl")).unwrap(),
            "host-history\n"
        );
    }

    #[test]
    fn claude_settings_json_mode_0600_and_corrupt_existing_rejected_without_overwrite() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let payload = SecretPayload {
            api_key: Some("sk-ant-mode-6000".into()),
            base_url: Some("https://relay.example.com".into()),
            model: Some("claude-opus-4".into()),
            ..Default::default()
        };
        ClaudeProvider.apply_to_default(&home, &payload).unwrap();
        let settings_path = home.join(".claude/settings.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Corrupt non-empty existing JSON: Err and byte-identical file.
        fs::write(&settings_path, "{not json").unwrap();
        let corrupt_before = fs::read(&settings_path).unwrap();
        assert!(ClaudeProvider.apply_to_default(&home, &payload).is_err());
        assert_eq!(fs::read(&settings_path).unwrap(), corrupt_before);
        let ctx = RuntimeApplyContext {
            is_third_party_api: false,
            provider_id: None,
            model_windows: HashMap::new(),
            ..Default::default()
        };
        assert!(ClaudeProvider
            .apply_runtime_settings_only(&home, &ProfileRuntimeSettings::default(), &ctx)
            .is_err());
        assert_eq!(fs::read(&settings_path).unwrap(), corrupt_before);

        // Purely-whitespace existing file initializes safely.
        fs::write(&settings_path, "  \n\t ").unwrap();
        ClaudeProvider.apply_to_default(&home, &payload).unwrap();
        let updated: Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(updated["env"]["ANTHROPIC_API_KEY"], "sk-ant-mode-6000");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
