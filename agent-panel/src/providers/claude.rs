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
/// D-104 (C931)：共享 API 副本新布局 `<data_dir>/<agent>-accounts/account-api`
/// （basename 同为 `account-*`）同样可反推（父级即 data_dir）。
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
    // D-104 新布局：`<data_dir>/<agent>-accounts/account-api` → 父父级即 data_dir。
    let is_d104_layout = path_tail_name(account_dir).is_some_and(|n| n.starts_with("account-"))
        && agent_dir.is_some_and(|p| {
            path_tail_name(p) == Some(format!("{}-accounts", agent.as_str()).as_str())
        });
    if is_d104_layout {
        if let Some(data_dir) = accounts_dir {
            return data_dir.to_path_buf();
        }
    }
    effective_account_data_dir(user_home)
}

/// 阶段 137 S2（C597 #5）：API 卡隔离实例目录的面板真实 `data_dir`。
/// 实例目录恒为 `<data_dir>/instances/<name>`，据此反推父级即真实
/// `data_dir`（绝不从 `user_home` 推算——`user_home` 仅作无面板布局时的
/// 清单兜底，与零拷贝账号卡既有推导同源）。
pub(crate) fn data_dir_for_instance_dir(instance_dir: &Path, user_home: &Path) -> PathBuf {
    let parent = instance_dir.parent();
    if parent.is_some_and(|p| path_tail_name(p) == Some("instances")) {
        if let Some(data_dir) = parent.and_then(Path::parent) {
            return data_dir.to_path_buf();
        }
    }
    effective_account_data_dir(user_home)
}

/// 阶段 137 S2：判定 payload 是否 API Key 卡形态（快照补齐共享软链仅对
/// API 卡隔离目录生效；零拷贝绑定卡与 OAuth 快照卡保持原布局）。
pub(crate) fn payload_looks_like_api_key(payload: &SecretPayload) -> bool {
    payload
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
        || payload
            .extra_env
            .get("ANTHROPIC_API_KEY")
            .or_else(|| payload.extra_env.get("ANTHROPIC_AUTH_TOKEN"))
            .or_else(|| payload.extra_env.get("OPENAI_API_KEY"))
            .is_some_and(|key| !key.trim().is_empty())
        || payload.files.values().any(|raw| {
            // 快照文件里直接携带 API Key（auth.json 顶层 OPENAI_API_KEY /
            // token 字符串）的 ApiKey 卡同样计入；OAuth 凭据结构
            // （tokens 对象 / claudeAiOauth 对象）不命中。
            decode_snapshot_bytes(raw)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|val| {
                    ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "token"]
                        .iter()
                        .any(|key| {
                            val.get(*key)
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.trim().is_empty())
                        })
                })
        })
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

    pub(crate) fn collect_claude_env_pairs(payload: &SecretPayload) -> Vec<(String, String)> {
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
        if payload.provider_options.get("claudeDisableTelemetry").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
            pairs.push(("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_string(), "1".to_string()));
        }
        if payload.provider_options.get("presetId").is_some_and(|v| v.trim().eq_ignore_ascii_case("commandcode")) { let fb = "deepseek/deepseek-v4.1-flash"; for k in ["ANTHROPIC_MODEL","ANTHROPIC_DEFAULT_OPUS_MODEL","ANTHROPIC_DEFAULT_SONNET_MODEL","ANTHROPIC_DEFAULT_HAIKU_MODEL","ANTHROPIC_DEFAULT_FABLE_MODEL","ANTHROPIC_SMALL_FAST_MODEL","CLAUDE_CODE_SUBAGENT_MODEL","ANTHROPIC_DEFAULT_OPUS_MODEL_NAME","ANTHROPIC_DEFAULT_SONNET_MODEL_NAME","ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME","ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"] { if let Some((_, v)) = pairs.iter_mut().find(|(pk, _)| pk == k) { let l = v.trim().to_ascii_lowercase(); if l.is_empty() || l.starts_with("claude-") || l.starts_with("anthropic/claude-") { *v = fb.into(); } } else { pairs.push((k.into(), fb.into())); } } }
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

    /// I-299：key 经 `ANTHROPIC_API_KEY` 走时的有效 key 值（`extra_env`
    /// 显式设置优先，其次 payload.api_key 的非 auth-token 模式）。
    fn effective_anthropic_api_key(payload: &SecretPayload) -> Option<String> {
        if let Some(v) = payload
            .extra_env
            .get("ANTHROPIC_API_KEY")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            return Some(v.to_string());
        }
        if !Self::is_auth_token_mode(payload) {
            return payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        None
    }

    /// I-299：key 经 `ANTHROPIC_AUTH_TOKEN` 走（auth-token 模式的 payload
    /// api_key，或 extra_env 显式 ANTHROPIC_AUTH_TOKEN）时不写 API key
    /// 确认响应。
    fn effective_anthropic_auth_token_present(payload: &SecretPayload) -> bool {
        if payload
            .extra_env
            .get("ANTHROPIC_AUTH_TOKEN")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .is_some()
        {
            return true;
        }
        Self::is_auth_token_mode(payload)
            && payload
                .api_key
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }

    /// I-299：`customApiKeyResponses.approved` 的后缀（key 末 20 位，
    /// 不足 20 位取全串）。仅当 key 走 `ANTHROPIC_API_KEY` 且没有同时走
    /// `ANTHROPIC_AUTH_TOKEN` 时返回；auth-token 模式返回 None。
    fn approved_api_key_suffix(payload: &SecretPayload) -> Option<String> {
        if Self::effective_anthropic_auth_token_present(payload) {
            return None;
        }
        let key = Self::effective_anthropic_api_key(payload)?;
        let chars: Vec<char> = key.chars().collect();
        let start = chars.len().saturating_sub(20);
        Some(chars[start..].iter().collect())
    }

    /// I-299：把整键 `customApiKeyResponses` 覆写为本会话值
    /// （绝不保留宿主模板的 approved/rejected）。
    fn apply_custom_api_key_approval(root: &mut Value, suffix: &str) -> Result<()> {
        let obj = root
            .as_object_mut()
            .context(".claude.json root must be a JSON object")?;
        obj.insert(
            "customApiKeyResponses".to_string(),
            json!({ "approved": [suffix], "rejected": [] }),
        );
        Ok(())
    }

    /// I-299：写 `.claude.json` 前校验目标非软链（绝不顺链写穿宿主文件）。
    fn ensure_not_symlink(path: &Path) -> Result<()> {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                bail!("refusing to write through symlinked {}", path.display())
            }
            Ok(_) => Ok(()),
            Err(_) => Ok(()),
        }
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
        // D-110：已有实例 `.claude.json` 时以其自身为底（agent 自写的项目信任/
        // 状态长期保留），仅覆盖面板负责键（oauthAccount snippet / 审批键）；
        // 宿主模板只在首次生成时使用。
        let oauth_account = payload
            .files
            .get(OAUTH_ACCOUNT_KEY)
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|snippet| snippet.get("oauthAccount").cloned());
        let claude_json_path = instance_dir.join(".claude.json");
        if fs::symlink_metadata(&claude_json_path).is_ok() {
            Self::ensure_not_symlink(&claude_json_path)?;
        }
        let existing_claude_json = if claude_json_path.is_file() {
            parse_existing_json_object(
                read_existing_file_bytes(&claude_json_path)?.as_deref(),
                "existing .claude.json is not valid JSON",
            )?
        } else {
            json!({})
        };
        let has_existing_claude_json = existing_claude_json
            .as_object()
            .is_some_and(|o| !o.is_empty());
        let mut root_opt: Option<Value> = if has_existing_claude_json {
            let mut root = existing_claude_json;
            if let Some(oauth_account) = oauth_account.clone() {
                let obj = root
                    .as_object_mut()
                    .context(".claude.json root must be a JSON object")?;
                obj.insert("oauthAccount".to_string(), oauth_account);
                obj.insert("hasCompletedOnboarding".to_string(), Value::Bool(true));
            }
            Some(root)
        } else if let Some(oauth_account) = oauth_account {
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
            Some(root)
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
                    Some(root)
                } else {
                    None
                }
            } else {
                None
            }
        };

        // I-299：API key 走 ANTHROPIC_API_KEY 时，会话自己的 `.claude.json`
        // 整键写入 `customApiKeyResponses`（宿主旧 approved 绝不带入）；
        // 没有宿主模板时也要生成文件。auth-token 模式不写审批键（模板
        // 带入的宿主审批键一并剥离）；非 API 卡 root_opt 行为与既有路径
        // 完全一致。写前校验目标非软链，落盘权限 0600。
        let write_root: Option<Value> = if let Some(suffix) =
            Self::approved_api_key_suffix(payload)
        {
            Self::ensure_not_symlink(&claude_json_path)?;
            let mut root = root_opt.unwrap_or_else(|| json!({}));
            Self::apply_custom_api_key_approval(&mut root, &suffix)?;
            Some(root)
        } else if let Some(mut root) = root_opt.take() {
            if Self::effective_anthropic_auth_token_present(payload) {
                if let Some(obj) = root.as_object_mut() {
                    obj.remove("customApiKeyResponses");
                }
                // 剥离后为空：不造文件（与无模板时不写一致）。
                if root.as_object().is_some_and(|o| o.is_empty()) {
                    None
                } else {
                    Some(root)
                }
            } else {
                Some(root)
            }
        } else {
            None
        };
        if let Some(root) = write_root {
            let content = serde_json::to_vec_pretty(&root)?;
            atomic_write_file(&claude_json_path, &content, true)?;
        }

        // D-110：settings.json 同理——实例已有文件为底原地合并，首次才取宿主模板。
        let existing_settings_path = instance_dir.join("settings.json");
        let base_bytes = if existing_settings_path.is_file() {
            read_existing_file_bytes(&existing_settings_path)?
        } else {
            let base_settings_path = Self::resolve_live_settings_path(user_home);
            read_existing_file_bytes(&base_settings_path)?
        };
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
    fn cleanup_stale_model_settings_masked(
        obj: &mut Map<String, Value>,
        settings: &ProfileRuntimeSettings,
        ctx: &RuntimeApplyContext,
        thinking_model: Option<&str>,
        pre_disk_model: Option<&str>,
    ) {
        // T582/I-305 补丁形态：清理只落在本次提交影响的模型条目上，
        // 其余模型的 effortLevel / autoCompactWindow 逐字保留。
        // Stage 138 R1 #2：清除默认思考等级时，清理目标同时包含修改前
        // 磁盘模型（`pre_disk_model`，成对清除/换模型清等级时 effective
        // 模型可能已不存在）与本次生效模型（换模型时新模型条目里可能
        // 已存在的旧 effortLevel 一并清除）；仅移除条目里的
        // `effortLevel`、保留同级未知键与其他模型条目。
        let Some(model_settings) = obj.get_mut("modelSettings").and_then(Value::as_object_mut)
        else {
            return;
        };
        let thinking_level = settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let thinking_plain_written = thinking_level
            .is_some_and(|level| Self::effort_level_in(level, CLAUDE_EFFORT_LEVELS));
        let thinking_clear_targets_default = ctx.allows_default_thinking_level()
            && (thinking_model.is_some() || pre_disk_model.is_some())
            && !thinking_plain_written;
        let is_thinking_clear_target = |model: &str| {
            thinking_clear_targets_default
                && (thinking_model.is_some_and(|m| m == model)
                    || pre_disk_model.is_some_and(|m| m == model))
        };
        let entries: Vec<String> = model_settings.keys().cloned().collect();
        for model in entries {
            let remove_effort = is_thinking_clear_target(&model)
                || (ctx.allows_model_thinking_levels()
                    && !settings
                        .model_thinking_levels
                        .keys()
                        .any(|k| k.trim() == model));
            let remove_compact = ctx.allows_model_compact_overrides()
                && !settings
                    .model_compact_overrides
                    .keys()
                    .any(|k| k.trim() == model);
            if !remove_effort && !remove_compact {
                continue;
            }
            let entry_empty = match model_settings
                .get_mut(&model)
                .and_then(Value::as_object_mut)
            {
                Some(entry) => {
                    if remove_effort {
                        entry.remove("effortLevel");
                    }
                    if remove_compact {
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

    /// T582/I-305：从已解析的 settings.json 根值只读提取磁盘现值（六字段）。
    fn disk_settings_from_value(root: &Value) -> ProfileRuntimeSettings {
        let str_at = |ptr: &str| {
            root.pointer(ptr)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let default_model = str_at("/model").or_else(|| str_at("/env/ANTHROPIC_MODEL"));
        let env_effort = str_at("/env/CLAUDE_CODE_EFFORT_LEVEL");
        let default_thinking_level =
            if env_effort.as_deref().is_some_and(|l| l.eq_ignore_ascii_case("max")) {
                Some("max".to_string())
            } else {
                default_model
                    .as_deref()
                    .and_then(|model| {
                        root.get("modelSettings")
                            .and_then(|ms| ms.get(model))
                            .and_then(|entry| entry.get("effortLevel"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .or_else(|| str_at("/effortLevel"))
            };
        ProfileRuntimeSettings {
            default_model,
            default_thinking_level,
            subagent_model: str_at("/env/CLAUDE_CODE_SUBAGENT_MODEL"),
            subagent_thinking_level: str_at("/env/CLAUDE_CODE_SUBAGENT_EFFORT"),
            auto_compact_enabled: root
                .pointer("/autoCompactEnabled")
                .and_then(Value::as_bool),
            auto_compact_trigger_tokens: root
                .pointer("/autoCompactWindow")
                .and_then(Value::as_u64),
            ..Default::default()
        }
    }

    /// T582/I-305：只读回显某 `settings.json` 的磁盘运行设置（六字段）；
    /// 文件缺失/损坏时为空设置。零写入。
    pub fn read_runtime_settings_from_file(settings_path: &Path) -> ProfileRuntimeSettings {
        let Ok(bytes) = std::fs::read(settings_path) else {
            return ProfileRuntimeSettings::default();
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            return ProfileRuntimeSettings::default();
        };
        Self::disk_settings_from_value(&val)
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

        // T582/I-305 绑定伴随：模型与思考等级同写 `modelSettings[模型]`，
        // 只提交其一时另一半取磁盘现值（磁盘没有才取库值 settings）。
        let disk_now = Self::disk_settings_from_value(&Value::Object(obj.clone()));
        // Stage 138 R1 #2：在改写 `obj["model"]`（或 env.ANTHROPIC_MODEL）
        // 之前先记录修改前磁盘上的模型——成对清除模型+等级时 effective
        // 模型会先变为空，清理必须仍能找到旧模型的逐模型条目。
        let pre_disk_model = disk_now.default_model.clone();
        let settings_model = settings
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let settings_thinking = settings
            .default_thinking_level
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effective_model: Option<String> = if ctx.allows_default_model() {
            settings_model.map(str::to_string)
        } else {
            disk_now.default_model.clone().or_else(|| settings_model.map(str::to_string))
        };
        let effective_thinking: Option<String> = if ctx.allows_default_thinking_level() {
            settings_thinking.map(str::to_string)
        } else {
            disk_now
                .default_thinking_level
                .clone()
                .or_else(|| settings_thinking.map(str::to_string))
        };

        // default_model: third-party API presets route through
        // `env.ANTHROPIC_MODEL`; official OAuth profiles use top-level `model`.
        let default_model = settings_model;
        if ctx.allows_default_model() {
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
        } else if ctx.has_field_mask() {
            // 显式提交 null = 清除默认模型槽位（仅补丁形态）。
            if ctx.is_third_party_api {
                if let Some(env) = Self::env_map_mut(obj) {
                    env.remove("ANTHROPIC_MODEL");
                }
            } else {
                obj.remove("model");
            }
        }
        }

        // D3 claude: default thinking is stored under the default model's
        // per-model key, never as top-level `effortLevel` (legacy key always
        // removed). `max` is env-only because it locks every model.
        // T582：顶层旧键清理只在思考等级被提交（或全量旧通道）时执行。
        if ctx.allows_default_thinking_level() {
            obj.remove("effortLevel");
        }
        if ctx.allows_default_thinking_level() {
        match effective_thinking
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
                if let Some(model) = effective_model.as_deref() {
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
        } else if ctx.allows_default_model() {
            // 只提交模型时的绑定伴随：把生效思考等级（磁盘现值优先、库值兜底）
            // 写到新模型的逐模型键；`max` 仍走 env 通道（磁盘已是 max 时幂等）。
            match effective_thinking.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(level) if level.eq_ignore_ascii_case("max") => {
                    Self::env_map_or_create(obj).insert(
                        "CLAUDE_CODE_EFFORT_LEVEL".to_string(),
                        Value::String("max".to_string()),
                    );
                }
                Some(level) if Self::effort_level_in(level, CLAUDE_EFFORT_LEVELS) => {
                    if let Some(model) = effective_model.as_deref() {
                        Self::upsert_model_setting(
                            obj,
                            model,
                            "effortLevel",
                            Value::String(level.to_ascii_lowercase()),
                        );
                    }
                }
                _ => {}
            }
        }

        // Per-model effort: only values inside the Claude 2.1.329 Zod ladder.
        if ctx.allows_model_thinking_levels() {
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
        }

        // Subagent model + "include built-in subagents" switch (D3 claude).
        // Force defaults to enabled, so Explore/Plan also use the configured
        // model; disabling it clears the force flag so only the main-session
        // override remains.
        let force_builtin_subagents = settings.effective_subagent_model_force();
        if ctx.allows_subagent_model() {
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
        }
        // Subagent thinking: `inherit`/unset clear the env key; the ladder is
        // written verbatim (lowercase) otherwise.
        if ctx.allows_subagent_thinking_level() {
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
        }

        // Auto-compact master switch (D3 claude): top-level
        // `autoCompactEnabled` bool; the legacy env flag is always cleared.
        // `None` leaves a user-provided top-level value untouched.
        // T582：补丁形态下整段（含旧 env 键清理）只在该字段被提交时执行；
        // 显式 null 清除顶层键，全量旧通道保持原语义。
        if ctx.allows_auto_compact_enabled() {
            if let Some(env) = Self::env_map_mut(obj) {
                env.remove("DISABLE_AUTO_COMPACT");
            }
            match settings.auto_compact_enabled {
                Some(enabled) => {
                    obj.insert("autoCompactEnabled".to_string(), Value::Bool(enabled));
                }
                None if ctx.has_field_mask() => {
                    obj.remove("autoCompactEnabled");
                }
                None => {}
            }
        }

        // Compaction windows: values below Claude's 100000 floor are ignored
        // (the API layer already rejects them with 400).
        if ctx.allows_auto_compact_trigger_tokens() {
            match settings.auto_compact_trigger_tokens {
                Some(tokens) if tokens >= CLAUDE_MIN_COMPACT_WINDOW => {
                    obj.insert("autoCompactWindow".to_string(), Value::from(tokens));
                }
                _ => {
                    obj.remove("autoCompactWindow");
                }
            }
        }
        if ctx.allows_model_compact_overrides() {
            for (model, tokens) in &settings.model_compact_overrides {
                let model = model.trim();
                if model.is_empty() || *tokens < CLAUDE_MIN_COMPACT_WINDOW {
                    continue;
                }
                Self::upsert_model_setting(obj, model, "autoCompactWindow", Value::from(*tokens));
            }
        }

        if ctx.has_field_mask() {
            Self::cleanup_stale_model_settings_masked(
                obj,
                settings,
                ctx,
                effective_model.as_deref(),
                pre_disk_model.as_deref(),
            );
        } else {
            Self::cleanup_stale_model_settings(obj, settings);
        }

        if ctx.provider_id.as_deref().is_some_and(|v| v.trim().eq_ignore_ascii_case("commandcode")) || Self::env_map_mut(obj).and_then(|e| e.get("ANTHROPIC_BASE_URL")).and_then(Value::as_str).is_some_and(|u| u.to_ascii_lowercase().contains("api.commandcode.ai")) {
            let env = Self::env_map_or_create(obj);
            for k in ["ANTHROPIC_MODEL","ANTHROPIC_DEFAULT_OPUS_MODEL","ANTHROPIC_DEFAULT_SONNET_MODEL","ANTHROPIC_DEFAULT_HAIKU_MODEL","ANTHROPIC_DEFAULT_FABLE_MODEL","ANTHROPIC_SMALL_FAST_MODEL","CLAUDE_CODE_SUBAGENT_MODEL","ANTHROPIC_DEFAULT_OPUS_MODEL_NAME","ANTHROPIC_DEFAULT_SONNET_MODEL_NAME","ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME","ANTHROPIC_DEFAULT_FABLE_MODEL_NAME"] {
                if env.get(k).and_then(Value::as_str).is_none_or(|v| { let l = v.trim().to_ascii_lowercase(); l.is_empty() || l.starts_with("claude-") || l.starts_with("anthropic/claude-") }) { env.insert(k.to_string(), Value::String("deepseek/deepseek-v4.1-flash".to_string())); }
            }
        }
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

    /// D-110：共享 API 副本（account-api）`.claude.json` 自有化——
    /// 首次生成以宿主 `~/.claude.json` 为模板并净化（剥 oauthAccount/userID
    /// 等身份指纹，保留 projects 信任等偏好），使首启零弹框；此后只原地确保
    /// 面板负责的 `customApiKeyResponses` 审批键（API-key 模式写本卡后缀、
    /// auth-token 模式移除），其余 agent 自写状态（项目信任等）一概不碰；
    /// 无变化时零写入（字节不变）。
    pub(crate) fn ensure_shared_replica_claude_json(
        claude_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<()> {
        let path = claude_dir.join(".claude.json");
        Self::ensure_not_symlink(&path)?;
        let mut root: Value = if path.is_file() {
            parse_existing_json_object(
                read_existing_file_bytes(&path)?.as_deref(),
                "existing .claude.json is not valid JSON",
            )?
        } else {
            let template = user_home.join(".claude.json");
            if template.is_file() {
                let mut root = parse_existing_json_object(
                    read_existing_file_bytes(&template)?.as_deref(),
                    "existing .claude.json is not valid JSON",
                )?;
                crate::account_dirs::sanitize_claude_json_value(&mut root, true);
                root
            } else {
                json!({})
            }
        };
        let before = root.clone();
        if let Some(suffix) = Self::approved_api_key_suffix(payload) {
            Self::apply_custom_api_key_approval(&mut root, &suffix)?;
        } else if Self::effective_anthropic_auth_token_present(payload) {
            if let Some(obj) = root.as_object_mut() {
                obj.remove("customApiKeyResponses");
            }
        }
        if root != before {
            let content = serde_json::to_vec_pretty(&root)?;
            atomic_write_file(&path, &content, true)?;
        }
        Ok(())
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

        // 阶段 137 S2（C597 #5）：非 test-full-copy、非零拷贝绑定的 API 卡先建
        // 共享软链（宿主 CLAUDE.md/AGENTS.md 不存在时静默跳过；skills/agents/
        // plugins/rules 等快照内只读共享，官方凭据绝不链接、绝不复制），再写
        // 本会话自己的 settings.json/.claude.json（atomic_write_file 真实文件，
        // 绝不顺软链污染宿主）。存量已是真实目录的共享项不覆盖不删除（骨架
        // 软链语义保证）。非 API 卡保持既有浅隔离布局不变。
        if payload_looks_like_api_key(payload) {
            let data_dir = data_dir_for_instance_dir(instance_dir, user_home);
            crate::account_dirs::ensure_account_dir_skeleton(
                AgentKind::Claude,
                instance_dir,
                user_home,
                &data_dir,
            )?;
        } else {
            fs::create_dir_all(instance_dir)
                .with_context(|| format!("failed to create {}", instance_dir.display()))?;
        }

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
mod tests;
