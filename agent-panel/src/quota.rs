use crate::account_dirs;
use crate::api::AppState;
use crate::db::ProfileRow;
use crate::models::{AgentKind, AuthKind, QuotaSnapshot, QuotaWindow, SecretPayload};
use crate::oauth::{
    extract_codex_identity, read_response_text_limited, refresh_kimi_token_with_client,
    sanitize_vendor_error_text_with_secrets, ERROR_RESPONSE_MAX_BYTES, KIMI_OAUTH_TOKEN_ENDPOINT,
};
use crate::providers::codex::{CodexProvider, AUTH_FILE_KEY as CODEX_AUTH_KEY};
use crate::providers::copilot::{
    CopilotProvider, CONFIG_FILE_KEY as COPILOT_CONFIG_KEY, OAUTH_FILE_KEY as COPILOT_OAUTH_KEY,
};
use crate::providers::grok::{GrokProvider, AUTH_FILE_KEY as GROK_AUTH_KEY};
use crate::providers::kimi::{
    KimiProvider, CONFIG_FILE_KEY as KIMI_CONFIG_KEY, KIMI_CODE_CREDENTIALS_KEY,
    KIMI_DEVICE_ID_KEY, CREDENTIALS_FILE_KEY as KIMI_CREDENTIALS_KEY,
};
use crate::providers::zcode::{ZcodeProvider, CREDENTIALS_KEY as ZCODE_CREDENTIALS_KEY};
use crate::providers::{decode_snapshot_bytes, inspect_jwt};
use anyhow::{bail, Context, Result};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use tokio::sync::Mutex as TokioMutex;

// D-015 方案 A1：Antigravity 远程配额探测（Google 内部接口 + 伪造 UA）连同其
// token 刷新/回写链路已整体移除；D1（T307）起 `fetch_profile_quota` 在入口把
// Antigravity 短路到官方 `agy usage --json` CLI 查询（`agy_usage`），依然绝不
// 触碰 OAuth 刷新链路。

const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
// I-094：Claude 伪造查额常量（内部 OAuth usage 端点 + 伪造 CLI UA）已随
// 伪造查额/代发刷新函数整体物理拆除。

/// D-017 零拷贝账号目录环境变量：零拷贝卡在 `payload.extra_env` 中以
/// `PANEL_ACCOUNT_DIR=<dir>` 绑定固定账号目录（与 S1 `account_dirs` 的
/// `ACCOUNT_DIR_ENV` 同值，S1 落地后可归并引用）。
const PANEL_ACCOUNT_DIR_ENV: &str = "PANEL_ACCOUNT_DIR";
/// D-017 宿主默认目录哨兵：绑定宿主主号目录的零拷贝卡以此占位。
const HOST_DEFAULT_DIR_SENTINEL: &str = "__HOST_DEFAULT__";

const COPILOT_USER_URL: &str = "https://api.github.com/copilot_internal/user";
const GROK_USER_URL: &str = "https://cli-chat-proxy.grok.com/v1/user?include=subscription";
const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";
const ZCODE_BILLING_URL: &str =
    "https://zcode.z.ai/api/v1/zcode-plan/billing/balance?app_version=4.0.0";
const BIGMODEL_QUOTA_URL: &str = "https://bigmodel.cn/api/monitor/usage/quota/limit";
const ZAI_QUOTA_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const BIGMODEL_OPEN_QUOTA_URL: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit";
const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
const MOONSHOT_CN_BALANCE_URL: &str = "https://api.moonshot.cn/v1/users/me/balance";
const MOONSHOT_AI_BALANCE_URL: &str = "https://api.moonshot.ai/v1/users/me/balance";
const KIMI_USAGE_DEFAULT_BASE_URL: &str = "https://api.kimi.com/coding/v1";
/// Kimi Coding Plan API-key usages endpoints (I-069): plain API keys hit these
/// with `Bearer <api_key>`; the response shape matches the OAuth `/usages` wire.
const KIMI_CODING_CN_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
const KIMI_CODING_GLOBAL_USAGE_URL: &str = "https://api.kimi.ai/coding/v1/usages";
/// OpenCode Go coding subscription usage endpoint (`https://opencode.ai/docs/go.md`).
const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
/// Refresh a Kimi managed OAuth token when `expires_at` is within this
/// horizon of expiry (or the caller forces a refresh).
const KIMI_REFRESH_THRESHOLD_SECS: i64 = 120;

/// Third-party API-key vendors with a public balance / coding-plan quota endpoint,
/// classified from the profile base_url. Vendors absent from this list (Volcano Ark,
/// pay-as-you-go OpenCode Zen, private relays, empty URLs) have no supported quota endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiVendorQuotaTarget {
    BigmodelCn,
    ZaiGlobal,
    DeepSeek,
    MoonshotCn,
    MoonshotAi,
    KimiCodingCn,
    KimiCodingGlobal,
    OpenCodeGo,
}

impl ApiVendorQuotaTarget {
    pub fn quota_url(self) -> &'static str {
        match self {
            // Legacy profiles may point at bigmodel.cn (BIGMODEL_QUOTA_URL host); both
            // hosts serve the same coding-plan quota endpoint and classify identically.
            ApiVendorQuotaTarget::BigmodelCn => BIGMODEL_OPEN_QUOTA_URL,
            ApiVendorQuotaTarget::ZaiGlobal => ZAI_QUOTA_URL,
            ApiVendorQuotaTarget::DeepSeek => DEEPSEEK_BALANCE_URL,
            ApiVendorQuotaTarget::MoonshotCn => MOONSHOT_CN_BALANCE_URL,
            ApiVendorQuotaTarget::MoonshotAi => MOONSHOT_AI_BALANCE_URL,
            ApiVendorQuotaTarget::KimiCodingCn => KIMI_CODING_CN_USAGE_URL,
            ApiVendorQuotaTarget::KimiCodingGlobal => KIMI_CODING_GLOBAL_USAGE_URL,
            ApiVendorQuotaTarget::OpenCodeGo => OPENCODE_GO_USAGE_URL,
        }
    }
}

/// Classify OpenCode Go subscription endpoints (`https://opencode.ai/zen/go`,
/// `/zen/go/v1`, `/inference/go`, `/inference/go/v1`) on `opencode.ai` or
/// `*.opencode.ai` using strict host + segment-boundary path checks so
/// pay-as-you-go `/zen`, `/zen/v1`, `/inference`, `/zen/goofy`,
/// `/inference/google`, and foreign/relay hosts never match.
fn is_opencode_go_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let Ok(parsed) = url::Url::parse(&candidate) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let is_opencode_host = host_lower == "opencode.ai"
        || (host_lower.ends_with(".opencode.ai") && !host_lower.starts_with('.'));
    if !is_opencode_host {
        return false;
    }
    let path_lower = parsed.path().to_ascii_lowercase();
    let norm_path = path_lower.trim_end_matches('/');
    norm_path == "/zen/go"
        || norm_path.starts_with("/zen/go/")
        || norm_path == "/inference/go"
        || norm_path.starts_with("/inference/go/")
}

/// Pure routing classifier: map a provider base_url to its vendor quota target.
pub fn classify_api_vendor_quota_target(base_url: Option<&str>) -> Option<ApiVendorQuotaTarget> {
    let url = base_url?.trim();
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("bigmodel.cn") {
        Some(ApiVendorQuotaTarget::BigmodelCn)
    } else if lower.contains("api.z.ai") {
        Some(ApiVendorQuotaTarget::ZaiGlobal)
    } else if lower.contains("api.deepseek.com") {
        Some(ApiVendorQuotaTarget::DeepSeek)
    } else if lower.contains("api.moonshot.cn") {
        Some(ApiVendorQuotaTarget::MoonshotCn)
    } else if lower.contains("api.moonshot.ai") {
        Some(ApiVendorQuotaTarget::MoonshotAi)
    } else if lower.contains("api.kimi.com/coding") {
        // Kimi Coding Plan API-key hosts: Claude/Codex/Pi all point at
        // api.kimi.{com,ai}/coding[/...]; the `contains` match covers /coding,
        // /coding/ and /coding/v1 alike. Bare api.kimi.com hosts without the
        // /coding prefix are not API-key quota targets.
        Some(ApiVendorQuotaTarget::KimiCodingCn)
    } else if lower.contains("api.kimi.ai/coding") {
        Some(ApiVendorQuotaTarget::KimiCodingGlobal)
    } else if is_opencode_go_base_url(url) {
        Some(ApiVendorQuotaTarget::OpenCodeGo)
    } else {
        None
    }
}

/// Pure routing fallback for Pi-native cards: map the platform-written
/// `provider_options["piProviderId"]` to its vendor quota target when the
/// profile carries no classifiable base_url. Unknown ids must not classify.
pub fn classify_pi_provider_quota_target(provider_id: Option<&str>) -> Option<ApiVendorQuotaTarget> {
    match provider_id?.trim().to_ascii_lowercase().as_str() {
        "kimi-coding" => Some(ApiVendorQuotaTarget::KimiCodingCn),
        "zai-coding-cn" => Some(ApiVendorQuotaTarget::BigmodelCn),
        "zai" => Some(ApiVendorQuotaTarget::ZaiGlobal),
        "deepseek" => Some(ApiVendorQuotaTarget::DeepSeek),
        "opencode-go" => Some(ApiVendorQuotaTarget::OpenCodeGo),
        _ => None,
    }
}

/// Per-agent async mutex serializing OAuth refresh and account switching so background
/// quota/token refreshes never race with single-use refresh token rotation during a switch.
pub fn agent_switch_lock(agent: AgentKind) -> Arc<TokioMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<AgentKind, Arc<TokioMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(agent)
        .or_insert_with(|| Arc::new(TokioMutex::new(())))
        .clone()
}

/// Ensure OAuth access tokens are fresh (acquires per-agent serialization lock).
pub async fn ensure_fresh_oauth_payload(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    let lock = agent_switch_lock(row.summary.agent);
    let _guard = lock.lock().await;
    ensure_fresh_oauth_payload_unlocked(state, row, payload, force_refresh).await
}

/// Inner implementation for callers that already hold `agent_switch_lock(agent)`.
pub async fn ensure_fresh_oauth_payload_unlocked(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    match row.summary.agent {
        // D-015 方案 A1：Antigravity 凭据由原版 agy CLI 自动续期，面板零代发刷新。
        AgentKind::Antigravity => {
            if force_refresh {
                bail!("Antigravity 凭据由原版 agy CLI 自动续期，面板不再代发刷新请求");
            }
            Ok(false)
        }
        // I-094 / D-017：Claude 凭据由固定账号目录内的原版 claude CLI 自动续期，
        // 面板零代发刷新（消除 RT 双端重放）。
        AgentKind::Claude => {
            if force_refresh {
                bail!("Claude 凭据由原版 claude CLI 自动续期，面板不再代发刷新请求");
            }
            Ok(false)
        }
        AgentKind::Codex => ensure_fresh_codex(state, row, payload, force_refresh).await,
        AgentKind::Grok => ensure_fresh_grok(state, row, payload, force_refresh).await,
        AgentKind::Kimi => ensure_fresh_kimi(state, row, payload, force_refresh).await,
        AgentKind::Copilot => {
            if force_refresh {
                bail!("GitHub Copilot 使用长期 GitHub OAuth Token，无需手动刷新续期");
            }
            Ok(false)
        }
        AgentKind::Gemini
        | AgentKind::Zcode
        | AgentKind::Pi
        | AgentKind::Omp
        | AgentKind::Opencode
        | AgentKind::Devin
        | AgentKind::Muse => {
            if force_refresh {
                bail!("{} 暂不支持控制面自动续期 Token", row.summary.agent);
            }
            Ok(false)
        }
    }
}

/// Pick the Kimi OAuth credentials file carried by a payload: the v2 managed
/// file first, then the legacy flat snapshot. Returns the payload file key.
fn pick_kimi_credentials_key(payload: &SecretPayload) -> Option<&'static str> {
    if payload.files.contains_key(KIMI_CODE_CREDENTIALS_KEY) {
        Some(KIMI_CODE_CREDENTIALS_KEY)
    } else if payload.files.contains_key(KIMI_CREDENTIALS_KEY) {
        Some(KIMI_CREDENTIALS_KEY)
    } else {
        None
    }
}

// ---- D-017 zero-copy account dirs: disk is the single source of truth ----

/// D-017：零拷贝卡片的活凭据所在目录；`__HOST_DEFAULT__` 哨兵解析为各平台
/// 宿主默认目录，使宿主主号卡保持磁盘直读宿主活文件。未携带
/// `PANEL_ACCOUNT_DIR`（含空白值）时返回 None，调用方按存量旧快照卡回退。
fn zero_copy_target_dir(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<PathBuf> {
    let raw = payload.extra_env.get(PANEL_ACCOUNT_DIR_ENV)?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == HOST_DEFAULT_DIR_SENTINEL {
        return match agent {
            AgentKind::Kimi => Some(KimiProvider::resolve_live_dir(user_home)),
            AgentKind::Codex => Some(user_home.join(".codex")),
            AgentKind::Grok => Some(user_home.join(".grok")),
            _ => None,
        };
    }
    Some(PathBuf::from(raw))
}

/// D-017：零拷贝卡片账号目录内的活凭据文件相对路径（注意 Codex 的
/// payload 快照键带宿主相对 `.codex/` 前缀，账号目录内不含该前缀）。
fn zero_copy_live_file(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<PathBuf> {
    let dir = zero_copy_target_dir(agent, payload, user_home)?;
    let rel = match agent {
        AgentKind::Codex => "auth.json",
        AgentKind::Grok => GROK_AUTH_KEY,
        AgentKind::Kimi => {
            // Prefer the v2 managed credentials file when present, then
            // fall back to the legacy flat credentials file in the same
            // bound directory.
            if dir.join(KIMI_CODE_CREDENTIALS_KEY).is_file() {
                KIMI_CODE_CREDENTIALS_KEY
            } else if dir.join(KIMI_CREDENTIALS_KEY).is_file() {
                KIMI_CREDENTIALS_KEY
            } else {
                KIMI_CODE_CREDENTIALS_KEY
            }
        }
        _ => return None,
    };
    Some(dir.join(rel))
}

/// D-017：读取零拷贝卡片账号目录里的最新活凭据 JSON；文件缺失或损坏时
/// 返回 None，调用方安全回退加密快照副本。
fn zero_copy_live_json(agent: AgentKind, payload: &SecretPayload, user_home: &Path) -> Option<Value> {
    let path = zero_copy_live_file(agent, payload, user_home)?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// D-017 zero-copy Kimi: credentials in the bound directory, preferring
/// the v2 managed file at `credentials/kimi-code.json` and falling back
/// to the legacy flat `credentials.json` in the same bound directory.
/// Returns the parsed value plus the path it was read from so refresh
/// write-back lands in the same file.
fn zero_copy_kimi_credentials(
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<(Value, PathBuf)> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    for relative in [KIMI_CODE_CREDENTIALS_KEY, KIMI_CREDENTIALS_KEY] {
        let path = dir.join(relative);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            return Some((value, path));
        }
        // Corrupt candidate: keep looking at the fallback file instead
        // of silently treating the bound directory as credential-free.
    }
    None
}

fn read_trimmed_nonempty_text_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let trimmed = text.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// D-017 zero-copy Kimi: `device_id` from the bound directory when the
/// sub-account directory carries its own identity file.
fn zero_copy_kimi_device_id(payload: &SecretPayload, user_home: &Path) -> Option<String> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    read_trimmed_nonempty_text_file(&dir.join(KIMI_DEVICE_ID_KEY))
}

/// D-017 zero-copy Kimi: managed `base_url` from the bound directory's
/// own `config.toml` when present.
fn zero_copy_kimi_base_url(payload: &SecretPayload, user_home: &Path) -> Option<String> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    let toml_text = std::fs::read_to_string(dir.join(KIMI_CONFIG_KEY)).ok()?;
    kimi_managed_base_url_from_config(&toml_text)
}

fn paths_equal_for_live_scan(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let normalize = |path: &Path| {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    if normalize(left) == normalize(right) {
        return true;
    }
    left.to_string_lossy().trim_end_matches('/')
        == right.to_string_lossy().trim_end_matches('/')
}

fn cmdline_belongs_to_agent(words: &[String], agent: AgentKind) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    let first_token = first.split_whitespace().next().unwrap_or(first.as_str());
    let base = first_token.rsplit('/').next().unwrap_or(first_token);
    match agent {
        AgentKind::Codex => {
            base == "codex" || base.starts_with("codex-") || first_token.ends_with("/codex")
        }
        AgentKind::Grok => {
            base == "grok" || base.starts_with("grok-") || first_token.ends_with("/grok")
        }
        _ => false,
    }
}

/// Linux-only live scan: a native Codex/Grok CLI process is alive for
/// `target_dir` when some `/proc/<pid>` (under the injectable
/// `proc_root`, so offline tests can use a fake tree) runs the
/// corresponding CLI binary and its `environ` binds
/// `CODEX_HOME=<target_dir>` / `GROK_HOME=<target_dir>`. Permission
/// errors and vanished processes are safely ignored.
pub(crate) fn has_live_native_cli_process(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
) -> bool {
    let env_key = match agent {
        AgentKind::Codex => "CODEX_HOME",
        AgentKind::Grok => "GROK_HOME",
        _ => return false,
    };
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(cmdline) = std::fs::read(proc_dir.join("cmdline")) else {
            continue;
        };
        let words: Vec<String> = cmdline
            .split(|&byte| byte == 0)
            .filter(|word| !word.is_empty())
            .map(|word| String::from_utf8_lossy(word).into_owned())
            .collect();
        if !cmdline_belongs_to_agent(&words, agent) {
            continue;
        }
        let Ok(environ) = std::fs::read(proc_dir.join("environ")) else {
            continue;
        };
        let prefix = format!("{env_key}=");
        let bound = environ.split(|&byte| byte == 0).any(|item| {
            let Ok(text) = std::str::from_utf8(item) else {
                return false;
            };
            let Some(value) = text.strip_prefix(&prefix) else {
                return false;
            };
            !value.trim().is_empty() && paths_equal_for_live_scan(Path::new(value), target_dir)
        });
        if bound {
            return true;
        }
    }
    false
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn has_live_codex_cli_process(proc_root: &Path, target_dir: &Path) -> bool {
    has_live_native_cli_process(proc_root, AgentKind::Codex, target_dir)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn has_live_grok_cli_process(proc_root: &Path, target_dir: &Path) -> bool {
    has_live_native_cli_process(proc_root, AgentKind::Grok, target_dir)
}

/// Panel custody skip judgement: true when a live native CLI owns the
/// bound directory, so the panel must not race its OAuth refresh-token
/// rotation.
pub(crate) fn should_skip_panel_oauth_refresh(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
) -> bool {
    has_live_native_cli_process(proc_root, agent, target_dir)
}

fn live_native_cli_skip_message(agent: AgentKind, target_dir: &Path) -> String {
    format!(
        "检测到存活的原生 {agent} CLI 进程正在使用目录 {}，已跳过面板代刷 OAuth Refresh Token 以避免 RT 并发竞争吊销；保留磁盘现态，请等待原生 CLI 自行续期",
        target_dir.display()
    )
}

/// When a live native CLI owns `target_dir`, preserve the on-disk
/// state: forced refreshes fail with an explicit skip message, while
/// opportunistic refreshes return `Ok(true)` (skip) without touching
/// any credential.
fn panel_refresh_skip_for_live_native(
    proc_root: &Path,
    agent: AgentKind,
    target_dir: &Path,
    force_refresh: bool,
) -> Result<bool> {
    if should_skip_panel_oauth_refresh(proc_root, agent, target_dir) {
        if force_refresh {
            bail!("{}", live_native_cli_skip_message(agent, target_dir));
        }
        return Ok(true);
    }
    Ok(false)
}

/// Kimi Code managed credentials 三元组提取（access_token / refresh_token /
/// expires_at，秒级时间戳）。
fn kimi_creds_triplet(val: &Value) -> (Option<String>, Option<String>, Option<i64>) {
    let access_token = val
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let refresh_token = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at = val.get("expires_at").and_then(Value::as_i64);
    (access_token, refresh_token, expires_at)
}

/// 把 Kimi refresh 响应合并进凭据 JSON（响应缺 refresh_token 时沿用旧 RT）。
fn kimi_apply_refresh(val: &mut Value, refreshed: &Value, old_rt: &str) {
    let expires_in = refreshed
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .unwrap_or(3600);
    if let Some(obj) = val.as_object_mut() {
        if let Some(at) = refreshed.get("access_token").and_then(Value::as_str) {
            obj.insert("access_token".to_string(), Value::String(at.to_string()));
        }
        let new_rt = refreshed
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(old_rt);
        obj.insert("refresh_token".to_string(), Value::String(new_rt.to_string()));
        obj.insert(
            "expires_at".to_string(),
            json!(Utc::now().timestamp() + expires_in),
        );
        if let Some(scope) = refreshed
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("scope".to_string(), Value::String(scope.to_string()));
        }
        if let Some(token_type) = refreshed
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("token_type".to_string(), Value::String(token_type.to_string()));
        }
    }
}

/// Refresh Kimi Code managed OAuth credentials (auth.kimi.com) when the
/// stored `access_token` is missing or within [`KIMI_REFRESH_THRESHOLD_SECS`]
/// of `expires_at`, or when the caller forces a refresh.
///
/// D-017 零拷贝卡（带 `PANEL_ACCOUNT_DIR`）：`accountDir/credentials/kimi-code.json`
/// 是唯一权威源——续期判断与刷新全部针对盘上活文件，刷新成功后仅原子回写
/// 该文件，轮换 RT 永不落 SQLite。
///
/// 存量旧快照卡：`is_active_default` 时在判断续期之前先经
/// `sync_kimi_live_oauth` 从宿主活目录回采原生 CLI 轮换出的最新 token
/// （I-089 止血：绝不拿库里旧 RT 撞 `400 invalid_grant`）；回采后未过期直接
/// 返回，仍需刷新则用盘上最新 RT 刷并双向原子写回 DB 与宿主活文件。
async fn ensure_fresh_kimi(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    ensure_fresh_kimi_at(
        state,
        row,
        payload,
        force_refresh,
        KIMI_OAUTH_TOKEN_ENDPOINT,
    )
    .await
}

/// Loopback-injectable variant of [`ensure_fresh_kimi`]: same request contract
/// against an explicit token endpoint so tests never touch `auth.kimi.com`.
async fn ensure_fresh_kimi_at(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
    token_endpoint: &str,
) -> Result<bool> {
    let device_id = payload
        .files
        .get(KIMI_DEVICE_ID_KEY)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| text.trim().to_string())
        .filter(|s| !s.is_empty());

    // ---- D-017 zero-copy card: the on-disk account dir is authoritative ----
    // `zero_copy_target_dir` 同时覆盖 isolated 具体路径与 `__HOST_DEFAULT__`
    // 哨兵（解析为宿主默认目录）：host_default 卡与 isolated 卡同等磁盘权威
    // ——续期判断/刷新全部针对盘上活文件，轮换 RT 永不落 SQLite；仅完全未
    // 携带 `PANEL_ACCOUNT_DIR` 的存量旧快照卡才走下方 legacy 回采分支。
    if zero_copy_target_dir(AgentKind::Kimi, payload, &state.config.user_home).is_some() {
        // Bound-directory identity wins over any stale snapshot copy:
        // a zero-copy sub-account carries its own `device_id` file.
        let effective_device_id =
            zero_copy_kimi_device_id(payload, &state.config.user_home).or_else(|| device_id.clone());
        let Some((mut val, creds_path)) =
            zero_copy_kimi_credentials(payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let (access_token, refresh_token, expires_at) = kimi_creds_triplet(&val);
        let needs_refresh = force_refresh
            || access_token.is_none()
            || match expires_at {
                Some(exp) => exp <= Utc::now().timestamp() + KIMI_REFRESH_THRESHOLD_SECS,
                None => true,
            };
        if !needs_refresh {
            return Ok(false);
        }
        let Some(rt) = refresh_token else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let refreshed = refresh_kimi_token_with_client(
            state.oauth.http_client(),
            token_endpoint,
            &rt,
            effective_device_id.as_deref(),
        )
        .await?;
        kimi_apply_refresh(&mut val, &refreshed, &rt);
        let updated_json = serde_json::to_string_pretty(&val)?;
        crate::backup::atomic_write_file(&creds_path, updated_json.as_bytes(), true)?;
        return Ok(true);
    }

    // ---- Legacy snapshot card ----
    let Some(creds_key) = pick_kimi_credentials_key(payload) else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    // I-089：活跃默认卡在判断续期之前，先从宿主活目录回采原生 CLI 轮换出
    // 的最新 access_token / refresh_token（单调更新，绝不以旧覆新）。
    if row.summary.is_active_default {
        let (changed, hint) = sync_kimi_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            let encrypted = state.crypto.encrypt_json(payload)?;
            let now = Utc::now().to_rfc3339();
            state.db.update_payload(
                &row.summary.id,
                encrypted.as_bytes(),
                hint.as_deref(),
                &now,
            )?;
        }
    }

    let creds_raw = payload
        .files
        .get(creds_key)
        .cloned()
        .context("Kimi credentials snapshot missing")?;
    let bytes = decode_snapshot_bytes(&creds_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Kimi 凭据解析失败")?;

    let (access_token, refresh_token, expires_at) = kimi_creds_triplet(&val);

    let needs_refresh = if force_refresh || access_token.is_none() {
        true
    } else {
        match expires_at {
            Some(exp) => exp <= Utc::now().timestamp() + KIMI_REFRESH_THRESHOLD_SECS,
            None => true,
        }
    };
    if !needs_refresh {
        // 盘上回采的新 token 未过期：同步已完成，免掉无谓刷新（零网络）。
        return Ok(false);
    }

    let Some(rt) = refresh_token else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let refreshed = refresh_kimi_token_with_client(
        state.oauth.http_client(),
        token_endpoint,
        &rt,
        device_id.as_deref(),
    )
    .await?;
    kimi_apply_refresh(&mut val, &refreshed, &rt);

    let updated_json = serde_json::to_string_pretty(&val)?;
    payload
        .files
        .insert(creds_key.to_string(), updated_json.clone());

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), None, &now)?;

    // Active default card: mirror the rotated credentials into the host file
    // so the live Kimi CLI (and isolated shells) keep a valid token on disk.
    // Before mirroring, re-harvest the host file: a native CLI rotation
    // that landed while the panel refresh was in flight is strictly
    // newer, and the stale panel result must never overwrite it.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_kimi_live_oauth(payload, &state.config.user_home, false)?;
        let mirror_json = payload
            .files
            .get(creds_key)
            .cloned()
            .unwrap_or_else(|| updated_json.clone());
        if changed_after {
            let encrypted_after = state.crypto.encrypt_json(payload)?;
            let now_after = Utc::now().to_rfc3339();
            state.db.update_payload(
                &row.summary.id,
                encrypted_after.as_bytes(),
                hint_after.as_deref(),
                &now_after,
            )?;
        }
        let target = KimiProvider::resolve_live_dir(&state.config.user_home).join(creds_key);
        crate::backup::atomic_write_file(&target, mirror_json.as_bytes(), true)?;
    }

    Ok(true)
}

fn parse_rfc3339_or_ms_ts(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        return Some(if n > 10_000_000_000 { n } else { n * 1000 });
    }
    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

fn jwt_exp_ms(token: &str) -> Option<i64> {
    let (exp, _) = inspect_jwt(token)?;
    let raw = exp?;
    Some(if raw > 10_000_000_000 {
        raw
    } else {
        raw * 1000
    })
}

/// Before switching away from an active default or isolated instance, capture any newer
/// rotated OAuth refresh/access tokens written to disk by the live CLI back into the
/// vault record. Strictly verifies account identity and expiry monotonicity so stale or
/// foreign credentials can never overwrite a fresher vault record.
pub fn sync_live_oauth_back_to_profile(
    state: &AppState,
    profile_id: &str,
    agent: AgentKind,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<bool> {
    let Some(row) = state.db.get_profile(profile_id)? else {
        return Ok(false);
    };
    if row.summary.agent != agent {
        return Ok(false);
    }
    let cipher_text = std::str::from_utf8(&row.encrypted_payload)
        .context("invalid utf-8 in encrypted payload")?;
    let mut payload: SecretPayload = state.crypto.decrypt_json(cipher_text)?;

    let (changed, new_hint) = match agent {
        // D-017 零拷贝（I-094）：Claude 凭据由固定账号目录内的原版 claude CLI
        // 自管，面板绝不把 live token 回写进 SQLite（对齐 Antigravity）。
        AgentKind::Claude => (false, None),
        AgentKind::Codex => sync_codex_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        // D-015 方案 A1：Antigravity 零拷贝 —— 凭据保留在各账号目录内由原版 agy
        // 管理，面板绝不把 live token 回写进 DB（零回写）。
        AgentKind::Antigravity => (false, None),
        AgentKind::Grok => sync_grok_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        // I-089：Kimi 凭据优先以宿主活文件为准回采进库（单调更新）。
        AgentKind::Kimi => sync_kimi_live_oauth(&mut payload, source_dir, is_isolated_dir)?,
        _ => (false, None),
    };

    if !changed {
        return Ok(false);
    }

    let encrypted = state.crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    state.db.update_payload(
        &row.summary.id,
        encrypted.as_bytes(),
        new_hint.as_deref(),
        &now,
    )?;
    tracing::info!(
        "synced rotated live OAuth credentials back into profile '{}' ({}) before switch",
        row.summary.name,
        agent
    );
    Ok(true)
}

fn sync_codex_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let auth_path = if is_isolated_dir {
        source_dir.join("auth.json")
    } else {
        source_dir.join(".codex").join("auth.json")
    };
    if !auth_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&auth_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let Some(live_tokens) = live_val.get("tokens").and_then(Value::as_object) else {
        return Ok((false, None));
    };
    let live_access = live_tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let live_refresh = live_tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }
    let live_ts = live_val
        .get("last_refresh")
        .and_then(parse_rfc3339_or_ms_ts)
        .into_iter()
        .chain(live_access.and_then(jwt_exp_ms))
        .max();

    let saved_val = payload
        .files
        .get(CODEX_AUTH_KEY)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());

    let codex_val_identity = |val: &Value| -> (Option<String>, Option<String>) {
        let id_tok = val
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let acc_tok = val
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (jwt_email, jwt_acct) = extract_codex_identity(id_tok, acc_tok);
        let email = jwt_email.or_else(|| {
            val.pointer("/account/email")
                .or_else(|| val.get("primaryEmail"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let acct_id = jwt_acct.or_else(|| {
            val.pointer("/tokens/account_id")
                .or_else(|| val.get("account_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        (email, acct_id)
    };

    if let Some(ref saved) = saved_val {
        let (saved_email, saved_acct_id) = codex_val_identity(saved);
        let (live_email, live_acct_id) = codex_val_identity(&live_val);
        if let (Some(a), Some(b)) = (saved_email, live_email) {
            if !a.eq_ignore_ascii_case(&b) {
                return Ok((false, None));
            }
        }
        if let (Some(a), Some(b)) = (saved_acct_id, live_acct_id) {
            if a != b {
                return Ok((false, None));
            }
        }
        if let Some(saved_tokens) = saved.get("tokens").and_then(Value::as_object) {
            let saved_access = saved_tokens.get("access_token").and_then(Value::as_str);
            let saved_refresh = saved_tokens.get("refresh_token").and_then(Value::as_str);
            if saved_refresh.is_some() && live_refresh.is_none() {
                return Ok((false, None));
            }
            if saved_access == live_access && saved_refresh == live_refresh {
                return Ok((false, None));
            }
            let saved_ts = saved
                .get("last_refresh")
                .and_then(parse_rfc3339_or_ms_ts)
                .into_iter()
                .chain(saved_access.and_then(jwt_exp_ms))
                .max();
            match (saved_ts, live_ts) {
                (Some(s), Some(l)) if l <= s => return Ok((false, None)),
                (Some(_), None) => return Ok((false, None)),
                _ => {}
            }
        }
    }

    let pretty = serde_json::to_string_pretty(&live_val)?;
    let hint = CodexProvider::extract_hint_from_auth(pretty.as_bytes());
    payload.files.insert(CODEX_AUTH_KEY.to_string(), pretty);
    Ok((true, hint))
}

fn sync_grok_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let auth_path = if is_isolated_dir {
        source_dir.join("auth.json")
    } else {
        source_dir.join(".grok").join("auth.json")
    };
    if !auth_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&auth_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let live_access = GrokProvider::extract_access_token(&live_val);
    let live_refresh = GrokProvider::extract_refresh_token(&live_val);
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }
    let live_exp = GrokProvider::find_auth_entry(&live_val)
        .and_then(|e| e.get("expires_at"))
        .and_then(parse_rfc3339_or_ms_ts)
        .or_else(|| live_access.as_deref().and_then(jwt_exp_ms));

    if let Some(saved_raw) = payload.files.get(GROK_AUTH_KEY) {
        if let Ok(saved_bytes) = decode_snapshot_bytes(saved_raw) {
            if let Ok(saved_val) = serde_json::from_slice::<Value>(&saved_bytes) {
                let saved_access = GrokProvider::extract_access_token(&saved_val);
                let saved_refresh = GrokProvider::extract_refresh_token(&saved_val);
                if saved_refresh.is_some() && live_refresh.is_none() {
                    return Ok((false, None));
                }
                if saved_access == live_access && saved_refresh == live_refresh {
                    return Ok((false, None));
                }
                let saved_exp = GrokProvider::find_auth_entry(&saved_val)
                    .and_then(|e| e.get("expires_at"))
                    .and_then(parse_rfc3339_or_ms_ts)
                    .or_else(|| saved_access.as_deref().and_then(jwt_exp_ms));
                match (saved_exp, live_exp) {
                    (Some(s), Some(l)) if l <= s => return Ok((false, None)),
                    (Some(_), None) => return Ok((false, None)),
                    _ => {}
                }
            }
        }
    }

    let pretty = serde_json::to_string_pretty(&live_val)?;
    let hint = GrokProvider::extract_hint_from_auth(pretty.as_bytes());
    payload.files.insert(GROK_AUTH_KEY.to_string(), pretty);
    Ok((true, hint))
}

/// I-089: harvest Kimi Code credentials rotated by the native CLI back into
/// the vault snapshot with strict monotonicity — the live file only wins when
/// it carries a strictly newer `expires_at` (or the vault has no timestamp);
/// stale, incomplete or identical live copies never overwrite a fresher vault
/// record (绝不以旧覆新).
fn sync_kimi_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let creds_path = if is_isolated_dir {
        source_dir.join(KIMI_CODE_CREDENTIALS_KEY)
    } else {
        KimiProvider::resolve_live_dir(source_dir).join(KIMI_CODE_CREDENTIALS_KEY)
    };
    if !creds_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&creds_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let (live_access, live_refresh, live_exp) = kimi_creds_triplet(&live_val);
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }

    let creds_key = match pick_kimi_credentials_key(payload) {
        Some(key) => key,
        None => KIMI_CODE_CREDENTIALS_KEY,
    };
    let saved_val = payload
        .files
        .get(creds_key)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());

    if let Some(ref saved) = saved_val {
        let (saved_access, saved_refresh, saved_exp) = kimi_creds_triplet(saved);
        if saved_refresh.is_some() && live_refresh.is_none() {
            return Ok((false, None));
        }
        if saved_access == live_access && saved_refresh == live_refresh {
            return Ok((false, None));
        }
        match (saved_exp, live_exp) {
            (Some(s), Some(l)) if l <= s => return Ok((false, None)),
            (Some(_), None) => return Ok((false, None)),
            _ => {}
        }
    }

    let hint = live_val
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pretty = serde_json::to_string_pretty(&live_val)?;
    payload.files.insert(creds_key.to_string(), pretty);
    Ok((true, hint))
}

fn persist_synced_payload(
    state: &AppState,
    row: &ProfileRow,
    payload: &SecretPayload,
    hint: Option<String>,
) -> Result<()> {
    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;
    Ok(())
}

/// 把 Grok refresh 结果写回 auth.json（嵌套 auth.x.ai 注册表项或平铺对象）。
fn grok_apply_refresh(
    val: &mut Value,
    new_access: &str,
    new_refresh: &str,
    new_expires_at: Option<String>,
) {
    let target_obj = if let Some(root_obj) = val.as_object_mut() {
        let registry_key = root_obj.keys().find(|k| k.contains("auth.x.ai")).cloned();
        if let Some(rk) = registry_key {
            root_obj.get_mut(&rk).and_then(Value::as_object_mut)
        } else {
            Some(root_obj)
        }
    } else {
        None
    };

    if let Some(entry) = target_obj {
        if entry.contains_key("key") {
            entry.insert("key".to_string(), Value::String(new_access.to_string()));
        }
        if entry.contains_key("access_token") || !entry.contains_key("key") {
            entry.insert("access_token".to_string(), Value::String(new_access.to_string()));
        }
        entry.insert("refresh_token".to_string(), Value::String(new_refresh.to_string()));
        if let Some(exp_s) = new_expires_at {
            entry.insert("expires_at".to_string(), Value::String(exp_s));
        }
    }
}

async fn ensure_fresh_grok(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，刷新仅原子回写盘上文件，
    // 轮换 RT 不进 SQLite。
    if let Some(target_dir) =
        zero_copy_target_dir(AgentKind::Grok, payload, &state.config.user_home)
    {
        // A live native Grok CLI using this directory owns refresh-token
        // rotation; panel custody would race it into a revocation.
        if panel_refresh_skip_for_live_native(
            Path::new("/proc"),
            AgentKind::Grok,
            &target_dir,
            force_refresh,
        )? {
            return Ok(false);
        }
        let Some(mut val) = zero_copy_live_json(AgentKind::Grok, payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let refresh_token = GrokProvider::extract_refresh_token(&val);
        let access_token = GrokProvider::extract_access_token(&val);
        let entry_expires_at = GrokProvider::find_auth_entry(&val)
            .and_then(|e| e.get("expires_at"))
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let needs_refresh = if force_refresh || access_token.is_none() {
            true
        } else if let Some(exp_dt) = entry_expires_at {
            exp_dt <= Utc::now() + ChronoDuration::minutes(5)
        } else if let Some(ref at) = access_token {
            match inspect_jwt(at).and_then(|(exp, _)| exp) {
                Some(exp) => {
                    let exp_secs = if exp > 10_000_000_000 {
                        exp / 1000
                    } else {
                        exp
                    };
                    exp_secs <= Utc::now().timestamp() + 300
                }
                None => false,
            }
        } else {
            false
        };
        if !needs_refresh {
            return Ok(false);
        }
        let Some(rt) = refresh_token else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let refreshed = state.oauth.refresh_grok_token(&rt).await?;
        let new_access = refreshed
            .get("access_token")
            .and_then(Value::as_str)
            .context("Grok 刷新响应缺少 access_token")?
            .to_string();
        let new_refresh = refreshed
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(rt);
        let new_expires_at = refreshed
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|secs| (Utc::now() + ChronoDuration::seconds(secs)).to_rfc3339());
        grok_apply_refresh(&mut val, &new_access, &new_refresh, new_expires_at);
        let updated_json = serde_json::to_string_pretty(&val)?;
        if let Some(path) = zero_copy_live_file(AgentKind::Grok, payload, &state.config.user_home)
        {
            crate::backup::atomic_write_file(&path, updated_json.as_bytes(), true)?;
        }
        return Ok(true);
    }

    // Legacy snapshot card: for the active default, harvest any native
    // CLI rotation from the host file before judging refresh, and skip
    // panel custody entirely while a live native CLI owns the host dir.
    if row.summary.is_active_default {
        let host_dir = state.config.user_home.join(".grok");
        let live_owned = should_skip_panel_oauth_refresh(
            Path::new("/proc"),
            AgentKind::Grok,
            &host_dir,
        );
        let (changed, hint) =
            sync_grok_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            persist_synced_payload(state, row, payload, hint)?;
        }
        if live_owned {
            if force_refresh {
                bail!("{}", live_native_cli_skip_message(AgentKind::Grok, &host_dir));
            }
            return Ok(false);
        }
    }

    let Some(auth_raw) = payload.files.get(GROK_AUTH_KEY).cloned() else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let bytes = decode_snapshot_bytes(&auth_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Grok auth.json 解析失败")?;

    let refresh_token = GrokProvider::extract_refresh_token(&val);
    let access_token = GrokProvider::extract_access_token(&val);
    let entry_expires_at = GrokProvider::find_auth_entry(&val)
        .and_then(|e| e.get("expires_at"))
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let needs_refresh = if force_refresh || access_token.is_none() {
        true
    } else if let Some(exp_dt) = entry_expires_at {
        exp_dt <= Utc::now() + ChronoDuration::minutes(5)
    } else if let Some(ref at) = access_token {
        match inspect_jwt(at).and_then(|(exp, _)| exp) {
            Some(exp) => {
                let exp_secs = if exp > 10_000_000_000 {
                    exp / 1000
                } else {
                    exp
                };
                exp_secs <= Utc::now().timestamp() + 300
            }
            None => false,
        }
    } else {
        false
    };

    if !needs_refresh {
        return Ok(false);
    }

    let Some(rt) = refresh_token else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let refreshed = state.oauth.refresh_grok_token(&rt).await?;
    let new_access = refreshed
        .get("access_token")
        .and_then(Value::as_str)
        .context("Grok 刷新响应缺少 access_token")?
        .to_string();
    let new_refresh = refreshed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or(rt);
    let new_expires_at = refreshed
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|s| *s > 0)
        .map(|secs| (Utc::now() + ChronoDuration::seconds(secs)).to_rfc3339());

    grok_apply_refresh(&mut val, &new_access, &new_refresh, new_expires_at);

    let updated_json = serde_json::to_string_pretty(&val)?;
    let hint = GrokProvider::extract_hint_from_auth(updated_json.as_bytes());
    payload
        .files
        .insert(GROK_AUTH_KEY.to_string(), updated_json);

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;

    // After-refresh harvest: a native rotation newer than the panel
    // result wins the vault record back from the host file.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_grok_live_oauth(payload, &state.config.user_home, false)?;
        if changed_after {
            persist_synced_payload(state, row, payload, hint_after)?;
        }
    }

    Ok(true)
}

/// 调用 Codex refresh 并把轮换结果合并进 auth.json（tokens 对象 + last_refresh）。
async fn codex_refresh_token_and_update(
    state: &AppState,
    val: &mut Value,
    rt: &str,
) -> Result<()> {
    let refreshed = state.oauth.refresh_codex_token(rt).await?;

    if !val.get("tokens").is_some_and(Value::is_object) {
        val["tokens"] = json!({});
    }
    if let Some(tokens_obj) = val.get_mut("tokens").and_then(Value::as_object_mut) {
        if let Some(at) = refreshed.get("access_token").and_then(Value::as_str) {
            tokens_obj.insert("access_token".to_string(), Value::String(at.to_string()));
        }
        if let Some(new_rt) = refreshed.get("refresh_token").and_then(Value::as_str) {
            tokens_obj.insert(
                "refresh_token".to_string(),
                Value::String(new_rt.to_string()),
            );
        }
        if let Some(id_tok) = refreshed
            .get("id_token")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            tokens_obj.insert("id_token".to_string(), Value::String(id_tok.to_string()));
        }
    }
    val["last_refresh"] = Value::String(Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string());
    Ok(())
}

async fn ensure_fresh_codex(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，刷新仅原子回写盘上文件，
    // 轮换 RT 不进 SQLite。
    if let Some(target_dir) =
        zero_copy_target_dir(AgentKind::Codex, payload, &state.config.user_home)
    {
        if panel_refresh_skip_for_live_native(
            Path::new("/proc"),
            AgentKind::Codex,
            &target_dir,
            force_refresh,
        )? {
            return Ok(false);
        }
        let Some(mut val) = zero_copy_live_json(AgentKind::Codex, payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let has_api_key = val
            .get("OPENAI_API_KEY")
            .or_else(|| val.get("token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_api_key && val.get("tokens").is_none() {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        }
        let refresh_token = val
            .pointer("/tokens/refresh_token")
            .or_else(|| val.get("refreshToken"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let access_token = val
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let needs_refresh = if force_refresh {
            true
        } else if let Some(at) = access_token {
            match inspect_jwt(at).and_then(|(exp, _)| exp) {
                Some(exp) => {
                    let exp_secs = if exp > 10_000_000_000 {
                        exp / 1000
                    } else {
                        exp
                    };
                    exp_secs <= Utc::now().timestamp() + 300
                }
                None => true,
            }
        } else {
            true
        };
        if !needs_refresh {
            return Ok(false);
        }
        let Some(rt) = refresh_token else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        codex_refresh_token_and_update(state, &mut val, &rt).await?;
        let updated_json = serde_json::to_string_pretty(&val)?;
        if let Some(path) = zero_copy_live_file(AgentKind::Codex, payload, &state.config.user_home)
        {
            crate::backup::atomic_write_file(&path, updated_json.as_bytes(), true)?;
        }
        return Ok(true);
    }

    // Legacy snapshot card: for the active default, harvest any native
    // CLI rotation from the host file before judging refresh, and skip
    // panel custody entirely while a live native CLI owns the host dir.
    if row.summary.is_active_default {
        let host_dir = state.config.user_home.join(".codex");
        let live_owned = should_skip_panel_oauth_refresh(
            Path::new("/proc"),
            AgentKind::Codex,
            &host_dir,
        );
        let (changed, hint) =
            sync_codex_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            persist_synced_payload(state, row, payload, hint)?;
        }
        if live_owned {
            if force_refresh {
                bail!("{}", live_native_cli_skip_message(AgentKind::Codex, &host_dir));
            }
            return Ok(false);
        }
    }

    let Some(auth_raw) = payload.files.get(CODEX_AUTH_KEY).cloned() else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let bytes = decode_snapshot_bytes(&auth_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Codex auth.json 解析失败")?;

    let has_api_key = val
        .get("OPENAI_API_KEY")
        .or_else(|| val.get("token"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if has_api_key && val.get("tokens").is_none() {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    }

    let refresh_token = val
        .pointer("/tokens/refresh_token")
        .or_else(|| val.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let access_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let needs_refresh = if force_refresh {
        true
    } else if let Some(at) = access_token {
        match inspect_jwt(at).and_then(|(exp, _)| exp) {
            Some(exp) => {
                let exp_secs = if exp > 10_000_000_000 {
                    exp / 1000
                } else {
                    exp
                };
                exp_secs <= Utc::now().timestamp() + 300
            }
            None => true,
        }
    } else {
        true
    };

    if !needs_refresh {
        return Ok(false);
    }

    let Some(rt) = refresh_token else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    codex_refresh_token_and_update(state, &mut val, &rt).await?;

    let updated_json = serde_json::to_string_pretty(&val)?;
    let hint = CodexProvider::extract_hint_from_auth(updated_json.as_bytes());
    payload
        .files
        .insert(CODEX_AUTH_KEY.to_string(), updated_json);

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;

    // After-refresh harvest: a native rotation newer than the panel
    // result wins the vault record back from the host file.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_codex_live_oauth(payload, &state.config.user_home, false)?;
        if changed_after {
            persist_synced_payload(state, row, payload, hint_after)?;
        }
    }

    Ok(true)
}

/// Resolve the vendor quota target for a third-party API-key profile from
/// its effective `base_url`, falling back to `piProviderId` and (when
/// `base_url` is absent/empty) `presetId == "opencode-go"`.
pub(crate) fn resolve_api_vendor_quota_target(
    row: &ProfileRow,
    payload: &SecretPayload,
) -> Option<ApiVendorQuotaTarget> {
    let base_url = payload
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            row.summary
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if let Some(target) = classify_api_vendor_quota_target(base_url) {
        return Some(target);
    }
    let pi_provider = payload
        .provider_options
        .get("piProviderId")
        .map(String::as_str)
        .or(row.summary.pi_provider_id.as_deref());
    if let Some(target) = classify_pi_provider_quota_target(pi_provider) {
        return Some(target);
    }
    if base_url.is_none()
        && payload
            .provider_options
            .get("presetId")
            .map(|s| s.trim())
            .is_some_and(|p| p.eq_ignore_ascii_case("opencode-go"))
    {
        return Some(ApiVendorQuotaTarget::OpenCodeGo);
    }
    None
}

/// I-173 方案 ②：为一张 OpenCode `LiveSnapshot` 卡在同一面板保险库内寻找可
/// 复用的 OpenCode Go API 档案。返回 `(api_key, source_profile_name)`，仅用于
/// 本次即时查询——零凭据复制、零凭据回写、零卡片改写。遍历所有平台档案
/// （`pi` / `omp` / `opencode` / `claude` / `codex` …），确定性排序：
/// 非 `test-full-copy` 标签优先 → `is_active_default` 优先 → OpenCode/Pi/Omp
/// 优先 → `id` 字典序。解密失败或非 Go 目标的候选被静默跳过。
fn find_linked_opencode_go_api_key(
    state: &AppState,
    exclude_profile_id: &str,
) -> Option<(String, String)> {
    let mut candidates: Vec<(bool, bool, bool, String)> = Vec::new();
    for summary in state.db.list_profiles(None).ok()? {
        if summary.id == exclude_profile_id || summary.auth_kind != AuthKind::ApiKey {
            continue;
        }
        let is_test_full_copy = summary
            .tags
            .iter()
            .any(|tag| tag.trim().eq_ignore_ascii_case("test-full-copy"));
        let preferred_agent = matches!(
            summary.agent,
            AgentKind::Opencode | AgentKind::Pi | AgentKind::Omp
        );
        candidates.push((
            is_test_full_copy,
            !summary.is_active_default,
            !preferred_agent,
            summary.id.clone(),
        ));
    }
    candidates.sort();

    for (_, _, _, profile_id) in candidates {
        let Some(row) = state.db.get_profile(&profile_id).ok().flatten() else {
            continue;
        };
        let Ok(encoded) = std::str::from_utf8(&row.encrypted_payload) else {
            continue;
        };
        let Ok(payload) = state.crypto.decrypt_json::<SecretPayload>(encoded) else {
            continue;
        };
        if resolve_api_vendor_quota_target(&row, &payload)
            != Some(ApiVendorQuotaTarget::OpenCodeGo)
        {
            continue;
        }
        let Some(api_key) = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        return Some((api_key.to_string(), row.summary.name.clone()));
    }
    None
}

/// Route third-party API-key profiles to their vendor balance / coding-plan quota
/// endpoint. The plaintext api_key is only ever sent in the Authorization header and
/// must never appear in any error string or log line produced here.
pub async fn fetch_api_vendor_quota(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_api_vendor_quota_inner(http, row, payload, updated_at, None).await
}

async fn fetch_api_vendor_quota_inner(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
    opencode_go_url_override: Option<&str>,
) -> Result<QuotaSnapshot> {
    // Legacy per-agent placeholder tier shown on quota cards for API-key profiles whose
    // vendor has no public balance endpoint (pinned by api::tests::api_quota_and_ws_routes_work).
    let placeholder_tier = match row.summary.agent {
        AgentKind::Claude | AgentKind::Grok => "API 预设",
        _ => "API Key",
    };
    let unsupported = |updated_at: String| QuotaSnapshot {
        supported: false,
        plan_tier: Some(placeholder_tier.to_string()),
        account_email: None,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some("该 API 供应商暂未开放公开余额查询接口".to_string()),
        updated_at,
    };

    let Some(api_key) = payload
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(unsupported(updated_at));
    };

    let Some(target) = resolve_api_vendor_quota_target(row, payload) else {
        return Ok(unsupported(updated_at));
    };

    match target {
        ApiVendorQuotaTarget::BigmodelCn | ApiVendorQuotaTarget::ZaiGlobal => {
            fetch_bigmodel_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::DeepSeek => {
            fetch_deepseek_vendor_quota(http, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::MoonshotCn | ApiVendorQuotaTarget::MoonshotAi => {
            fetch_moonshot_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::KimiCodingCn | ApiVendorQuotaTarget::KimiCodingGlobal => {
            fetch_kimi_coding_vendor_quota(http, target, api_key, updated_at).await
        }
        ApiVendorQuotaTarget::OpenCodeGo => match opencode_go_url_override {
            Some(url) => fetch_opencode_go_vendor_quota_at(http, url, api_key, updated_at).await,
            None => fetch_opencode_go_vendor_quota(http, api_key, updated_at).await,
        },
    }
}

async fn fetch_bigmodel_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let provider = if target == ApiVendorQuotaTarget::ZaiGlobal {
        "zai"
    } else {
        "bigmodel"
    };
    let url = target.quota_url();

    // GLM Coding Plan quota endpoint accepts the raw api key; some deployments expect
    // the Bearer scheme, so retry exactly once with it on 401/403.
    let mut resp = match http
        .get(url)
        .header(reqwest::header::AUTHORIZATION, api_key.to_string())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || resp.status() == reqwest::StatusCode::FORBIDDEN
    {
        resp = match http
            .get(url)
            .bearer_auth(api_key)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return Ok(QuotaSnapshot {
                    supported: true,
                    plan_tier: None,
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                    updated_at,
                });
            }
        };
    }

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Coding Plan 配额查询失败 ({status}): {safe_body}"
            )),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Coding Plan 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_bigmodel_coding_plan_quota(
        &val, provider, None, updated_at,
    ))
}

async fn fetch_deepseek_vendor_quota(
    http: &reqwest::Client,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(DEEPSEEK_BALANCE_URL)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "DeepSeek 余额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("DeepSeek 余额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "DeepSeek 余额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_deepseek_balance_quota(&val, updated_at))
}

async fn fetch_moonshot_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(target.quota_url())
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Moonshot 余额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Moonshot 余额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Moonshot 余额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_moonshot_balance_quota(&val, updated_at))
}

/// Kimi Coding Plan API-key quota (I-069): the endpoint accepts the plain
/// coding-plan api_key as `Bearer <api_key>` and returns the same wire shape
/// as the OAuth `/usages` payload, so parsing reuses
/// `parse_kimi_code_usage_quota` with no account email.
async fn fetch_kimi_coding_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_kimi_coding_vendor_quota_at(http, target.quota_url(), api_key, updated_at).await
}

/// Loopback-injectable variant: same request contract against an explicit URL
/// so tests can point it at a local mock without any real network traffic.
async fn fetch_kimi_coding_vendor_quota_at(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi Coding 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Kimi Coding 配额查询失败 ({status}): {safe_body}"
            )),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi Coding 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_kimi_code_usage_quota(&val, None, updated_at))
}

fn sanitize_vendor_error_text(raw: &str, api_key: &str) -> String {
    sanitize_vendor_error_text_with_secrets(raw, &[api_key])
}

/// OpenCode Go coding subscription usage (`https://opencode.ai/docs/go.md`):
/// `GET https://opencode.ai/inference/go/v1/usage` with `Authorization: Bearer <key>`.
async fn fetch_opencode_go_vendor_quota(
    http: &reqwest::Client,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_opencode_go_vendor_quota_at(http, OPENCODE_GO_USAGE_URL, api_key, updated_at).await
}

/// Loopback-injectable variant: same request contract against an explicit URL
/// so tests can exercise the full request/parse/error/redaction lifecycle offline.
async fn fetch_opencode_go_vendor_quota_at(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额请求失败: {safe_err}")),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let raw_body = match read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES).await {
        Ok(t) => t,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额响应读取失败: {safe_err}")),
                updated_at,
            });
        }
    };

    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&raw_body, api_key);
        let error = if status == reqwest::StatusCode::UNAUTHORIZED {
            if safe_body.is_empty() {
                "OpenCode Go API Key 无效或已过期 (401)".to_string()
            } else {
                format!("OpenCode Go API Key 无效或已过期 (401): {safe_body}")
            }
        } else if safe_body.is_empty() {
            format!("OpenCode Go 配额查询失败 ({status})")
        } else {
            format!("OpenCode Go 配额查询失败 ({status}): {safe_body}")
        };
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(error),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&raw_body) {
        Ok(v) => v,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额响应解析失败: {safe_err}")),
                updated_at,
            });
        }
    };

    Ok(parse_opencode_go_usage_quota(&val, updated_at))
}

/// Parse the OpenCode Go `GET /inference/go/v1/usage` payload:
/// `{ "usage": { "rolling": { "status", "percent", "resetsAt" }, "weekly": ..., "monthly": ... } }`.
/// `percent` represents percentage consumed (0..=100), so `remaining_percent = 100 - percent`.
pub fn parse_opencode_go_usage_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    let Some(obj) = val.as_object() else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应不是 JSON 对象".to_string()),
            updated_at,
        };
    };

    let Some(usage) = obj.get("usage").and_then(Value::as_object) else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应缺少有效用量字段".to_string()),
            updated_at,
        };
    };

    let mut windows = Vec::new();
    for (key, id, label) in [
        ("rolling", "opencode_go_rolling", "5 小时额度"),
        ("weekly", "opencode_go_weekly", "7 天额度"),
        ("monthly", "opencode_go_monthly", "月度额度"),
    ] {
        let Some(entry) = usage.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used_pct) = kimi_ratio_value(entry.get("percent")) else {
            continue;
        };
        let remaining_percent = (100.0 - used_pct).round().clamp(0.0, 100.0) as i32;
        let reset_at = entry
            .get("resetsAt")
            .or_else(|| entry.get("resetAt"))
            .or_else(|| entry.get("reset_at"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let detail = entry
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| match s.to_ascii_lowercase().as_str() {
                "ok" => "状态：正常 (ok)".to_string(),
                "rate-limited" => "状态：已限流 (rate-limited)".to_string(),
                _ => format!("状态：{s}"),
            });

        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent,
            reset_at,
            detail,
        });
    }

    if windows.is_empty() {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应缺少有效用量字段".to_string()),
            updated_at,
        };
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("Go".to_string()),
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

/// Kimi managed base_url override from a captured `config.toml`
/// (`[providers."managed:kimi-code"].base_url`). None falls back to the
/// official `https://api.kimi.com/coding/v1`.
fn kimi_managed_base_url_from_config(toml_str: &str) -> Option<String> {
    let doc = toml_str
        .parse::<toml_edit::DocumentMut>()
        .ok()?;
    let base = doc
        .get("providers")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("managed:kimi-code"))
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("base_url"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(base)
}

async fn fetch_kimi_quota(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let unsupported = |updated_at: String| QuotaSnapshot {
        supported: false,
        plan_tier: Some("Kimi Code".to_string()),
        account_email: None,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some("该 Kimi 卡未包含 OAuth 凭据，无法查询官方配额".to_string()),
        updated_at,
    };

    // D-017 零拷贝卡：账号目录磁盘直读 `credentials/kimi-code.json` 为唯一
    // 权威源（access_token/refresh_token/expires_at），零依赖 SQLite 陈旧副本。
    let creds: Value = match zero_copy_kimi_credentials(payload, &state.config.user_home) {
        Some((live, _path)) => live,
        None => {
            let Some(creds_key) = pick_kimi_credentials_key(payload) else {
                return Ok(unsupported(updated_at));
            };
            let creds_raw = payload.files.get(creds_key).cloned().unwrap_or_default();
            let creds_bytes = decode_snapshot_bytes(&creds_raw)?;
            serde_json::from_slice(&creds_bytes).context("Kimi 凭据解析失败")?
        }
    };
    let email = creds
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let base_url = zero_copy_kimi_base_url(payload, &state.config.user_home)
        .or_else(|| {
            payload
                .files
                .get(KIMI_CONFIG_KEY)
                .and_then(|raw| kimi_managed_base_url_from_config(raw))
        })
        .unwrap_or_else(|| KIMI_USAGE_DEFAULT_BASE_URL.to_string());
    let usage_url = format!(
        "{}/usages",
        base_url.trim().trim_end_matches('/')
    );
    let http = state.oauth.http_client();
    let send_request = |token: String| {
        let usage_url = usage_url.clone();
        async move {
            http.get(&usage_url)
                .bearer_auth(token)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
        }
    };

    let Some(access_token) = creds
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(unsupported(updated_at));
    };
    let mut resp = match send_request(access_token.clone()).await {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
    };

    // 401: force one OAuth refresh and retry exactly once with the new token.
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        if let Err(e) = ensure_fresh_oauth_payload(state, row, payload, true).await {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi token 已失效且自动刷新失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
        // D-017 零拷贝卡：刷新结果原子回写在账号目录文件里，重新磁盘直读；
        // 存量快照卡则从回写后的 payload 副本里取新 token。
        let refreshed_tok =
            zero_copy_live_json(AgentKind::Kimi, payload, &state.config.user_home).and_then(|v| {
                v.get("access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        let new_token = match refreshed_tok {
            Some(token) => Some(token),
            None => {
                let Some(creds_key) = pick_kimi_credentials_key(payload) else {
                    return Ok(unsupported(updated_at));
                };
                let refreshed_raw = payload.files.get(creds_key).cloned().unwrap_or_default();
                let Ok(refreshed_bytes) = decode_snapshot_bytes(&refreshed_raw) else {
                    return Ok(unsupported(updated_at));
                };
                let Ok(refreshed) = serde_json::from_slice::<Value>(&refreshed_bytes) else {
                    return Ok(unsupported(updated_at));
                };
                refreshed
                    .get("access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }
        };
        let Some(new_token) = new_token else {
            return Ok(unsupported(updated_at));
        };
        resp = match send_request(new_token).await {
            Ok(r) => r,
            Err(e) => {
                return Ok(QuotaSnapshot {
                    supported: true,
                    plan_tier: None,
                    account_email: email,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(format!(
                        "Kimi 配额请求失败: {}",
                        sanitize_vendor_error_text(&e.to_string(), &access_token)
                    )),
                    updated_at,
                });
            }
        };
    }

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, &access_token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Kimi 配额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let usage_json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_kimi_code_usage_quota(&usage_json, email, updated_at))
}

/// Mirror of the official Kimi CLI `parseQuotaEntry` numeric coercion: a
/// finite JSON number or a numeric string.
fn kimi_ratio_value(raw: Option<&Value>) -> Option<f64> {
    let val = raw?;
    match val {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

/// Mirror of the official `intValue`: finite JSON number or numeric string,
/// truncated toward zero.
fn kimi_int_value(raw: Option<&Value>) -> Option<i64> {
    kimi_ratio_value(raw).map(|n| n.trunc() as i64)
}

/// Official `fixedPointToCents`: wallet amounts are fixed-point micro-cents
/// (cents * 1e6); positive sub-cent balances round up to 1 cent.
fn kimi_fixed_point_to_cents(value: i64) -> i64 {
    let cents = value as f64 / 1_000_000.0;
    if cents > 0.0 && cents < 1.0 {
        1
    } else {
        cents.round() as i64
    }
}

fn kimi_format_money(cents: i64, currency: &str) -> String {
    format!("{currency} {:.2}", cents as f64 / 100.0)
}

/// Parse the official Kimi Code `GET {base_url}/usages` payload (wire shape
/// confirmed from the kimi CLI 2.8.1 sources): `usages.{limit_5h, limit_7d,
/// limit_month_total, limit_month_code}` entries (`{used_ratio, reset_time}`),
/// the `boosterWallet` booster-package balance, and an optional
/// `user.membership.level`. When no `usages` entry parses, a legacy top-level
/// `limits[]` array is consulted as a fallback. The endpoint carries no
/// membership info by default, so `plan_tier` stays `None` unless
/// `user.membership.level` is present — never invented.
pub fn parse_kimi_code_usage_quota(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let Some(obj) = val.as_object() else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Kimi usages 响应不是 JSON 对象".to_string()),
            updated_at,
        };
    };
    let plan_tier = obj
        .get("user")
        .and_then(|u| u.get("membership"))
        .and_then(|m| m.get("level"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let entry_window = |id: &str, label: &str, raw: Option<&Value>| -> Option<QuotaWindow> {
        let raw = raw?.as_object()?;
        let used = kimi_ratio_value(raw.get("used_ratio")).or_else(|| kimi_ratio_value(raw.get("usedRatio")))?;
        let remaining = ((1.0 - used) * 100.0).round().clamp(0.0, 100.0) as i32;
        let reset_at = raw
            .get("reset_time")
            .or_else(|| raw.get("resetAt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent: remaining,
            reset_at,
            detail: None,
        })
    };

    let mut windows = Vec::new();
    let mut parsed_usage_count = 0usize;
    if let Some(usages) = obj.get("usages").and_then(Value::as_object) {
        for (id, label, key) in [
            ("kimi_5h", "5 小时额度", "limit_5h"),
            ("kimi_7d", "7 天额度", "limit_7d"),
            ("kimi_month_total", "月度总额度", "limit_month_total"),
            ("kimi_month_code", "月度 Code 额度", "limit_month_code"),
        ] {
            if let Some(window) = entry_window(id, label, usages.get(key)) {
                windows.push(window);
                parsed_usage_count += 1;
            }
        }
    }

    // Fallback: legacy top-level limits[] when the usages map yields nothing.
    if parsed_usage_count == 0 {
        if let Some(limits) = obj.get("limits").and_then(Value::as_array) {
            for (idx, item) in limits.iter().enumerate() {
                let Some(entry) = item.as_object() else {
                    continue;
                };
                let used = kimi_ratio_value(entry.get("used_ratio"))
                    .or_else(|| kimi_ratio_value(entry.get("usedRatio")))
                    .or_else(|| kimi_ratio_value(entry.get("remaining")))
                    .or_else(|| kimi_ratio_value(entry.get("remainingFraction")));
                let Some(used) = used else {
                    continue;
                };
                let id = entry
                    .get("window")
                    .or_else(|| entry.get("type"))
                    .or_else(|| entry.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("kimi_{s}"))
                    .unwrap_or_else(|| format!("kimi_limit_{}", idx + 1));
                let label = entry
                    .get("label")
                    .or_else(|| entry.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Kimi 额度 #{}", idx + 1));
                let remaining = ((1.0 - used) * 100.0).round().clamp(0.0, 100.0) as i32;
                let reset_at = entry
                    .get("reset_time")
                    .or_else(|| entry.get("resetAt"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                windows.push(QuotaWindow {
                    id,
                    label,
                    group: None,
                    remaining_percent: remaining,
                    reset_at,
                    detail: None,
                });
            }
        }
    }

    // Booster wallet (加油包): mirrors the official parseBoosterWallet — only
    // BOOSTER-type balances with a positive amount become a window.
    if let Some(wallet) = obj.get("boosterWallet").and_then(Value::as_object) {
        let balance = wallet.get("balance").and_then(Value::as_object).filter(|b| {
            b.get("type").and_then(Value::as_str) == Some("BOOSTER")
        });
        if let Some(balance) = balance {
            let amount_raw = kimi_int_value(balance.get("amount")).filter(|v| *v > 0);
            if let Some(amount_raw) = amount_raw {
                let total_cents = kimi_fixed_point_to_cents(amount_raw);
                let balance_cents = kimi_int_value(balance.get("amountLeft"))
                    .map(kimi_fixed_point_to_cents)
                    .unwrap_or(0);
                let currency = wallet
                    .get("monthlyChargeLimit")
                    .and_then(|m| m.get("currency"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        wallet
                            .get("monthlyUsed")
                            .and_then(|m| m.get("currency"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or("USD");
                let mut detail = format!(
                    "剩余 {} / {}",
                    kimi_format_money(balance_cents, currency),
                    kimi_format_money(total_cents, currency)
                );
                if wallet.get("monthlyChargeLimitEnabled").and_then(Value::as_bool) == Some(true)
                {
                    let limit_cents = kimi_int_value(
                        wallet
                            .get("monthlyChargeLimit")
                            .and_then(|m| m.get("priceInCents")),
                    )
                    .unwrap_or(0);
                    let used_cents = kimi_int_value(
                        wallet.get("monthlyUsed").and_then(|m| m.get("priceInCents")),
                    )
                    .unwrap_or(0);
                    detail.push_str(&format!(
                        " · 月充值上限已启用 {}（已用 {}）",
                        kimi_format_money(limit_cents, currency),
                        kimi_format_money(used_cents, currency)
                    ));
                }
                let remaining_percent = if total_cents > 0 {
                    ((balance_cents as f64 / total_cents as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as i32
                } else {
                    0
                };
                windows.push(QuotaWindow {
                    id: "kimi_booster".to_string(),
                    label: "加油包余额".to_string(),
                    group: None,
                    remaining_percent,
                    reset_at: None,
                    detail: Some(detail),
                });
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

/// Purely on-demand quota fetch for a single profile. Never polls in background.
pub async fn fetch_profile_quota(state: &AppState, row: &ProfileRow) -> Result<QuotaSnapshot> {
    fetch_profile_quota_inner(state, row, None).await
}

/// 单测专用入口：完整单卡额度查询并允许注入 OpenCode Go usage URL override，
/// 使 I-173 的 LiveSnapshot 复用同库 Go key 路径可用本地 loopback mock 100% 离线实证。
#[cfg(test)]
async fn fetch_quota_for_profile_with_overrides(
    state: &AppState,
    row: &ProfileRow,
    opencode_go_url_override: Option<&str>,
) -> Result<QuotaSnapshot> {
    fetch_profile_quota_inner(state, row, opencode_go_url_override).await
}

async fn fetch_profile_quota_inner(
    state: &AppState,
    row: &ProfileRow,
    opencode_go_url_override: Option<&str>,
) -> Result<QuotaSnapshot> {
    // Antigravity short-circuit: must fire before any OAuth refresh or network
    // call so the Google internal quota endpoints are never touched. D1 (T307):
    // the snapshot comes from the official `agy usage --json` CLI; deterministic
    // pre-check failures (legacy card, not logged in, missing agy) come back as
    // supported=false snapshots.
    if row.summary.agent == AgentKind::Antigravity {
        return crate::agy_usage::query_profile_quota_via_cli(state, row).await;
    }
    let encoded =
        std::str::from_utf8(&row.encrypted_payload).context("corrupted encrypted payload utf8")?;
    let mut payload = state
        .crypto
        .decrypt_json::<SecretPayload>(encoded)
        .context("failed to decrypt profile payload")?;

    let updated_at = Utc::now().to_rfc3339();

    match ensure_fresh_oauth_payload(state, row, &mut payload, false).await {
        Ok(true) => {
            // D-017 接缝：零拷贝卡（含 `__HOST_DEFAULT__` 哨兵）刷新后必须经
            // panel-home 感知分发检查账号目录活凭据，而非旧 `check_payload`
            // 误写陈旧快照检查结果；非 D-017 平台在分发内部原样回落，语义不变。
            let check = crate::api::profiles::check_payload_with_panel_home(
                row.summary.agent,
                &payload,
                &state.config.user_home,
            );
            let _ = state.db.update_check_result(
                &row.summary.id,
                &check.checked_at,
                &check.status,
                &check.message,
            );
        }
        Ok(false) => {}
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Token 自动续期失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), "")
                )),
                updated_at,
            });
        }
    }

    // Stage 024 (S3): third-party API-key profiles query vendor balance/quota endpoints
    // directly before entering any agent OAuth quota branch; Zcode keeps its legacy
    // OAuth/Billing flow completely untouched.
    if row.summary.auth_kind == AuthKind::ApiKey && row.summary.agent != AgentKind::Zcode {
        let has_api_key = payload
            .api_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        if has_api_key {
            return match opencode_go_url_override {
                Some(_) => {
                    fetch_api_vendor_quota_inner(
                        state.oauth.http_client(),
                        row,
                        &payload,
                        updated_at,
                        opencode_go_url_override,
                    )
                    .await
                }
                None => {
                    fetch_api_vendor_quota(state.oauth.http_client(), row, &payload, updated_at)
                        .await
                }
            };
        }
    }

    match row.summary.agent {
        // Antigravity never reaches this match: it is short-circuited above
        // before any payload decryption or OAuth refresh.
        AgentKind::Codex => {
            fetch_codex_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        // I-094：Claude 官方订阅卡（非 ApiKey）额度走原生 statusLine
        // `rate_limits` 纯本地读盘通道（062 S3：零网络/零刷新/零回写）；
        // 第三方 ApiKey 卡已在上方分支照常路由到厂商余额端点。
        AgentKind::Claude => Ok(read_claude_statusline_quota(
            &state.config.user_home,
            &payload,
            updated_at,
        )),
        AgentKind::Gemini => Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("Gemini CLI".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Gemini CLI 暂未提供官方配额查询接口".to_string()),
            updated_at,
        }),
        AgentKind::Copilot => {
            fetch_copilot_quota(state.oauth.http_client(), row, &payload, updated_at).await
        }
        AgentKind::Grok => {
            fetch_grok_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        AgentKind::Kimi => fetch_kimi_quota(state, row, &mut payload, updated_at).await,
        AgentKind::Zcode => {
            fetch_zcode_quota(
                state.oauth.http_client(),
                &state.config.user_home,
                row,
                &payload,
                updated_at,
            )
            .await
        }
        AgentKind::Opencode => {
            // Imported OpenCode LiveSnapshot profiles pointing to an OpenCode Go endpoint
            // carry an extracted api_key + base_url from opencode.json and can query Go quota.
            let has_api_key = payload
                .api_key
                .as_deref()
                .map(str::trim)
                .is_some_and(|k| !k.is_empty());
            if has_api_key
                && resolve_api_vendor_quota_target(row, &payload)
                    == Some(ApiVendorQuotaTarget::OpenCodeGo)
            {
                return fetch_api_vendor_quota_inner(
                    state.oauth.http_client(),
                    row,
                    &payload,
                    updated_at,
                    opencode_go_url_override,
                )
                .await;
            }
            // I-173 方案 ②：`opencode 2.x` 导入的 `OpenCode-live` 快照卡没有
            // Go `base_url`，自身也从不携带 Go key。复用同保险库内 OpenCode Go
            // API 档案的 key 实时查询 Go 用量：零凭据复制、零凭据改写、零回写。
            if row.summary.auth_kind == AuthKind::LiveSnapshot {
                if let Some((api_key, _source_profile_name)) =
                    find_linked_opencode_go_api_key(state, &row.summary.id)
                {
                    let mut snapshot = match opencode_go_url_override {
                        Some(url) => {
                            fetch_opencode_go_vendor_quota_at(
                                state.oauth.http_client(),
                                url,
                                &api_key,
                                updated_at,
                            )
                            .await?
                        }
                        None => {
                            fetch_opencode_go_vendor_quota(
                                state.oauth.http_client(),
                                &api_key,
                                updated_at,
                            )
                            .await?
                        }
                    };
                    // 保留 Go 计划标识与三窗口额度（5 小时 / 7 天 / 月度）；
                    // 绝不携带 key 或邮箱（解析端已固定 account_email=None）。
                    if snapshot.plan_tier.is_none() {
                        snapshot.plan_tier = Some("Go".to_string());
                    }
                    return Ok(snapshot);
                }
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("Go".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(
                        "该平台主要使用 API Key 或暂未开放统一远程配额接口（未在面板中找到可用的 OpenCode Go API 档案）"
                            .to_string(),
                    ),
                    updated_at,
                });
            }
            Ok(QuotaSnapshot {
                supported: false,
                plan_tier: Some(row.summary.agent.as_str().to_string()),
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some("该平台主要使用 API Key 或暂未开放统一远程配额接口".to_string()),
                updated_at,
            })
        }
        AgentKind::Antigravity
        | AgentKind::Devin
        | AgentKind::Muse
        | AgentKind::Pi
        | AgentKind::Omp => Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some(row.summary.agent.as_str().to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("该平台主要使用 API Key 或暂未开放统一远程配额接口".to_string()),
            updated_at,
        }),
    }
}

/// 本地 base64url 解码 JWT payload（复刻 oauth.rs `decode_jwt_payload_json`
/// 的解码路径：恰好三段、payload 兼容带/不带 padding；零网络、零验签）。
fn decode_codex_jwt_payload_json(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Codex JWT 计划等级兜底（阶段 040 S1）：纯本地解码 JWT payload，读取
/// `["https://api.openai.com/auth"]["chatgpt_plan_type"]` 或顶层
/// `chatgpt_plan_type` / `plan_type`，经 `format_plan_tier` 归一化。
/// 解码顺序 access_token 先、id_token 后，与 `extract_codex_identity`
/// 读取 auth claim 的顺序一致。
fn extract_codex_jwt_plan_tier(id_token: &str, access_token: &str) -> Option<String> {
    let payload = decode_codex_jwt_payload_json(access_token)
        .or_else(|| decode_codex_jwt_payload_json(id_token))?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_plan_type"))
        .or_else(|| payload.get("chatgpt_plan_type"))
        .or_else(|| payload.get("plan_type"))
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty())
}

async fn fetch_codex_quota(
    http: &reqwest::Client,
    user_home: &Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    if row.summary.auth_kind == AuthKind::ApiKey {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
            updated_at,
        });
    }

    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，零依赖 SQLite 陈旧副本。
    let disk_bytes = zero_copy_live_file(AgentKind::Codex, payload, user_home)
        .and_then(|path| std::fs::read(path).ok())
        .filter(|bytes| !bytes.is_empty());
    let bytes: Vec<u8> = match disk_bytes {
        Some(bytes) => bytes,
        None => {
            let Some(auth_raw) = payload.files.get(CODEX_AUTH_KEY) else {
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("API Key".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
                    updated_at,
                });
            };
            decode_snapshot_bytes(auth_raw)?
        }
    };

    let val: Value = serde_json::from_slice(&bytes).context("Codex auth.json 解析失败")?;
    let access_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(access_token) = access_token else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
            updated_at,
        });
    };

    let id_token = val
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (jwt_email, jwt_account_id) = extract_codex_identity(id_token, access_token);
    let email = jwt_email.or_else(|| CodexProvider::extract_hint_from_auth(&bytes));
    let account_id = val
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(jwt_account_id);

    let mut req = http
        .get(CODEX_USAGE_URL)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(ref acc_id) = account_id {
        req = req.header("ChatGPT-Account-Id", acc_id);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Codex 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), access_token)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, access_token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Codex 配额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let usage_json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Codex 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), access_token)
                )),
                updated_at,
            });
        }
    };

    let mut snap = parse_codex_usage(&usage_json, email, updated_at);
    if snap.plan_tier.is_none() {
        // 阶段 040 S1：usage 接口缺 plan_type 时，本地解 JWT 兜底，零网络。
        snap.plan_tier = extract_codex_jwt_plan_tier(id_token, access_token);
    }
    Ok(snap)
}

/// Claude OAuth 账户计划档位归一化（纯本地解析）：优先 `rateLimitTier`
/// （保 Max 5x/20x 档位精度），缺省或为空再回落 `subscriptionType`。
/// 062 S3 起由 statusLine 额度读盘的生产路径复用（不再 test-only）。
/// 077 I-110：`rateLimitTier` 归一化后为无意义泛指占位（小写比较
/// `"ai"`/`"default"`，如 Pro 套餐的 `default_claude_ai`）时跳过并继续
/// 回落 `subscriptionType`；`default_claude_max_5x/20x` 等精度档严格保留
/// 既有优先级；两键皆缺/皆泛指时返回 `None`（绝不返回 `"Ai"`）。
fn extract_claude_plan_tier(oauth: &Value) -> Option<String> {
    let is_generic_placeholder = |tier: &str| {
        matches!(
            tier.to_ascii_lowercase().as_str(),
            "" | "ai" | "default"
        )
    };
    let rate_limit_tier = oauth
        .get("rateLimitTier")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !is_generic_placeholder(s));
    if let Some(tier) = rate_limit_tier {
        return Some(tier);
    }
    oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty())
}

// ---------------- 062 S3：Claude 原生 statusLine `rate_limits` 纯本地读盘通道 ----------------
// I-094 红线保持：Claude 官方订阅卡的面板伪造查额链路已彻底拆除，额度改为
// 读 Claude Code 原生 statusLine 推送并经钩子脚本落盘的本地读数；零网络请求、
// 零 OAuth 刷新、零 DB 密文回写。第三方 `AuthKind::ApiKey` 卡（BigModel/Kimi/
// DeepSeek 等）在 `fetch_profile_quota` 的 ApiKey 分支先行路由，不受此通道影响。

/// 静默读取 JSON 文件：不存在/不可读/坏 JSON 一律返回 `None`
/// （绝不报错、绝不写入）。
fn read_json_if_exists(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// statusLine `resets_at` → RFC3339：epoch 秒（数值或数字字符串）转
/// RFC3339；已是 RFC3339 字符串原样保留；其余返回 `None`。
fn parse_statusline_reset_at(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(secs) = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
    {
        return DateTime::<Utc>::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339());
    }
    if let Some(text) = value.as_str() {
        if DateTime::parse_from_rfc3339(text).is_ok() {
            return Some(text.to_string());
        }
    }
    None
}

/// 解析 Claude 原生 statusLine payload 的 `rate_limits.{five_hour,seven_day}`：
/// 仅收录含合法有限数值 `used_percentage` 的窗口，且
/// `remaining_percent = (100.0 - used).clamp(0.0, 100.0)`、`resets_at`
/// 转 RFC3339；零网络。
fn parse_claude_statusline_rate_limits(val: &Value) -> Vec<QuotaWindow> {
    let mut windows = Vec::new();
    let Some(limits) = val.get("rate_limits") else {
        return windows;
    };
    for (id, label) in [("five_hour", "5 小时窗口"), ("seven_day", "7 天窗口")] {
        let Some(entry) = limits.get(id) else {
            continue;
        };
        let Some(used) = entry.get("used_percentage").and_then(Value::as_f64) else {
            continue;
        };
        if !used.is_finite() {
            continue;
        }
        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent: ((100.0 - used).clamp(0.0, 100.0)).round() as i32,
            reset_at: parse_statusline_reset_at(entry.get("resets_at")),
            detail: None,
        });
    }
    windows
}

/// 来源读数 + 窗口解析齐全时的快照构造；空窗口返回 `None`（继续下一来源）。
fn statusline_snapshot_from_windows(
    windows: Vec<QuotaWindow>,
    plan_tier: Option<String>,
    account_email: Option<String>,
    updated_at: String,
) -> Option<QuotaSnapshot> {
    if windows.is_empty() {
        return None;
    }
    Some(QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    })
}

/// 来源 2 的严格账号归属守卫：判定是否采纳宿主机 herdr statusline 读数。
/// 独立副号必须本号 UUID 存在且与 herdr 记录完全一致（绝不误吃宿主或其他
/// 账号的读数）；宿主主号两侧均有值必须相等，任一侧缺值放行。
fn herdr_statusline_belongs_to_account(
    is_host_default: bool,
    local_uuid: Option<&str>,
    herdr_acct_id: Option<&str>,
) -> bool {
    if is_host_default {
        match (local_uuid, herdr_acct_id) {
            (Some(uuid), Some(id)) => uuid == id,
            _ => true,
        }
    } else {
        local_uuid.is_some() && herdr_acct_id.is_some() && herdr_acct_id == local_uuid
    }
}

/// Claude 官方订阅卡（非 ApiKey）额度快照：纯同步本地读盘两级来源
/// ① 钩子脚本落盘的 `<account_dir>/codinghub-rate-limits.json`；
/// ② 宿主机 `<user_home>/.herdr/statusline-last.json`（严格账号归属守卫防
/// 跨号串读）。两来源均无有效窗口时返回 `supported: true` + 空窗口的
/// 零网络引导文案。
fn read_claude_statusline_quota(
    user_home: &Path,
    payload: &SecretPayload,
    updated_at: String,
) -> QuotaSnapshot {
    // 1. 解析账号目录：D-017 零拷贝卡用绑定目录；存量非零拷贝卡回退宿主
    //    `~/.claude` 并按宿主主号处理。
    let (account_dir, is_host_default) =
        match account_dirs::resolve_account_dir(AgentKind::Claude, payload, user_home) {
            Some(Ok((dir, is_host_default))) => (dir, is_host_default),
            _ => (user_home.join(".claude"), true),
        };

    // 2. 只读解析账号身份：`.claude.json` 的 oauthAccount（UUID + 邮箱）与
    //    `.credentials.json` 的 claudeAiOauth（计划档位）。任何缺失/坏 JSON
    //    静默回退 None，绝不报错、绝不写入。
    let claude_json = read_json_if_exists(&account_dir.join(".claude.json"));
    let local_uuid = claude_json
        .as_ref()
        .and_then(|v| v.pointer("/oauthAccount/accountUuid"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let mut account_email = claude_json
        .as_ref()
        .and_then(|v| v.pointer("/oauthAccount/emailAddress"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan_tier = read_json_if_exists(&account_dir.join(".credentials.json"))
        .and_then(|v| v.get("claudeAiOauth").cloned())
        .and_then(|oauth| extract_claude_plan_tier(&oauth));

    // 3. 来源 1：账号目录内的钩子落盘读数（每账号物理隔离，直接采纳）。
    if let Some(val) = read_json_if_exists(&account_dir.join("codinghub-rate-limits.json")) {
        if let Some(snap) = statusline_snapshot_from_windows(
            parse_claude_statusline_rate_limits(&val),
            plan_tier.clone(),
            account_email.clone(),
            updated_at.clone(),
        ) {
            return snap;
        }
    }

    // 4. 来源 2：宿主机 herdr statusline 落盘读数 + 严格账号归属守卫。
    if let Some(val) = read_json_if_exists(&user_home.join(".herdr/statusline-last.json")) {
        let herdr_acct_id = val.pointer("/_herdr/account/id").and_then(Value::as_str);
        let herdr_acct_label = val
            .pointer("/_herdr/account/label")
            .and_then(Value::as_str);
        if herdr_statusline_belongs_to_account(is_host_default, local_uuid.as_deref(), herdr_acct_id)
        {
            if is_host_default && account_email.is_none() {
                if let Some(label) = herdr_acct_label {
                    account_email = Some(label.to_string());
                }
            }
            if let Some(snap) = statusline_snapshot_from_windows(
                parse_claude_statusline_rate_limits(&val),
                plan_tier.clone(),
                account_email.clone(),
                updated_at.clone(),
            ) {
                return snap;
            }
        }
    }

    // 5. 两来源均无有效窗口：友好零网络引导快照（绝不报错、绝不刷额度）。
    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some(
            "尚未采集到 Claude Code 原生 statusLine 额度推送（零网络/零风控）：请在原版 claude CLI 中完成至少 1 轮对话后再刷新"
                .to_string(),
        ),
        updated_at,
    }
}

async fn fetch_copilot_quota(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let mut email = None;
    let token = if let Some(raw) = payload.files.get(COPILOT_OAUTH_KEY) {
        let bytes = decode_snapshot_bytes(raw)?;
        let val: Value =
            serde_json::from_slice(&bytes).context("Copilot oauth_token.json 解析失败")?;
        email = val
            .get("email")
            .or_else(|| val.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string);
        CopilotProvider::extract_token_from_oauth(&val)
    } else if let Some(raw) = payload.files.get(COPILOT_CONFIG_KEY) {
        let bytes = decode_snapshot_bytes(raw)?;
        let val: Value = serde_json::from_slice(&bytes).context("Copilot config.json 解析失败")?;
        CopilotProvider::extract_token_from_config(&val)
    } else {
        payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    if email.is_none() {
        email = row.summary.credential_hint.clone();
    }

    let Some(token) = token else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("配置快照".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("当前 Profile 不含 GitHub Copilot OAuth Token，无法查询配额".to_string()),
            updated_at,
        });
    };

    let resp = match http
        .get(COPILOT_USER_URL)
        .header(reqwest::header::AUTHORIZATION, format!("token {token}"))
        .header(reqwest::header::ACCEPT, "application/json")
        .header("Editor-Version", "vscode/1.99.0")
        .header("Editor-Plugin-Version", "copilot-chat/0.26.7")
        .header(reqwest::header::USER_AGENT, "GitHubCopilotChat/0.26.7")
        .header("X-Github-Api-Version", "2025-04-01")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Copilot 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, &token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Copilot 配额查询失败 ({status}): {safe_body}"
            )),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Copilot 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_copilot_quota_response(&val, email, updated_at))
}

async fn fetch_grok_quota(
    http: &reqwest::Client,
    user_home: &Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    if row.summary.auth_kind == AuthKind::ApiKey {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 Grok 订阅配额".to_string()),
            updated_at,
        });
    }

    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，零依赖 SQLite 陈旧副本。
    let disk_bytes = zero_copy_live_file(AgentKind::Grok, payload, user_home)
        .and_then(|path| std::fs::read(path).ok())
        .filter(|bytes| !bytes.is_empty());
    let bytes: Vec<u8> = match disk_bytes {
        Some(bytes) => bytes,
        None => {
            let Some(auth_raw) = payload.files.get(GROK_AUTH_KEY) else {
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("API 预设".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some("当前 Profile 不含 Grok OAuth auth.json，无法查询配额".to_string()),
                    updated_at,
                });
            };
            decode_snapshot_bytes(auth_raw)?
        }
    };

    let val: Value = serde_json::from_slice(&bytes).context("Grok auth.json 解析失败")?;
    let email = GrokProvider::find_auth_entry(&val)
        .and_then(|e| e.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| row.summary.credential_hint.clone());

    let Some(access_token) = GrokProvider::extract_access_token(&val) else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(
                "当前 Profile 不含 Grok OAuth access_token（API Key 模式不支持远程配额查询）"
                    .to_string(),
            ),
            updated_at,
        });
    };

    let billing_resp = http
        .get(GROK_BILLING_URL)
        .bearer_auth(&access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await;

    let user_resp = http
        .get(GROK_USER_URL)
        .bearer_auth(&access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await;

    let mut billing_json: Option<Value> = None;
    let mut user_json: Option<Value> = None;
    let mut first_err: Option<(bool, String)> = None;

    match billing_resp {
        Ok(r) if r.status().is_success() => {
            let text = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            billing_json = serde_json::from_str(&text).ok();
        }
        Ok(r) => {
            let st = r.status();
            let body = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            let safe_body = sanitize_vendor_error_text(&body, &access_token);
            first_err = Some((
                st.as_u16() == 403,
                format!("Grok 配额查询失败 ({st}): {safe_body}"),
            ));
        }
        Err(e) => {
            first_err = Some((
                false,
                format!(
                    "Grok 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                ),
            ));
        }
    }

    match user_resp {
        Ok(r) if r.status().is_success() => {
            let text = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            user_json = serde_json::from_str(&text).ok();
        }
        Ok(r) if first_err.is_none() => {
            let st = r.status();
            let body = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            let safe_body = sanitize_vendor_error_text(&body, &access_token);
            first_err = Some((
                st.as_u16() == 403,
                format!("Grok 用户信息查询失败 ({st}): {safe_body}"),
            ));
        }
        Err(e) if first_err.is_none() => {
            first_err = Some((
                false,
                format!(
                    "Grok 用户信息请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                ),
            ));
        }
        _ => {}
    }

    if billing_json.is_none() && user_json.is_none() {
        let (is_forbidden, err_msg) =
            first_err.unwrap_or_else(|| (false, "Grok 配额查询失败".to_string()));
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden,
            error: Some(err_msg),
            updated_at,
        });
    }

    Ok(parse_grok_quota_response(
        user_json.as_ref(),
        billing_json.as_ref(),
        email,
        updated_at,
    ))
}

async fn fetch_zcode_quota(
    http: &reqwest::Client,
    user_home: &std::path::Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let secret_bytes = ZcodeProvider::decode_secret_from_payload(payload).or_else(|| {
        std::fs::read(
            user_home
                .join(".zcode")
                .join("v2")
                .join("credential-secret"),
        )
        .ok()
    });

    let mut decrypted_val: Option<Value> = None;
    let mut email: Option<String> = row
        .summary
        .credential_hint
        .clone()
        .filter(|h| !h.contains("加密凭据快照"));

    if let Some(creds_raw) = payload.files.get(ZCODE_CREDENTIALS_KEY) {
        let bytes = decode_snapshot_bytes(creds_raw)?;
        let raw_val: Value =
            serde_json::from_slice(&bytes).context("ZCode credentials.json 解析失败")?;
        if let Some(hint) = ZcodeProvider::extract_hint_from_credentials_with_secret(
            &bytes,
            secret_bytes.as_deref(),
        )
        .filter(|h| !h.contains("加密凭据快照"))
        {
            email = Some(hint);
        }
        decrypted_val = Some(ZcodeProvider::decrypt_credentials_value(
            &raw_val,
            secret_bytes.as_deref(),
        ));
    }

    // 1. Prefer BigModel / Z.AI Coding Plan quota endpoint (/api/monitor/usage/quota/limit)
    //    using decrypted OAuth access token or configured BigModel/Z.AI API key.
    let coding_plan_auth: Option<(String, String, bool)> = decrypted_val
        .as_ref()
        .and_then(ZcodeProvider::extract_oauth_access_token)
        .map(|(provider, tok)| (provider, tok, true))
        .or_else(|| {
            payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|k| {
                    let provider = if payload
                        .base_url
                        .as_deref()
                        .is_some_and(|u| u.contains("api.z.ai"))
                    {
                        "zai".to_string()
                    } else {
                        "bigmodel".to_string()
                    };
                    (provider, k.to_string(), false)
                })
        });

    let mut coding_plan_err: Option<String> = None;
    if let Some((provider, token, use_bearer)) = coding_plan_auth {
        let url = if provider == "zai" {
            ZAI_QUOTA_URL
        } else {
            BIGMODEL_QUOTA_URL
        };
        let token_for_error = token.clone();
        let auth_hdr = if use_bearer {
            format!("Bearer {token}")
        } else {
            token
        };
        match http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, auth_hdr)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let response_text =
                    read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
                        .await
                        .unwrap_or_default();
                if let Ok(quota_json) = serde_json::from_str::<Value>(&response_text) {
                    let snap = parse_bigmodel_coding_plan_quota(
                        &quota_json,
                        &provider,
                        email.clone(),
                        updated_at.clone(),
                    );
                    if snap.error.is_none()
                        && (!snap.windows.is_empty() || snap.plan_tier.is_some())
                    {
                        return Ok(snap);
                    }
                    coding_plan_err = snap.error;
                }
            }
            Ok(resp) => {
                let st = resp.status();
                let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
                    .await
                    .unwrap_or_default();
                let safe_body = sanitize_vendor_error_text(&body, &token_for_error);
                coding_plan_err =
                    Some(format!("Coding Plan 配额查询失败 ({st}): {safe_body}"));
            }
            Err(e) => {
                coding_plan_err = Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token_for_error)
                ));
            }
        }
    }

    // 2. Fall back to ZCode Start Plan billing/balance (requires X-Device-Mid header).
    let Some(val) = decrypted_val else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: coding_plan_err.or_else(|| {
                Some(
                    "当前 Profile 不含 ZCode OAuth 凭据（v2/credentials.json），无法查询远程配额"
                        .to_string(),
                )
            }),
            updated_at,
        });
    };

    let Some(jwt) = ZcodeProvider::extract_plaintext_jwt(&val) else {
        if ZcodeProvider::has_encrypted_credentials(&val) {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: Some("ZCode 加密快照".to_string()),
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some("本机 ZCode 快照为加密格式且未找到对应 v2/credential-secret 密钥，无法解密查询远程配额".to_string()),
                updated_at,
            });
        }
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: coding_plan_err.or_else(|| {
                Some("ZCode 凭据缺少有效 OAuth Token / JWT，无法查询远程配额".to_string())
            }),
            updated_at,
        });
    };

    let device_mid = ZcodeProvider::extract_device_mid(payload, Some(user_home));
    let resp = match http
        .get(ZCODE_BILLING_URL)
        .bearer_auth(&jwt)
        .header("X-Device-Mid", device_mid)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "ZCode 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &jwt)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, &jwt);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("ZCode 配额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let balance_json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "ZCode 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &jwt)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_zcode_quota_response(&balance_json, email, updated_at))
}

/// Test-only since D-015: the remote Google quota probe was removed; the pure
/// tier normalization below survives solely for the `parse_antigravity_quota`
/// unit tests (regression baseline).
#[cfg(test)]
fn normalize_antigravity_tier(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "g1-ultra-tier" || lower.contains("ultra") {
        "Ultra".to_string()
    } else if lower == "g1-pro-tier" || lower.contains("pro") {
        "Pro".to_string()
    } else if lower.contains("free") {
        "Free".to_string()
    } else {
        raw.trim().to_string()
    }
}

/// 阶段 040 S1：五家套餐等级统一归一化（Codex/Claude/BigModel/Z.AI/ZCode，
/// Copilot/Grok 同函数共用）。先 `trim()`（空返空），循环剥厂商/内部前缀
/// （忽略大小写），剩余部分小写归一后按契约 S1-① 表映射规范短名；未命中
/// 显式映射表的其余非空值走 `title_case` 兑底（C018 规则 1）。
fn format_plan_tier(raw: &str) -> String {
    const STRIP_PREFIXES: [&str; 11] = [
        "google one ai ",
        "google ai ",
        "bigmodel ",
        "z.ai ",
        "zai ",
        "zcode ",
        "coding plan ",
        "default_claude_",
        "claude_",
        "chatgpt_",
        "level_",
    ];
    let mut rest = raw.trim().to_string();
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(prefix) = STRIP_PREFIXES.iter().find(|p| lower.starts_with(**p)) else {
            break;
        };
        rest = rest[prefix.len()..].trim().to_string();
    }
    if rest.is_empty() {
        return String::new();
    }
    let lower = rest.to_ascii_lowercase();
    match lower.as_str() {
        "free" => "Free".to_string(),
        "go" => "Go".to_string(),
        "lite" => "Lite".to_string(),
        "plus" => "Plus".to_string(),
        "pro" => "Pro".to_string(),
        "pro100" | "pro_100" | "pro-100" | "pro 100" => "Pro 100".to_string(),
        "pro200" | "pro_200" | "pro-200" | "pro 200" => "Pro 200".to_string(),
        "pro500" | "pro_500" | "pro-500" | "pro 500" => "Pro 500".to_string(),
        "max" => "Max".to_string(),
        "max_5x" | "max-5x" | "max5x" | "max 5x" => "Max 5x".to_string(),
        "max_20x" | "max-20x" | "max20x" | "max 20x" => "Max 20x".to_string(),
        "ultra" => "Ultra".to_string(),
        "team" => "Team".to_string(),
        "business" => "Business".to_string(),
        "enterprise" => "Enterprise".to_string(),
        "edu" => "Edu".to_string(),
        other if other.starts_with("ultra ") => {
            // `ultra ` 开头：尾缀保留大写容量单位（ultra 10tb → Ultra 10TB）。
            let suffix = rest["ultra ".len()..].trim().to_ascii_uppercase();
            format!("Ultra {suffix}")
        }
        _ => title_case(&rest),
    }
}

/// C018 规则 1 的 Title Case 兑底（与前端 `normalizePlanTierLabel` 一致）：
/// `_` 转空格并折叠空白；仅当单词为全小写或全大写时转首字母大写
/// （`individual` → Individual、`ALLEGRETTO` → Allegretto），混合大小写词
/// （`SuperGrok`）原样保留不降格。
fn title_case(raw: &str) -> String {
    raw.replace('_', " ")
        .split_whitespace()
        .map(|word| {
            match (
                word.chars().any(char::is_uppercase),
                word.chars().any(char::is_lowercase),
            ) {
                // 混合大小写：保留原词。
                (true, true) => word.to_string(),
                // 全大写：首字母大写、其余转小写。
                (true, false) => {
                    let lower = word.to_ascii_lowercase();
                    let mut chars = lower.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => String::new(),
                    }
                }
                // 全小写（含无字母词）：仅首字符转大写。
                (false, _) => {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => String::new(),
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Test-only since D-015: the remote quota probe that consumed this aggregator
/// was removed; it survives solely for `parse_antigravity_quota` unit tests.
#[cfg(test)]
struct GroupAcc {
    min_frac: f64,
    earliest_reset: Option<String>,
    names: Vec<String>,
}

#[cfg(test)]
impl GroupAcc {
    fn new() -> Self {
        Self {
            min_frac: 1.0,
            earliest_reset: None,
            names: Vec::new(),
        }
    }

    fn push(&mut self, frac: f64, reset_time: Option<&str>, display_name: &str) {
        if self.names.is_empty() || frac < self.min_frac {
            self.min_frac = frac;
        }
        if let Some(rt) = reset_time.filter(|s| !s.trim().is_empty()) {
            let replace = match &self.earliest_reset {
                None => true,
                Some(cur) => rt < cur.as_str(),
            };
            if replace {
                self.earliest_reset = Some(rt.to_string());
            }
        }
        let name = display_name.trim();
        if !name.is_empty() && !self.names.iter().any(|n| n == name) {
            self.names.push(name.to_string());
        }
    }

    fn into_window(self, id: &str, label: &str) -> QuotaWindow {
        let detail = if self.names.is_empty() {
            None
        } else if self.names.len() <= 3 {
            Some(self.names.join(" · "))
        } else {
            Some(format!(
                "{} 等 {} 个模型",
                self.names[..3].join(" · "),
                self.names.len()
            ))
        };
        QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent: (self.min_frac.clamp(0.0, 1.0) * 100.0).round() as i32,
            reset_at: self.earliest_reset,
            detail,
        }
    }
}

/// Test-only since D-015: kept for the `parse_antigravity_quota` unit tests.
#[cfg(test)]
pub fn parse_antigravity_quota(
    models_json: &Value,
    summary_json: Option<&Value>,
    tier: Option<String>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    // 归一化原始 tier（幂等）——与已移除的远程探测内部行为保持一致。
    let tier = tier.map(|t| normalize_antigravity_tier(&t));
    let mut gemini_pro = GroupAcc::new();
    let mut gemini_flash = GroupAcc::new();
    let mut claude_gpt = GroupAcc::new();
    let mut others: Vec<QuotaWindow> = Vec::new();

    let mut model_entries: Vec<(String, &Value)> = Vec::new();
    if let Some(obj) = models_json.get("models").and_then(Value::as_object) {
        for (k, v) in obj {
            model_entries.push((k.clone(), v));
        }
    } else if let Some(arr) = models_json.get("models").and_then(Value::as_array) {
        for item in arr {
            let key = item
                .get("model")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            model_entries.push((key.to_string(), item));
        }
    }
    model_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (model_id, info) in model_entries {
        let Some(quota_info) = info.get("quotaInfo") else {
            continue;
        };
        let Some(frac) = quota_info.get("remainingFraction").and_then(Value::as_f64) else {
            continue;
        };
        let reset_time = quota_info
            .get("resetTime")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let display = info
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&model_id);

        let lower = model_id.to_ascii_lowercase();
        if lower.starts_with("tab_") {
            continue;
        }
        if lower.contains("gemini") && lower.contains("flash") {
            gemini_flash.push(frac, reset_time, display);
        } else if lower.contains("gemini") {
            gemini_pro.push(frac, reset_time, display);
        } else if lower.contains("claude") || lower.contains("gpt") || lower.contains("oss") {
            claude_gpt.push(frac, reset_time, display);
        } else {
            others.push(QuotaWindow {
                id: model_id.clone(),
                label: display.to_string(),
                group: Some("other_models".to_string()),
                remaining_percent: (frac.clamp(0.0, 1.0) * 100.0).round() as i32,
                reset_at: reset_time.map(str::to_string),
                detail: None,
            });
        }
    }

    let mut summary_windows: Vec<(u8, QuotaWindow)> = Vec::new();
    if let Some(summary) = summary_json {
        if let Some(groups) = summary.get("groups").and_then(Value::as_array) {
            for grp in groups {
                let grp_name = grp
                    .get("displayName")
                    .or_else(|| grp.get("groupId"))
                    .or_else(|| grp.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(buckets) = grp.get("buckets").and_then(Value::as_array) {
                    for bucket in buckets {
                        let Some(bucket_id) = bucket.get("bucketId").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(frac) = bucket.get("remainingFraction").and_then(Value::as_f64)
                        else {
                            continue;
                        };
                        let reset_at = bucket
                            .get("resetTime")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let (rank, label, detail) = match bucket_id {
                            "gemini-5h" => (
                                0u8,
                                "Gemini (5h)".to_string(),
                                Some("Gemini 全系 · 5 小时窗口".to_string()),
                            ),
                            "gemini-weekly" => (
                                1u8,
                                "Gemini (周配额)".to_string(),
                                Some("Gemini 全系 · 7 天周配额".to_string()),
                            ),
                            "3p-5h" => (
                                2u8,
                                "Claude / GPT (5h)".to_string(),
                                Some("Claude & GPT · 5 小时窗口".to_string()),
                            ),
                            "3p-weekly" => (
                                3u8,
                                "Claude / GPT (周配额)".to_string(),
                                Some("Claude & GPT · 7 天周配额".to_string()),
                            ),
                            _ => {
                                let raw_label = bucket
                                    .get("displayName")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| {
                                        if grp_name.is_empty() {
                                            bucket_id.to_string()
                                        } else {
                                            format!("{grp_name} · {bucket_id}")
                                        }
                                    });
                                (
                                    10u8,
                                    raw_label,
                                    (!grp_name.is_empty()).then(|| grp_name.to_string()),
                                )
                            }
                        };
                        let win_id = format!("summary_{bucket_id}");
                        if !summary_windows.iter().any(|(_, w)| w.id == win_id) {
                            summary_windows.push((
                                rank,
                                QuotaWindow {
                                    id: win_id,
                                    label,
                                    group: Some("summary".to_string()),
                                    remaining_percent: (frac.clamp(0.0, 1.0) * 100.0).round()
                                        as i32,
                                    reset_at,
                                    detail,
                                },
                            ));
                        }
                    }
                }
            }
        }
    }
    summary_windows.sort_by_key(|(rank, _)| *rank);

    let mut windows = Vec::new();
    // When Google's official summary buckets (e.g. Gemini 5h/Weekly + Claude/GPT 5h/Weekly) are present,
    // display those crisp official quota pools directly instead of cluttering cards with dozens of model rows.
    if summary_windows.len() >= 2 {
        windows.extend(summary_windows.into_iter().map(|(_, w)| w));
    } else {
        if !gemini_pro.names.is_empty() {
            windows.push(gemini_pro.into_window("gemini_pro", "Gemini Pro"));
        }
        if !gemini_flash.names.is_empty() {
            windows.push(gemini_flash.into_window("gemini_flash", "Gemini Flash"));
        }
        if !claude_gpt.names.is_empty() {
            windows.push(claude_gpt.into_window("claude_gpt", "Claude / GPT"));
        }
        windows.extend(others);
        windows.extend(summary_windows.into_iter().map(|(_, w)| w));
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

pub fn parse_codex_usage(
    usage_json: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let plan_tier = usage_json
        .get("plan_type")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();

    if let Some(primary) = usage_json.pointer("/rate_limit/primary_window") {
        if let Some(win) = parse_codex_window(primary, "primary_5h", "5 小时窗口") {
            windows.push(win);
        }
    }
    if let Some(secondary) = usage_json.pointer("/rate_limit/secondary_window") {
        if let Some(win) = parse_codex_window(secondary, "secondary_weekly", "7 天周配额") {
            windows.push(win);
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

fn parse_codex_window(w: &Value, id: &str, label: &str) -> Option<QuotaWindow> {
    if w.is_null() || !w.is_object() {
        return None;
    }
    let used_percent = w.get("used_percent").and_then(Value::as_f64)?;
    let remaining_percent = (100.0 - used_percent).round().clamp(0.0, 100.0) as i32;
    let reset_at = w.get("reset_at").and_then(|v| {
        v.as_i64()
            .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339()))
            .or_else(|| v.as_str().map(str::to_string))
    });

    Some(QuotaWindow {
        id: id.to_string(),
        label: label.to_string(),
        group: None,
        remaining_percent,
        reset_at,
        detail: None,
    })
}

/// Test-only since I-094：伪造查额响应解析器仅服务其单元测试（回归基线），
/// 与 `parse_antigravity_quota` 同先例。
#[cfg(test)]
pub fn parse_claude_usage(
    usage_json: &Value,
    plan_tier: Option<String>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let mappings = [
        ("five_hour", "five_hour", "5 小时会话"),
        ("seven_day", "seven_day", "7 天周配额"),
        ("seven_day_sonnet", "seven_day_sonnet", "7 天 Sonnet"),
        ("seven_day_opus", "seven_day_opus", "7 天 Opus"),
    ];

    let mut windows = Vec::new();
    for (field, id, label) in mappings {
        let Some(entry) = usage_json.get(field).filter(|v| v.is_object()) else {
            continue;
        };
        let Some(utilization) = entry.get("utilization").and_then(Value::as_f64) else {
            continue;
        };
        let remaining_percent = (100.0 - utilization).round().clamp(0.0, 100.0) as i32;
        let reset_at = entry
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent,
            reset_at,
            detail: None,
        });
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: plan_tier.filter(|s| !s.is_empty()),
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

fn json_number(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        Some(Value::Object(obj)) => obj.get("val").and_then(|v| json_number(Some(v))),
        _ => None,
    }
}

fn format_units(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}

pub fn parse_copilot_quota_response(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let plan_tier = val
        .get("copilot_plan")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let reset_at = val
        .get("quota_reset_date")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut windows = Vec::new();
    if let Some(snapshots) = val.get("quota_snapshots").and_then(Value::as_object) {
        let mappings = [
            (
                "premium_interactions",
                "premium_interactions",
                "Premium 请求",
            ),
            ("premium_models", "premium_models", "Premium 模型"),
            ("chat", "chat", "Chat 对话"),
            ("completions", "completions", "代码补全"),
        ];

        for (field, id, label) in mappings {
            let Some(entry) = snapshots.get(field).and_then(Value::as_object) else {
                continue;
            };
            let unlimited = entry
                .get("unlimited")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unlimited {
                windows.push(QuotaWindow {
                    id: id.to_string(),
                    label: label.to_string(),
                    group: None,
                    remaining_percent: 100,
                    reset_at: reset_at.clone(),
                    detail: Some("无限额度".to_string()),
                });
                continue;
            }

            let entitlement = json_number(entry.get("entitlement"));
            let remaining = json_number(entry.get("remaining"));
            let pct_opt = json_number(entry.get("percent_remaining")).or_else(|| {
                match (remaining, entitlement) {
                    (Some(rem), Some(ent)) if ent > 0.0 => Some((rem / ent) * 100.0),
                    _ => None,
                }
            });

            let Some(pct) = pct_opt else {
                continue;
            };
            let detail = match (remaining, entitlement) {
                (Some(rem), Some(ent)) => {
                    Some(format!("{}/{}", format_units(rem), format_units(ent)))
                }
                _ => None,
            };

            windows.push(QuotaWindow {
                id: id.to_string(),
                label: label.to_string(),
                group: None,
                remaining_percent: pct.round().clamp(0.0, 100.0) as i32,
                reset_at: reset_at.clone(),
                detail,
            });
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

fn extract_credit_bag_usage_pct(bag: &Value) -> Option<(f64, Option<String>)> {
    let obj = bag.as_object()?;
    let total = json_number(
        obj.get("total")
            .or_else(|| obj.get("limit"))
            .or_else(|| obj.get("cap"))
            .or_else(|| obj.get("allocation"))
            .or_else(|| obj.get("amount")),
    );
    let used = json_number(
        obj.get("used")
            .or_else(|| obj.get("spent"))
            .or_else(|| obj.get("consumed"))
            .or_else(|| obj.get("usage")),
    );
    let remaining = json_number(
        obj.get("remaining")
            .or_else(|| obj.get("balance"))
            .or_else(|| obj.get("left")),
    );

    if let (Some(rem), Some(tot)) = (remaining, total) {
        if tot > 0.0 {
            let used_pct = ((tot - rem).max(0.0) / tot * 100.0).clamp(0.0, 100.0);
            let detail = Some(format!("{}/{}", format_units(rem), format_units(tot)));
            return Some((used_pct, detail));
        }
    }
    if let (Some(u), Some(tot)) = (used, total) {
        if tot > 0.0 {
            let used_pct = (u.max(0.0) / tot * 100.0).clamp(0.0, 100.0);
            let rem = (tot - u).max(0.0);
            let detail = Some(format!("{}/{}", format_units(rem), format_units(tot)));
            return Some((used_pct, detail));
        }
    }
    None
}

pub fn parse_grok_quota_response(
    user_json: Option<&Value>,
    billing_json: Option<&Value>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let user_obj = user_json.and_then(|v| v.get("user").filter(|u| u.is_object()).or(Some(v)));

    let account_email = user_obj
        .and_then(|u| u.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(email);

    let config = billing_json.and_then(|b| b.get("config").filter(|c| c.is_object()).or(Some(b)));

    let plan_tier = user_obj
        .and_then(|u| {
            u.pointer("/subscription/subscriptionTier")
                .or_else(|| u.pointer("/subscription/subscription_tier"))
                .or_else(|| u.pointer("/subscription/tier"))
                .or_else(|| u.get("subscriptionTier"))
                .or_else(|| u.get("subscription_tier"))
                .or_else(|| u.get("tier"))
        })
        .or_else(|| {
            config.and_then(|c| {
                c.get("subscriptionTier")
                    .or_else(|| c.get("subscription_tier"))
                    .or_else(|| c.get("tier"))
            })
        })
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let reset_at = config
        .and_then(|c| {
            c.pointer("/currentPeriod/end")
                .or_else(|| c.pointer("/current_period/end"))
                .or_else(|| c.get("billingPeriodEnd"))
                .or_else(|| c.get("billing_period_end"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut windows = Vec::new();

    if let Some(cfg) = config {
        let explicit_pct = json_number(
            cfg.get("creditUsagePercent")
                .or_else(|| cfg.get("credit_usage_percent")),
        );

        let bag_match = [
            "sharedPool",
            "weeklyCredits",
            "subscriptionCredits",
            "includedCredits",
            "credits",
        ]
        .iter()
        .find_map(|k| cfg.get(*k).and_then(extract_credit_bag_usage_pct));

        let legacy_match = match (
            json_number(cfg.get("used")),
            json_number(cfg.get("monthlyLimit")),
        ) {
            (Some(used), Some(limit)) if limit > 0.0 => Some((
                (used.max(0.0) / limit * 100.0).clamp(0.0, 100.0),
                Some(format!(
                    "{}/{}",
                    format_units((limit - used).max(0.0)),
                    format_units(limit)
                )),
            )),
            _ => None,
        };

        if let Some((used_pct, detail)) = explicit_pct
            .map(|p| {
                (
                    p.clamp(0.0, 100.0),
                    bag_match.as_ref().and_then(|b| b.1.clone()),
                )
            })
            .or(bag_match)
            .or(legacy_match)
        {
            windows.push(QuotaWindow {
                id: "grok_credits".to_string(),
                label: "订阅配额".to_string(),
                group: None,
                remaining_percent: (100.0 - used_pct).round().clamp(0.0, 100.0) as i32,
                reset_at: reset_at.clone(),
                detail,
            });
        }

        if let Some(products) = cfg
            .get("productUsage")
            .or_else(|| cfg.get("product_usage"))
            .and_then(Value::as_array)
        {
            for item in products {
                let Some(name) = item
                    .get("product")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if let Some(used_pct) =
                    json_number(item.get("usagePercent").or_else(|| item.get("usedPercent")))
                {
                    windows.push(QuotaWindow {
                        id: format!("grok_{name}"),
                        label: name.to_string(),
                        group: Some("products".to_string()),
                        remaining_percent: (100.0 - used_pct).round().clamp(0.0, 100.0) as i32,
                        reset_at: reset_at.clone(),
                        detail: None,
                    });
                }
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

pub fn parse_bigmodel_coding_plan_quota(
    val: &Value,
    provider: &str,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let ok = val
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| val.get("code").and_then(Value::as_i64) == Some(200));
    if !ok {
        let msg = val
            .get("msg")
            .or_else(|| val.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("BigModel Coding Plan 配额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let data = val.get("data").unwrap_or(val);
    let provider_label = if provider.eq_ignore_ascii_case("zai") {
        "Z.AI"
    } else {
        "BigModel"
    };
    // 阶段 040 S1：level 直接过统一归一化，不再拼 `BigModel `/`Z.AI ` 前缀
    // （provider_label 仅保留给额度窗口的 group 标签）。
    let plan_tier = data
        .get("level")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for (idx, item) in limits.iter().enumerate() {
            let limit_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let unit = item.get("unit").and_then(Value::as_i64).unwrap_or(0);
            let number = item.get("number").and_then(Value::as_i64).unwrap_or(0);
            let used_pct = json_number(item.get("percentage"));
            let usage = json_number(item.get("usage"));
            let remaining = json_number(item.get("remaining"));

            let rem_pct = if let Some(u) = used_pct {
                (100.0 - u).round().clamp(0.0, 100.0) as i32
            } else if let (Some(rem), Some(tot)) = (remaining, usage) {
                if tot > 0.0 {
                    (rem / tot * 100.0).round().clamp(0.0, 100.0) as i32
                } else {
                    0
                }
            } else {
                continue;
            };

            let (id, label) = match (limit_type, unit, number) {
                ("TIME_LIMIT", 5, _) => (
                    "zcode_mcp_monthly".to_string(),
                    "MCP / 工具月额度".to_string(),
                ),
                (_, 3, n) if n > 0 => (format!("zcode_{n}h"), format!("{n} 小时额度")),
                (_, 6, 1) => ("zcode_weekly".to_string(), "每周额度".to_string()),
                (_, 6, n) if n > 0 => (format!("zcode_{n}w"), format!("{n} 周额度")),
                (_, 5, 1) => ("zcode_monthly".to_string(), "每月额度".to_string()),
                (_, 5, n) if n > 0 => (format!("zcode_{n}m"), format!("{n} 月额度")),
                _ => (
                    format!("zcode_limit_{idx}"),
                    format!("Coding Plan 额度 #{}", idx + 1),
                ),
            };

            let reset_at = json_number(item.get("nextResetTime"))
                .map(|ms| ms as i64)
                .filter(|ms| *ms > 0)
                .and_then(|ms| {
                    DateTime::<Utc>::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339())
                });

            let detail = match (remaining, usage) {
                (Some(rem), Some(tot)) if tot > 0.0 => {
                    Some(format!("{}/{}", format_units(rem), format_units(tot)))
                }
                _ => None,
            };

            windows.push(QuotaWindow {
                id,
                label,
                group: Some(provider_label.to_string()),
                remaining_percent: rem_pct,
                reset_at,
                detail,
            });
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

fn balance_amount_raw(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn currency_symbol(currency: &str) -> &'static str {
    match currency.to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => "¥",
        "USD" => "$",
        _ => "",
    }
}

pub fn parse_deepseek_balance_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    if let Some(err) = val.get("error").filter(|e| e.is_object()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("DeepSeek 余额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let Some(infos) = val
        .get("balance_infos")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("DeepSeek 余额响应缺少 balance_infos".to_string()),
            updated_at,
        };
    };

    let is_available = val
        .get("is_available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut windows = Vec::new();
    for (idx, info) in infos.iter().enumerate() {
        let currency = info
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("CNY")
            .to_ascii_uppercase();
        let sym = currency_symbol(&currency);
        let fmt_amount = |raw: &str| {
            if sym.is_empty() {
                format!("{currency} {raw}")
            } else {
                format!("{sym}{raw}")
            }
        };

        let total_raw =
            balance_amount_raw(info.get("total_balance")).unwrap_or_else(|| "0.00".to_string());
        let total = total_raw.parse::<f64>().unwrap_or(0.0);
        let mut detail = format!("总 {}", fmt_amount(&total_raw));
        let mut extras: Vec<String> = Vec::new();
        if let Some(top) = balance_amount_raw(info.get("topped_up_balance")) {
            extras.push(format!("充值 {}", fmt_amount(&top)));
        }
        if let Some(grant) = balance_amount_raw(info.get("granted_balance")) {
            extras.push(format!("赠送 {}", fmt_amount(&grant)));
        }
        if !extras.is_empty() {
            detail = format!("{detail}（{}）", extras.join(" + "));
        }

        windows.push(QuotaWindow {
            id: if idx == 0 {
                "deepseek_balance".to_string()
            } else {
                format!("deepseek_balance_{currency}")
            },
            label: format!("余额 ({currency})"),
            group: None,
            remaining_percent: if is_available && total > 0.0 { 100 } else { 0 },
            reset_at: None,
            detail: Some(detail),
        });
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("DeepSeek 余额".to_string()),
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

pub fn parse_moonshot_balance_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    if let Some(err) = val.get("error").filter(|e| e.is_object()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Moonshot 余额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let Some(data) = val.get("data").filter(|d| d.is_object()) else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Moonshot 余额响应缺少 data 字段".to_string()),
            updated_at,
        };
    };

    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CNY")
        .to_ascii_uppercase();
    let sym = currency_symbol(&currency);
    let fmt_amount = |raw: &str| {
        if sym.is_empty() {
            format!("{currency} {raw}")
        } else {
            format!("{sym}{raw}")
        }
    };

    let available_raw = balance_amount_raw(data.get("available_balance"))
        .or_else(|| balance_amount_raw(data.get("cash_balance")));
    let Some(available_raw) = available_raw else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Moonshot 余额响应缺少 available_balance".to_string()),
            updated_at,
        };
    };
    let available = available_raw.parse::<f64>().unwrap_or(0.0);

    let mut parts = vec![format!("可用 {}", fmt_amount(&available_raw))];
    if let Some(cash) = balance_amount_raw(data.get("cash_balance")) {
        parts.push(format!("现金 {}", fmt_amount(&cash)));
    }
    if let Some(voucher) = balance_amount_raw(data.get("voucher_balance")) {
        parts.push(format!("代金券 {}", fmt_amount(&voucher)));
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("Moonshot 余额".to_string()),
        account_email: None,
        windows: vec![QuotaWindow {
            id: "moonshot_balance".to_string(),
            label: format!("余额 ({currency})"),
            group: None,
            remaining_percent: if available > 0.0 { 100 } else { 0 },
            reset_at: None,
            detail: Some(parts.join(" · ")),
        }],
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

pub fn parse_zcode_quota_response(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    if let Some(code) = val.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = val
                .get("msg")
                .or_else(|| val.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("ZCode 配额接口返回错误");
            return QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(msg.to_string()),
                updated_at,
            };
        }
    }

    let data = val.get("data").unwrap_or(val);
    let mut windows = Vec::new();
    let mut plan_tier: Option<String> = None;

    if let Some(usage) = data.get("total_usage").filter(|v| v.is_object()) {
        plan_tier = data
            .get("level")
            .and_then(Value::as_str)
            .map(format_plan_tier);
        if let (Some(limit), Some(remaining)) = (
            json_number(usage.get("limit")),
            json_number(usage.get("remaining")),
        ) {
            let pct = if limit > 0.0 {
                (remaining / limit * 100.0).round().clamp(0.0, 100.0) as i32
            } else {
                0
            };
            let reset_at = json_number(data.get("next_refresh_at"))
                .map(|ts| ts as i64)
                .filter(|ts| *ts > 0)
                .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339()));
            windows.push(QuotaWindow {
                id: "zcode_team".to_string(),
                label: "团队配额".to_string(),
                group: None,
                remaining_percent: pct,
                reset_at,
                detail: Some(format!(
                    "{}/{}",
                    format_units(remaining),
                    format_units(limit)
                )),
            });
        }
    } else {
        if let Some(plans) = data.get("plans").and_then(Value::as_array) {
            plan_tier = plans
                .iter()
                .find(|p| p.get("status").and_then(Value::as_str) == Some("active"))
                .or_else(|| plans.first())
                .and_then(|p| p.get("name").or_else(|| p.get("plan_id")))
                .and_then(Value::as_str)
                .map(format_plan_tier);
        }

        if let Some(balances) = data.get("balances").and_then(Value::as_array) {
            for (idx, item) in balances.iter().enumerate() {
                let total = json_number(item.get("total_units")).unwrap_or(0.0);
                let remaining = json_number(
                    item.get("remaining_units")
                        .or_else(|| item.get("available_units")),
                )
                .unwrap_or_else(|| {
                    let used = json_number(item.get("used_units")).unwrap_or(0.0);
                    (total - used).max(0.0)
                });
                if total <= 0.0 && remaining <= 0.0 {
                    continue;
                }
                let pct = if total > 0.0 {
                    (remaining / total * 100.0).round().clamp(0.0, 100.0) as i32
                } else {
                    0
                };
                let label = item
                    .get("show_name")
                    .or_else(|| item.get("entitlement_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("ZCode 额度")
                    .to_string();
                let id = item
                    .get("entitlement_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("zcode_balance_{idx}"));
                let reset_at =
                    json_number(item.get("period_end").or_else(|| item.get("expires_at")))
                        .map(|ts| ts as i64)
                        .filter(|ts| *ts > 0)
                        .and_then(|ts| {
                            DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
                        });
                windows.push(QuotaWindow {
                    id,
                    label,
                    group: None,
                    remaining_percent: pct,
                    reset_at,
                    detail: Some(format!(
                        "{}/{}",
                        format_units(remaining),
                        format_units(total)
                    )),
                });
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: plan_tier.filter(|s| !s.is_empty()),
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::antigravity::KEYRING_SNAPSHOT_KEY as AGY_KEYRING_KEY;

    #[test]
    fn parse_antigravity_quota_groups_models_and_summary() {
        let models_json = json!({
            "models": {
                "gemini-2.5-pro": {
                    "displayName": "Gemini 2.5 Pro",
                    "quotaInfo": {
                        "remainingFraction": 0.85,
                        "resetTime": "2026-11-24T15:00:00Z"
                    }
                },
                "gemini-3.1-pro-high": {
                    "displayName": "Gemini 3.1 Pro",
                    "quotaInfo": {
                        "remainingFraction": 0.60,
                        "resetTime": "2026-11-24T13:00:00Z"
                    }
                },
                "gemini-2.5-flash": {
                    "displayName": "Gemini 2.5 Flash",
                    "quotaInfo": {
                        "remainingFraction": 1.0,
                        "resetTime": "2026-11-24T14:00:00Z"
                    }
                },
                "claude-sonnet-4-5": {
                    "displayName": "Claude Sonnet 4.5",
                    "quotaInfo": {
                        "remainingFraction": 0.42,
                        "resetTime": "2026-11-24T12:30:00Z"
                    }
                },
                "gpt-oss-120b": {
                    "displayName": "GPT-OSS 120B",
                    "quotaInfo": {
                        "remainingFraction": 0.75,
                        "resetTime": "2026-11-24T16:00:00Z"
                    }
                },
                "argon-experimental": {
                    "displayName": "Argon",
                    "quotaInfo": {
                        "remainingFraction": 0.90,
                        "resetTime": "2026-11-25T00:00:00Z"
                    }
                }
            }
        });

        let summary_json = json!({
            "groups": [{
                "groupId": "weekly",
                "displayName": "Weekly Pool",
                "buckets": [{
                    "bucketId": "weekly_cap",
                    "remainingFraction": 0.55,
                    "resetTime": "2026-11-30T00:00:00Z"
                }]
            }]
        });

        let snap = parse_antigravity_quota(
            &models_json,
            Some(&summary_json),
            Some("Pro".to_string()),
            Some("agy@gmail.com".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );

        assert!(snap.supported);
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(snap.account_email.as_deref(), Some("agy@gmail.com"));
        assert_eq!(snap.windows.len(), 5);

        let pro = snap.windows.iter().find(|w| w.id == "gemini_pro").unwrap();
        assert_eq!(pro.remaining_percent, 60);
        assert_eq!(pro.reset_at.as_deref(), Some("2026-11-24T13:00:00Z"));
        assert!(pro.detail.as_deref().unwrap().contains("Gemini 2.5 Pro"));
        assert!(pro.detail.as_deref().unwrap().contains("Gemini 3.1 Pro"));

        let flash = snap
            .windows
            .iter()
            .find(|w| w.id == "gemini_flash")
            .unwrap();
        assert_eq!(flash.remaining_percent, 100);

        let cg = snap.windows.iter().find(|w| w.id == "claude_gpt").unwrap();
        assert_eq!(cg.remaining_percent, 42);
        assert_eq!(cg.reset_at.as_deref(), Some("2026-11-24T12:30:00Z"));

        let argon = snap
            .windows
            .iter()
            .find(|w| w.id == "argon-experimental")
            .unwrap();
        assert_eq!(argon.label, "Argon");
        assert_eq!(argon.group.as_deref(), Some("other_models"));
        assert_eq!(argon.remaining_percent, 90);

        let sum = snap
            .windows
            .iter()
            .find(|w| w.id == "summary_weekly_cap")
            .unwrap();
        assert_eq!(sum.group.as_deref(), Some("summary"));
        assert_eq!(sum.remaining_percent, 55);
    }

    /// Antigravity quota fetch must short-circuit before OAuth refresh: the
    /// payload deliberately carries an expired token + refresh token, so if
    /// the disabled refresh path were ever reached it would fire a live
    /// Google token request. This test must stay fully offline. D1 (T307):
    /// the fetch routes into the official `agy usage --json` module, where a
    /// legacy copy-era card (no `AGY_ACCOUNT_HOME`) fails fast with a routing
    /// error — never an OAuth refresh error and never a network attempt.
    #[tokio::test]
    async fn fetch_profile_quota_short_circuits_antigravity_without_oauth_refresh() {
        use crate::config::AppConfig;
        use crate::crypto::CryptoService;
        use crate::db::Db;
        use crate::herdr::HerdrClient;
        use crate::models::ProfileSummary;
        use crate::oauth::OAuthManager;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = Db::open(&tmp.path().join("panel.db")).unwrap();
        let state = AppState {
            config: AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: HerdrClient::new(home),
            oauth: OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };

        let expired_oauth = json!({
            "token": {
                "access_token": "expired-access-token",
                "refresh_token": "expired-refresh-token",
                "expiry": "2020-01-01T00:00:00Z"
            }
        });
        let mut files = HashMap::new();
        files.insert(AGY_KEYRING_KEY.to_string(), expired_oauth.to_string());
        let payload = SecretPayload {
            files,
            ..Default::default()
        };
        let encrypted = state.crypto.encrypt_json(&payload).unwrap();
        let now = Utc::now().to_rfc3339();
        let row = ProfileRow {
            summary: ProfileSummary {
                id: "agy-short-circuit".into(),
                agent: AgentKind::Antigravity,
                name: "Agy".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now,
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: encrypted.into_bytes(),
        };

        let snap = fetch_profile_quota(&state, &row).await.unwrap();

        assert!(!snap.supported);
        assert_eq!(snap.plan_tier.as_deref(), None);
        assert!(snap.account_email.is_none());
        assert!(snap.windows.is_empty());
        assert!(!snap.is_forbidden);
        // 旧版拷贝式卡（无 AGY_ACCOUNT_HOME）→ 路由类明确错误，而非刷新/网络类。
        let err = snap.error.as_deref().unwrap();
        assert!(
            err.contains("AGY_ACCOUNT_HOME") || err.contains("旧版"),
            "err: {err}"
        );
        assert!(!err.contains("续期"), "must not be a refresh error: {err}");
        assert!(
            !err.contains("refresh"),
            "must not be a refresh error: {err}"
        );
        assert!(!err.contains("Token"), "must not be a token error: {err}");
    }

    #[test]
    fn parse_codex_usage_extracts_windows_and_plan() {
        let usage = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 22.5,
                    "reset_at": 1764000000
                },
                "secondary_window": {
                    "used_percent": 65.0,
                    "reset_at": 1764500000
                }
            }
        });

        let snap = parse_codex_usage(
            &usage,
            Some("codex@openai.com".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        assert_eq!(snap.plan_tier.as_deref(), Some("Plus"));
        assert_eq!(snap.account_email.as_deref(), Some("codex@openai.com"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].id, "primary_5h");
        assert_eq!(snap.windows[0].remaining_percent, 78);
        assert!(snap.windows[0].reset_at.is_some());
        assert_eq!(snap.windows[1].id, "secondary_weekly");
        assert_eq!(snap.windows[1].remaining_percent, 35);
    }

    #[test]
    fn parse_claude_usage_extracts_all_windows() {
        let usage = json!({
            "five_hour": {
                "utilization": 15.2,
                "resets_at": "2026-11-24T15:00:00Z"
            },
            "seven_day": {
                "utilization": 48.0,
                "resets_at": "2026-11-30T00:00:00Z"
            },
            "seven_day_sonnet": {
                "utilization": 10.0,
                "resets_at": "2026-11-30T00:00:00Z"
            },
            "seven_day_opus": null
        });

        let snap = parse_claude_usage(
            &usage,
            Some("Max".to_string()),
            Some("claude@anthropic.com".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        assert_eq!(snap.plan_tier.as_deref(), Some("Max"));
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].id, "five_hour");
        assert_eq!(snap.windows[0].remaining_percent, 85);
        assert_eq!(snap.windows[1].id, "seven_day");
        assert_eq!(snap.windows[1].remaining_percent, 52);
        assert_eq!(snap.windows[2].id, "seven_day_sonnet");
        assert_eq!(snap.windows[2].remaining_percent, 90);
    }

    #[test]
    fn parse_copilot_quota_response_handles_unlimited_and_percent() {
        let payload = json!({
            "copilot_plan": "individual",
            "quota_reset_date": "2026-12-01",
            "quota_snapshots": {
                "premium_interactions": {
                    "entitlement": 300,
                    "remaining": 225,
                    "percent_remaining": 75.0,
                    "unlimited": false
                },
                "chat": {
                    "unlimited": true
                },
                "completions": {
                    "entitlement": 2000,
                    "remaining": 1500
                }
            }
        });

        let snap = parse_copilot_quota_response(
            &payload,
            Some("octocat@github.com".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        // 阶段 040 S1（C018 补授权）："individual" 走 Title Case 兑底 → "Individual"。
        assert_eq!(snap.plan_tier.as_deref(), Some("Individual"));
        assert_eq!(snap.account_email.as_deref(), Some("octocat@github.com"));
        assert_eq!(snap.windows.len(), 3);

        let prem = snap
            .windows
            .iter()
            .find(|w| w.id == "premium_interactions")
            .unwrap();
        assert_eq!(prem.remaining_percent, 75);
        assert_eq!(prem.detail.as_deref(), Some("225/300"));
        assert_eq!(prem.reset_at.as_deref(), Some("2026-12-01"));

        let chat = snap.windows.iter().find(|w| w.id == "chat").unwrap();
        assert_eq!(chat.remaining_percent, 100);
        assert_eq!(chat.detail.as_deref(), Some("无限额度"));

        let comp = snap.windows.iter().find(|w| w.id == "completions").unwrap();
        assert_eq!(comp.remaining_percent, 75);
        assert_eq!(comp.detail.as_deref(), Some("1500/2000"));
    }

    #[test]
    fn parse_grok_quota_response_extracts_tier_and_credits() {
        let user = json!({
            "user": {
                "email": "grok@x.ai",
                "subscription": {
                    "subscriptionTier": "SuperGrok"
                }
            }
        });
        let billing = json!({
            "config": {
                "creditUsagePercent": 32.5,
                "weeklyCredits": {
                    "total": 1000,
                    "remaining": 675
                },
                "currentPeriod": {
                    "end": "2026-12-01T00:00:00Z"
                }
            }
        });

        let snap = parse_grok_quota_response(
            Some(&user),
            Some(&billing),
            None,
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        assert_eq!(snap.plan_tier.as_deref(), Some("SuperGrok"));
        assert_eq!(snap.account_email.as_deref(), Some("grok@x.ai"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].remaining_percent, 68);
        assert_eq!(snap.windows[0].detail.as_deref(), Some("675/1000"));
        assert_eq!(
            snap.windows[0].reset_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn parse_zcode_quota_response_handles_personal_and_team() {
        let personal = json!({
            "code": 0,
            "data": {
                "plans": [{ "name": "ZCode Pro", "status": "active" }],
                "balances": [{
                    "entitlement_id": "glm-coding",
                    "show_name": "GLM 编码额度",
                    "total_units": 500,
                    "remaining_units": 400,
                    "period_end": 1764500000
                }]
            }
        });
        let snap = parse_zcode_quota_response(
            &personal,
            Some("zc@z.ai".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        assert!(snap.error.is_none());
        // 阶段 040 S1（C018 补授权）："ZCode Pro" 剥 zcode 前缀 → "Pro"。
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].remaining_percent, 80);
        assert_eq!(snap.windows[0].detail.as_deref(), Some("400/500"));

        let team = json!({
            "code": 0,
            "data": {
                "level": "Team",
                "next_refresh_at": 1764600000,
                "total_usage": {
                    "limit": 1000.0,
                    "used": 250.0,
                    "remaining": 750.0
                }
            }
        });
        let team_snap = parse_zcode_quota_response(&team, None, "2026-11-24T10:00:00Z".to_string());
        assert_eq!(team_snap.plan_tier.as_deref(), Some("Team"));
        assert_eq!(team_snap.windows[0].remaining_percent, 75);
    }

    #[test]
    fn parse_bigmodel_coding_plan_quota_parses_pro_tier_and_remaining_percents() {
        let payload = json!({
            "code": 200,
            "success": true,
            "data": {
                "level": "pro",
                "limits": [
                    {
                        "type": "CREDIT_LIMIT",
                        "unit": 3,
                        "number": 5,
                        "percentage": 92
                    },
                    {
                        "type": "CREDIT_LIMIT",
                        "unit": 6,
                        "number": 1,
                        "percentage": 68
                    },
                    {
                        "type": "TIME_LIMIT",
                        "unit": 5,
                        "number": 1,
                        "percentage": 10
                    }
                ]
            }
        });

        let snap = parse_bigmodel_coding_plan_quota(
            &payload,
            "bigmodel",
            Some("zcode-user@bigmodel.cn".to_string()),
            "2026-11-24T10:00:00Z".to_string(),
        );
        assert!(snap.supported);
        assert!(snap.error.is_none());
        // 阶段 040 S1 预授权：BigModel 前缀拼接移除后 level "pro" → "Pro"。
        assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
        assert_eq!(
            snap.account_email.as_deref(),
            Some("zcode-user@bigmodel.cn")
        );
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].id, "zcode_5h");
        assert_eq!(snap.windows[0].remaining_percent, 8);
        assert_eq!(snap.windows[1].id, "zcode_weekly");
        assert_eq!(snap.windows[1].remaining_percent, 32);
        assert_eq!(snap.windows[2].id, "zcode_mcp_monthly");
        assert_eq!(snap.windows[2].remaining_percent, 90);
    }

    /// 阶段 040 S1：合成无密钥测试 JWT（仅本地 base64url 编码，零网络、零真实密钥）。
    fn make_test_jwt(payload_json: &str) -> String {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
        format!("{header}.{payload}.synthetic-signature")
    }

    /// 阶段 040 S1 AT1：五家典型输入 → 契约 S1-① 规范短名（期望值逐条取自契约表）。
    #[test]
    fn format_plan_tier_normalizes_five_vendor_typical_inputs() {
        let cases: [(&str, &str); 16] = [
            ("BigModel Pro", "Pro"),                // S1-① 剥 bigmodel 前缀 + pro→Pro
            ("Z.AI Max", "Max"),                    // S1-① 剥 z.ai 前缀 + max→Max
            ("pro", "Pro"),                         // S1-① pro→Pro
            ("lite", "Lite"),                       // S1-① lite→Lite
            ("go", "Go"),                           // S1-① go→Go
            ("plus", "Plus"),                       // S1-① plus→Plus
            ("pro100", "Pro 100"),                  // S1-① pro100→Pro 100
            ("pro_200", "Pro 200"),                 // S1-① pro_200→Pro 200
            ("pro-500", "Pro 500"),                 // S1-① pro-500→Pro 500
            ("default_claude_pro", "Pro"),          // S1-① 剥 default_claude_ 前缀 + pro→Pro
            ("default_claude_max_5x", "Max 5x"),    // S1-① max_5x→Max 5x
            ("default_claude_max_20x", "Max 20x"),  // S1-① max_20x→Max 20x
            ("ultra", "Ultra"),                     // S1-① ultra→Ultra
            ("Google AI Pro", "Pro"),               // S1-① 剥 google ai 前缀 + pro→Pro
            ("Google AI Ultra 20TB", "Ultra 20TB"), // S1-① ultra 前缀 + 尾缀容量大写
            ("LEVEL_ALLEGRETTO", "Allegretto"),     // S1-① 剥 level_ 前缀 + Title Case 兑底
        ];
        for (raw, expected) in cases {
            assert_eq!(format_plan_tier(raw), expected, "input: {raw:?}");
        }
        // 契约 S1-①：trim 后为空返回空。
        assert_eq!(format_plan_tier(""), "");
        assert_eq!(format_plan_tier("   "), "");
        assert_eq!(format_plan_tier("claude_"), "");
    }

    /// C018 规则 1：混合大小写品牌词原样保留；全大写/全小写词转 Title Case。
    #[test]
    fn format_plan_tier_preserves_mixed_case_words_per_c018() {
        // C018-reply 规则 1：SuperGrok 混合大小写 → 原样保留，不降格为 Supergrok。
        assert_eq!(format_plan_tier("SuperGrok"), "SuperGrok");
        // C018-reply 规则 1：ALLEGRETTO 全大写 → Allegretto。
        assert_eq!(format_plan_tier("ALLEGRETTO"), "Allegretto");
        // C018-reply 规则 1：individual 全小写 → Individual。
        assert_eq!(format_plan_tier("individual"), "Individual");
        // 契约 AT1/S1-①：default_claude_pro → Pro（回归锚）。
        assert_eq!(format_plan_tier("default_claude_pro"), "Pro");
        // C018-reply 规则 1：`_` 转空格并折叠空白（Kimi 乐谱体系多词）。
        assert_eq!(format_plan_tier("andante_moderato"), "Andante Moderato");
    }

    /// 阶段 040 S1：Claude 提取优先 rateLimitTier（保 Max 5x/20x 档位精度），
    /// 缺省或为空再回落 subscriptionType。
    #[test]
    fn extract_claude_plan_tier_prefers_rate_limit_tier_over_subscription_type() {
        let five_x = json!({
            "subscriptionType": "pro",
            "rateLimitTier": "default_claude_max_5x"
        });
        assert_eq!(extract_claude_plan_tier(&five_x).as_deref(), Some("Max 5x"));

        let twenty_x = json!({
            "subscriptionType": "pro",
            "rateLimitTier": "default_claude_max_20x"
        });
        assert_eq!(
            extract_claude_plan_tier(&twenty_x).as_deref(),
            Some("Max 20x")
        );

        // rateLimitTier 缺省 → 回落 subscriptionType。
        let fallback = json!({ "subscriptionType": "default_claude_pro" });
        assert_eq!(extract_claude_plan_tier(&fallback).as_deref(), Some("Pro"));

        // rateLimitTier 为空串同样回落。
        let empty_tier = json!({ "subscriptionType": "pro", "rateLimitTier": "" });
        assert_eq!(
            extract_claude_plan_tier(&empty_tier).as_deref(),
            Some("Pro")
        );

        // 两键皆缺 → None。
        assert_eq!(extract_claude_plan_tier(&json!({})), None);
    }

    /// 077 I-110：Pro 套餐 `default_claude_ai` 泛指占位绝不误显 `Ai`——
    /// rateLimitTier 归一化后为 `"ai"`/`"default"` 泛指时跳过并回落
    /// subscriptionType；`default_claude_max_5x/20x` 精度档严格保留既有
    /// 优先级；仅泛指 rateLimitTier 且无 subscriptionType 时返回 None
    /// （绝不返回 `"Ai"`）。
    #[test]
    fn extract_claude_plan_tier_skips_generic_ai_placeholder_and_keeps_max_tiers() {
        // ① Pro 套餐：default_claude_ai + pro → Some("Pro")（绝不 "Ai"）。
        let pro = json!({
            "subscriptionType": "pro",
            "rateLimitTier": "default_claude_ai"
        });
        assert_eq!(extract_claude_plan_tier(&pro).as_deref(), Some("Pro"));

        // ② default_claude_max_5x 精度档严格保留优先于 subscriptionType。
        let five_x = json!({
            "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_5x"
        });
        assert_eq!(extract_claude_plan_tier(&five_x).as_deref(), Some("Max 5x"));

        // ③ default_claude_max_20x 同理。
        let twenty_x = json!({
            "subscriptionType": "max",
            "rateLimitTier": "default_claude_max_20x"
        });
        assert_eq!(
            extract_claude_plan_tier(&twenty_x).as_deref(),
            Some("Max 20x")
        );

        // ④ claude_ai 泛指（无 default_ 前缀）同样跳过 → 回落 team。
        let team = json!({
            "subscriptionType": "team",
            "rateLimitTier": "claude_ai"
        });
        assert_eq!(extract_claude_plan_tier(&team).as_deref(), Some("Team"));

        // ⑤ 仅泛指 rateLimitTier 且无 subscriptionType → None（绝不 "Ai"）。
        let ai_only = json!({ "rateLimitTier": "default_claude_ai" });
        assert_eq!(extract_claude_plan_tier(&ai_only), None);
    }

    /// 阶段 040 S1：Codex JWT 计划兑底——合成无密钥 JWT 本地 base64url 解码，
    /// 零网络；非法 token 返 None。
    #[test]
    fn extract_codex_jwt_plan_tier_decodes_local_jwt_without_network() {
        // auth claim 内 chatgpt_plan_type：pro200 → Pro 200。
        let auth_claim =
            make_test_jwt(r#"{"https://api.openai.com/auth":{"chatgpt_plan_type":"pro200"}}"#);
        assert_eq!(
            extract_codex_jwt_plan_tier(&auth_claim, "").as_deref(),
            Some("Pro 200")
        );

        // 顶层 chatgpt_plan_type：go → Go。
        let top_level = make_test_jwt(r#"{"chatgpt_plan_type":"go"}"#);
        assert_eq!(
            extract_codex_jwt_plan_tier("", &top_level).as_deref(),
            Some("Go")
        );

        // 顶层 plan_type 兑底。
        let plan_type = make_test_jwt(r#"{"plan_type":"plus"}"#);
        assert_eq!(
            extract_codex_jwt_plan_tier(&plan_type, &plan_type).as_deref(),
            Some("Plus")
        );

        // 非法/非 JWT token → None。
        assert_eq!(extract_codex_jwt_plan_tier("garbage", "not.a.jwt"), None);
        assert_eq!(extract_codex_jwt_plan_tier("", ""), None);
    }

    #[test]
    fn classify_api_vendor_quota_target_matches_known_hosts() {
        use ApiVendorQuotaTarget as T;
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://open.bigmodel.cn/api/paas/v4")),
            Some(T::BigmodelCn)
        );
        // Legacy bigmodel.cn host (BIGMODEL_QUOTA_URL) classifies identically.
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://bigmodel.cn/api/paas/v4")),
            Some(T::BigmodelCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.z.ai/api/paas/v4")),
            Some(T::ZaiGlobal)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.deepseek.com")),
            Some(T::DeepSeek)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.moonshot.cn/v1")),
            Some(T::MoonshotCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.moonshot.ai/v1")),
            Some(T::MoonshotAi)
        );
        // Unsupported vendors, private relays and empty URLs must not classify.
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://ark.cn-beijing.volces.com/api/v3")),
            None
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://relay.example.com/v1")),
            None
        );
        assert_eq!(classify_api_vendor_quota_target(Some("   ")), None);
        assert_eq!(classify_api_vendor_quota_target(None), None);
    }

    #[test]
    fn classify_api_vendor_quota_target_recognizes_kimi_coding_plan_hosts() {
        use ApiVendorQuotaTarget as T;
        // Kimi Coding Plan API-key hosts: /coding, /coding/ and /coding/v1 all
        // classify to their regional target (I-069).
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.kimi.com/coding")),
            Some(T::KimiCodingCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.kimi.com/coding/")),
            Some(T::KimiCodingCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.kimi.com/coding/v1")),
            Some(T::KimiCodingCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.kimi.ai/coding/v1")),
            Some(T::KimiCodingGlobal)
        );
        // Moonshot balance hosts must keep their existing classification — no
        // misfire from the new kimi branches.
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.moonshot.cn/v1")),
            Some(T::MoonshotCn)
        );
        assert_eq!(
            classify_api_vendor_quota_target(Some("https://api.moonshot.ai/v1")),
            Some(T::MoonshotAi)
        );
        // A bare api.kimi.com host without the /coding prefix is not an
        // API-key quota target.
        assert_eq!(classify_api_vendor_quota_target(Some("https://api.kimi.com/v1")), None);
    }

    #[test]
    fn classify_pi_provider_quota_target_maps_pi_provider_ids() {
        use ApiVendorQuotaTarget as T;
        assert_eq!(
            classify_pi_provider_quota_target(Some("kimi-coding")),
            Some(T::KimiCodingCn)
        );
        assert_eq!(
            classify_pi_provider_quota_target(Some("zai-coding-cn")),
            Some(T::BigmodelCn)
        );
        assert_eq!(classify_pi_provider_quota_target(Some("zai")), Some(T::ZaiGlobal));
        assert_eq!(classify_pi_provider_quota_target(Some("deepseek")), Some(T::DeepSeek));
        // Unknown / blank / absent ids must not classify.
        assert_eq!(classify_pi_provider_quota_target(Some("unknown-provider")), None);
        assert_eq!(classify_pi_provider_quota_target(Some("   ")), None);
        assert_eq!(classify_pi_provider_quota_target(None), None);
    }

    #[test]
    fn parse_deepseek_balance_quota_parses_cny_and_usd_balances() {
        let val = json!({
            "is_available": true,
            "balance_infos": [
                {
                    "currency": "CNY",
                    "total_balance": "110.00",
                    "topped_up_balance": "100.00",
                    "granted_balance": "10.00"
                },
                {
                    "currency": "USD",
                    "total_balance": "5.50",
                    "granted_balance": "5.50"
                }
            ]
        });

        let snap = parse_deepseek_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("DeepSeek 余额"));
        assert_eq!(snap.windows.len(), 2);

        let cny = &snap.windows[0];
        assert_eq!(cny.id, "deepseek_balance");
        assert_eq!(cny.label, "余额 (CNY)");
        assert_eq!(cny.remaining_percent, 100);
        assert_eq!(
            cny.detail.as_deref(),
            Some("总 ¥110.00（充值 ¥100.00 + 赠送 ¥10.00）")
        );

        let usd = &snap.windows[1];
        assert_eq!(usd.id, "deepseek_balance_USD");
        assert_eq!(usd.label, "余额 (USD)");
        assert_eq!(usd.remaining_percent, 100);
        assert_eq!(usd.detail.as_deref(), Some("总 $5.50（赠送 $5.50）"));
    }

    #[test]
    fn parse_deepseek_balance_quota_marks_zero_balance_unavailable() {
        let val = json!({
            "is_available": false,
            "balance_infos": [{
                "currency": "CNY",
                "total_balance": "0.00"
            }]
        });

        let snap = parse_deepseek_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].remaining_percent, 0);
        assert_eq!(snap.windows[0].detail.as_deref(), Some("总 ¥0.00"));
    }

    #[test]
    fn parse_moonshot_balance_quota_parses_available_cash_and_voucher() {
        let val = json!({
            "data": {
                "available_balance": "3.00",
                "cash_balance": "5.00",
                "voucher_balance": "0.00",
                "currency": "CNY"
            }
        });

        let snap = parse_moonshot_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("Moonshot 余额"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].id, "moonshot_balance");
        assert_eq!(snap.windows[0].label, "余额 (CNY)");
        assert_eq!(snap.windows[0].remaining_percent, 100);
        assert_eq!(
            snap.windows[0].detail.as_deref(),
            Some("可用 ¥3.00 · 现金 ¥5.00 · 代金券 ¥0.00")
        );
    }

    #[test]
    fn parse_moonshot_balance_quota_reports_error_code_payload() {
        let val = json!({
            "error": {
                "message": "Invalid API key provided",
                "type": "invalid_request_error"
            }
        });

        let snap = parse_moonshot_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert_eq!(snap.error.as_deref(), Some("Invalid API key provided"));
    }

    #[test]
    fn sync_live_oauth_back_updates_rotated_codex_tokens_safely() {
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();

        let mut cx_payload = SecretPayload::default();
        cx_payload.files.insert(
            CODEX_AUTH_KEY.to_string(),
            json!({
                "auth_mode": "chatgpt",
                "last_refresh": "2026-11-24T10:00:00Z",
                "tokens": {
                    "access_token": "cx-old-acc",
                    "refresh_token": "cx-old-ref",
                    "account_id": "acct-cx-1"
                }
            })
            .to_string(),
        );
        // Older last_refresh rejected
        fs::write(
            home.join(".codex/auth.json"),
            json!({
                "auth_mode": "chatgpt",
                "last_refresh": "2026-11-24T09:00:00Z",
                "tokens": {
                    "access_token": "cx-stale",
                    "refresh_token": "cx-stale-ref",
                    "account_id": "acct-cx-1"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            !sync_codex_live_oauth(&mut cx_payload, &home, false)
                .unwrap()
                .0
        );

        // Mismatched account_id rejected
        fs::write(
            home.join(".codex/auth.json"),
            json!({
                "auth_mode": "chatgpt",
                "last_refresh": "2026-11-25T10:00:00Z",
                "tokens": {
                    "access_token": "cx-other",
                    "refresh_token": "cx-other-ref",
                    "account_id": "acct-cx-other"
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(
            !sync_codex_live_oauth(&mut cx_payload, &home, false)
                .unwrap()
                .0
        );

        // Matching account_id + newer last_refresh synced
        fs::write(
            home.join(".codex/auth.json"),
            json!({
                "auth_mode": "chatgpt",
                "last_refresh": "2026-11-25T10:00:00Z",
                "tokens": {
                    "access_token": "cx-new-acc",
                    "refresh_token": "cx-new-ref",
                    "account_id": "acct-cx-1"
                }
            })
            .to_string(),
        )
        .unwrap();
        let (cx_changed, _) = sync_codex_live_oauth(&mut cx_payload, &home, false).unwrap();
        assert!(cx_changed);
        assert!(cx_payload.files[CODEX_AUTH_KEY].contains("cx-new-ref"));
    }

    // ---- Kimi Code v2 (I-047) ----

    /// Real-shape `GET /coding/v1/usages` sample (wire keys confirmed from the
    /// official kimi CLI 2.8.1 parseQuotaEntry/parseBoosterWallet sources):
    /// four usage windows + booster wallet, no membership level -> plan_tier
    /// must stay None (the endpoint never reports a plan name).
    #[test]
    fn parse_kimi_code_usage_quota_extracts_windows_and_booster() {
        let usage = json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
                "limit_7d": {"used_ratio": "0.5", "reset_time": "2026-11-30T00:00:00Z"},
                "limit_month_total": {"used_ratio": 0.25},
                "limit_month_code": {"used_ratio": 0.4}
            },
            "boosterWallet": {
                "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
                "monthlyChargeLimitEnabled": true,
                "monthlyChargeLimit": {"priceInCents": 1000, "currency": "USD"},
                "monthlyUsed": {"priceInCents": 500, "currency": "USD"}
            }
        });

        let snap = parse_kimi_code_usage_quota(&usage, None, "2026-11-27T10:00:00Z".to_string());
        assert!(snap.supported);
        assert_eq!(snap.plan_tier, None, "no membership level -> no invented plan tier");
        assert_eq!(snap.account_email, None);
        assert_eq!(snap.windows.len(), 5);

        let w5h = snap.windows.iter().find(|w| w.id == "kimi_5h").unwrap();
        assert_eq!(w5h.remaining_percent, 90);
        assert_eq!(w5h.reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));

        let w7d = snap.windows.iter().find(|w| w.id == "kimi_7d").unwrap();
        assert_eq!(w7d.remaining_percent, 50, "numeric string used_ratio coerced");

        assert_eq!(
            snap.windows.iter().find(|w| w.id == "kimi_month_total").unwrap().remaining_percent,
            75
        );
        assert_eq!(
            snap.windows.iter().find(|w| w.id == "kimi_month_code").unwrap().remaining_percent,
            60
        );

        let booster = snap.windows.iter().find(|w| w.id == "kimi_booster").unwrap();
        assert_eq!(booster.remaining_percent, 50);
        let detail = booster.detail.as_deref().unwrap();
        assert!(detail.contains("USD 2.50 / USD 5.00"), "detail: {detail}");
        assert!(detail.contains("月充值上限已启用"));
        assert!(detail.contains("USD 10.00"), "monthly limit: {detail}");
        assert!(detail.contains("USD 10.00（已用 USD 5.00）"), "monthly used: {detail}");
    }

    /// Missing/foreign booster wallet and partial usages must degrade to only
    /// the windows that actually parsed; an absent usages map yields none.
    #[test]
    fn parse_kimi_code_usage_quota_degrades_partial_payloads() {
        let usage = json!({
            "usages": {
                "limit_5h": {"used_ratio": 1.0}
            },
            "boosterWallet": {"balance": {"type": "SUBSCRIPTION", "amount": 9_000_000}}
        });
        let snap = parse_kimi_code_usage_quota(&usage, Some("kimi-quota@example.com".into()), "t".into());
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 1, "non-BOOSTER wallet must not produce a window");
        assert_eq!(snap.windows[0].id, "kimi_5h");
        assert_eq!(snap.windows[0].remaining_percent, 0);
        assert_eq!(snap.account_email.as_deref(), Some("kimi-quota@example.com"));

        let empty = json!({"usages": {}});
        let snap = parse_kimi_code_usage_quota(&empty, None, "t".into());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert_eq!(snap.plan_tier, None);
    }

    /// Legacy fallback: top-level limits[] entries when the usages map is
    /// missing entirely.
    #[test]
    fn parse_kimi_code_usage_quota_falls_back_to_limits_array() {
        let usage = json!({
            "limits": [
                {"window": "5h", "used_ratio": 0.2, "reset_time": "2026-11-27T12:00:00Z"},
                {"type": "month_code", "usedRatio": "0.8"},
                {"name": "mystery", "label": "神秘额度", "used_ratio": 0.0}
            ]
        });
        let snap = parse_kimi_code_usage_quota(&usage, None, "t".into());
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].id, "kimi_5h");
        assert_eq!(snap.windows[0].remaining_percent, 80);
        assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));
        assert_eq!(snap.windows[1].id, "kimi_month_code");
        assert_eq!(snap.windows[1].remaining_percent, 20);
        assert_eq!(snap.windows[2].label, "神秘额度");
    }

    /// A non-object payload must produce an explicit error snapshot, never a
    /// panic and never an empty success.
    #[test]
    fn parse_kimi_code_usage_quota_rejects_non_object_payload() {
        let snap = parse_kimi_code_usage_quota(&json!("nope"), None, "t".into());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert!(snap.error.as_deref().unwrap().contains("不是 JSON 对象"));
    }

    /// Kimi managed OAuth refresh primitive (loopback): the request must carry
    /// the documented form fields + X-Msh identity headers.
    #[tokio::test]
    async fn refresh_kimi_token_loopback_sends_documented_form() {
        use crate::db::Db;
        use crate::oauth::{refresh_kimi_token_with_client, OAuthManager};
        use crate::crypto::CryptoService;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = json!({
                "access_token": "kimi_new_acc",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
            let _ = req;
        });

        let tmp = tempdir().unwrap();
        let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
        let manager = OAuthManager::new(db, crypto);
        let refreshed = refresh_kimi_token_with_client(
            manager.http_client(),
            &format!("http://{addr}/api/oauth/token"),
            "kimi_old_ref",
            Some("device-1"),
        )
        .await
        .unwrap();
        assert_eq!(refreshed["access_token"], "kimi_new_acc");
        // Refresh response without refresh_token falls back to the previous one.
        assert_eq!(refreshed["refresh_token"], "kimi_old_ref");
    }

    fn kimi_quota_test_state(
        tmp: &tempfile::TempDir,
    ) -> (AppState, crate::db::ProfileRow) {
        use crate::config::AppConfig;
        use crate::crypto::CryptoService;
        use crate::db::Db;
        use crate::herdr::HerdrClient;
        use crate::models::ProfileSummary;
        use crate::oauth::OAuthManager;

        let home = tmp.path().join("home");
        let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = Db::open(&tmp.path().join("panel.db")).unwrap();
        let state = AppState {
            config: AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: HerdrClient::new(home.clone()),
            oauth: OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };
        let now = "2026-11-27T10:00:00Z".to_string();
        let row = crate::db::ProfileRow {
            summary: ProfileSummary {
                id: "kimi-quota-1".into(),
                agent: AgentKind::Kimi,
                name: "Kimi OAuth".into(),
                auth_kind: AuthKind::OAuth,
                base_url: None,
                model: Some("kimi-code/kimi-for-coding".into()),
                credential_hint: Some("Kimi Code OAuth".into()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now,
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: Vec::new(),
        };
        (state, row)
    }

    /// A fresh (far-from-expiry) Kimi token must short-circuit: Ok(false),
    /// payload untouched, zero network (no listener exists at all).
    #[tokio::test]
    async fn ensure_fresh_kimi_skips_fresh_token_without_network() {
        use crate::models::SecretPayload;
        use std::collections::HashMap;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, row) = kimi_quota_test_state(&tmp);
        let mut files = HashMap::new();
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": "kimi-acc-1",
                "refresh_token": "kimi-ref-1",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        );
        let mut payload = SecretPayload {
            files,
            ..Default::default()
        };
        let before = payload.files.clone();

        let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
            .await
            .unwrap();
        assert!(!refreshed, "fresh token must not trigger a refresh");
        assert_eq!(payload.files, before);
    }

    /// force=true with no stored refresh token must fail with the documented
    /// refresh-unavailable error (offline: never reaches the auth endpoint).
    #[tokio::test]
    async fn ensure_fresh_kimi_force_without_refresh_token_bails() {
        use crate::models::SecretPayload;
        use std::collections::HashMap;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, row) = kimi_quota_test_state(&tmp);
        let mut files = HashMap::new();
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({"access_token": "kimi-acc-only"}).to_string(),
        );
        let mut payload = SecretPayload {
            files,
            ..Default::default()
        };

        let err = ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("无法自动续期"), "err: {err}");
    }

    /// Kimi OAuth card quota fetch end-to-end against a loopback usages
    /// endpoint: base_url must come from the payload's config.toml
    /// (providers."managed:kimi-code".base_url override), the access token
    /// rides the Authorization header, and windows parse through the official
    /// wire shape. Fresh token => no refresh, no host writes.
    #[tokio::test]
    async fn fetch_profile_quota_kimi_uses_config_base_url_and_parses_usages() {
        use crate::models::SecretPayload;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_task = hit.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let req_lower = req.to_ascii_lowercase();
            assert!(req_lower.contains("get /usages"), "req: {req}");
            assert!(req_lower.contains("authorization: bearer kimi-acc-1"), "req: {req}");
            hit_task.store(true, Ordering::SeqCst);
            let body = json!({
                "usages": {
                    "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
                    "limit_7d": {"used_ratio": 0.5},
                    "limit_month_total": {"used_ratio": 0.25},
                    "limit_month_code": {"used_ratio": 0.4}
                },
                "boosterWallet": {
                    "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
                    "monthlyChargeLimitEnabled": false
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let mut files = HashMap::new();
        files.insert(
            KIMI_CONFIG_KEY.to_string(),
            format!(
                "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
            ),
        );
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": "kimi-acc-1",
                "refresh_token": "kimi-ref-1",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            ..Default::default()
        };
        let encrypted = state.crypto.encrypt_json(&payload).unwrap();
        row.encrypted_payload = encrypted.into_bytes();
        state.db.insert_profile(&row).unwrap();

        let snap = fetch_profile_quota(&state, &row).await.unwrap();
        assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 5);
        assert_eq!(snap.windows[0].id, "kimi_5h");
        assert_eq!(snap.windows[0].remaining_percent, 90);
        assert!(snap.windows.iter().any(|w| w.id == "kimi_booster"));
        assert_eq!(snap.plan_tier, None);
    }

    /// Kimi Coding Plan API-key quota fetch end-to-end over loopback (I-069):
    /// Bearer <api_key> + Accept headers hit the usages endpoint, the official
    /// wire shape parses into the five windows (4 usages + booster), and a 403
    /// maps to is_forbidden without ever echoing the api_key.
    #[tokio::test]
    async fn fetch_kimi_coding_vendor_quota_parses_usages_and_marks_forbidden() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let usage_body = json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
                "limit_7d": {"used_ratio": "0.5", "reset_time": "2026-11-30T00:00:00Z"},
                "limit_month_total": {"used_ratio": 0.25},
                "limit_month_code": {"used_ratio": 0.4}
            },
            "boosterWallet": {
                "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
                "monthlyChargeLimitEnabled": true,
                "monthlyChargeLimit": {"priceInCents": 1000, "currency": "USD"},
                "monthlyUsed": {"priceInCents": 500, "currency": "USD"}
            }
        })
        .to_string();

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hit_ok = Arc::new(AtomicBool::new(false));
        let hit_task = hit_ok.clone();
        let req_count = Arc::new(AtomicUsize::new(0));
        let count_task = req_count.clone();
        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut s, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let req_lower = req.to_ascii_lowercase();
                assert!(req_lower.contains("get /coding/v1/usages"), "req: {req}");
                assert!(
                    req_lower.contains("authorization: bearer sk-test-kimi-key"),
                    "req: {req}"
                );
                assert!(req_lower.contains("accept: application/json"), "req: {req}");
                let resp = if count_task.fetch_add(1, Ordering::SeqCst) == 0 {
                    hit_task.store(true, Ordering::SeqCst);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        usage_body.len(),
                        usage_body
                    )
                } else {
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let http = reqwest::Client::new();
        let url = format!("http://{addr}/coding/v1/usages");
        let ok = fetch_kimi_coding_vendor_quota_at(
            &http,
            &url,
            "sk-test-kimi-key",
            "2026-11-27T10:00:00Z".to_string(),
        )
        .await
        .unwrap();
        assert!(hit_ok.load(Ordering::SeqCst), "usages endpoint must be hit");
        assert!(ok.supported);
        assert!(ok.error.is_none());
        assert!(!ok.is_forbidden);
        assert_eq!(ok.windows.len(), 5);
        let w5h = ok.windows.iter().find(|w| w.id == "kimi_5h").unwrap();
        assert_eq!(w5h.remaining_percent, 90);
        assert_eq!(w5h.reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));
        assert_eq!(
            ok.windows.iter().find(|w| w.id == "kimi_month_total").unwrap().remaining_percent,
            75
        );
        assert_eq!(
            ok.windows.iter().find(|w| w.id == "kimi_month_code").unwrap().remaining_percent,
            60
        );
        let booster = ok.windows.iter().find(|w| w.id == "kimi_booster").unwrap();
        assert_eq!(booster.remaining_percent, 50);
        let detail = booster.detail.as_deref().unwrap();
        assert!(detail.contains("USD 2.50 / USD 5.00"), "detail: {detail}");

        let forbidden = fetch_kimi_coding_vendor_quota_at(
            &http,
            &url,
            "sk-test-kimi-key",
            "2026-11-27T10:00:00Z".to_string(),
        )
        .await
        .unwrap();
        assert!(forbidden.supported);
        assert!(forbidden.is_forbidden, "403 must set is_forbidden");
        assert!(forbidden.windows.is_empty());
        let err = forbidden.error.as_deref().unwrap_or_default();
        assert!(err.contains("403"), "err: {err}");
        assert!(!err.contains("sk-test-kimi-key"), "api_key must never be echoed: {err}");
    }

    // ---- I-094：Claude 合规化（契约 S2 单测 ①；062 S3 更新为原生 statusLine 读盘） ----

    /// Claude OAuth 卡 `fetch_profile_quota` 必须零网络：非 ApiKey 卡改走原生
    /// statusLine `rate_limits` 纯本地读盘通道（无缓存时返回 `supported: true`
    /// 空窗口零网络引导文案）；payload 故意携带过期 token + RT：任何存活的
    /// 伪造查额/代发刷新路径都会发起网络请求。`ensure_fresh_token(force=false)`
    /// 恒 Ok(false)、force=true 明确拒止；`sync_live_oauth_back_to_profile` 对
    /// Claude 零回写；Claude ApiKey 卡仍走第三方厂商余额分支（以不可分类
    /// base_url 的厂商不支持快照实证 ApiKey 分支优先序未被短路影响）。
    #[tokio::test]
    async fn claude_quota_compliance_short_circuits_zero_network() {
        use crate::config::AppConfig;
        use crate::crypto::CryptoService;
        use crate::db::Db;
        use crate::herdr::HerdrClient;
        use crate::models::ProfileSummary;
        use crate::oauth::OAuthManager;
        use std::collections::HashMap;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = Db::open(&tmp.path().join("panel.db")).unwrap();
        let state = AppState {
            config: AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: HerdrClient::new(home.clone()),
            oauth: OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };
        let now = Utc::now().to_rfc3339();
        let mk_row = |id: &str, auth_kind: AuthKind, encrypted: Vec<u8>| ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent: AgentKind::Claude,
                name: format!("Claude {id}"),
                auth_kind,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: encrypted,
        };

        // 1. Claude OAuth 卡：过期 token + RT。
        let creds = json!({
            "claudeAiOauth": {
                "accessToken": "cl-expired-acc",
                "refreshToken": "cl-refresh-me",
                "expiresAt": 1i64
            }
        });
        let mut files = HashMap::new();
        files.insert(
            crate::providers::claude::CREDENTIALS_KEY.to_string(),
            creds.to_string(),
        );
        let oauth_payload = SecretPayload {
            files,
            ..Default::default()
        };
        let row = mk_row(
            "claude-oauth-1",
            AuthKind::OAuth,
            state.crypto.encrypt_json(&oauth_payload).unwrap().into_bytes(),
        );
        state.db.insert_profile(&row).unwrap();

        let snap = fetch_profile_quota(&state, &row).await.unwrap();
        assert!(snap.supported, "无缓存读数时必须 supported=true 引导");
        assert!(snap.windows.is_empty());
        assert!(snap.plan_tier.is_none());
        let err = snap.error.as_deref().unwrap_or_default();
        // 062 S3：零网络引导文案锁死为原生 statusLine 读盘措辞。
        assert!(err.contains("statusLine"), "err: {err}");
        assert!(err.contains("零网络"), "err: {err}");
        assert!(err.contains("claude CLI"), "err: {err}");
        // G1 禁词红线：文案绝不回退成内部端点字面量（字面量经 concat 拼接，
        // 保证本静态门禁扫描自身零命中）。
        let forbidden_endpoint = concat!("/api/oauth", "/usage");
        assert!(!err.contains(forbidden_endpoint), "err: {err}");

        // 2. ensure_fresh：force=false 恒 Ok(false)；force=true 明确拒止。
        let mut payload = oauth_payload.clone();
        let fresh = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
            .await
            .unwrap();
        assert!(!fresh);
        let force_err = ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
            .await
            .unwrap_err();
        assert!(
            force_err.to_string().contains("面板不再代发刷新请求"),
            "err: {force_err}"
        );

        // 3. sync_live_oauth_back_to_profile 对 Claude 零回写（DB 密文不变）。
        let before = state.db.get_profile("claude-oauth-1").unwrap().unwrap();
        let changed = sync_live_oauth_back_to_profile(
            &state,
            "claude-oauth-1",
            AgentKind::Claude,
            &home,
            false,
        )
        .unwrap();
        assert!(!changed);
        let after = state.db.get_profile("claude-oauth-1").unwrap().unwrap();
        assert_eq!(before.encrypted_payload, after.encrypted_payload);

        // 4. Claude ApiKey 卡：仍走第三方厂商余额分支（不可分类 base_url →
        //    厂商不支持快照，而非 I-094 快照）。
        let api_payload = SecretPayload {
            api_key: Some("sk-claude-glm-test".to_string()),
            base_url: Some("https://relay.example.com/v1".to_string()),
            ..Default::default()
        };
        let api_row = mk_row(
            "claude-apikey-1",
            AuthKind::ApiKey,
            state.crypto.encrypt_json(&api_payload).unwrap().into_bytes(),
        );
        let api_snap = fetch_profile_quota(&state, &api_row).await.unwrap();
        assert!(!api_snap.supported);
        let api_err = api_snap.error.as_deref().unwrap_or_default();
        assert!(
            api_err.contains("该 API 供应商暂未开放公开余额查询接口"),
            "err: {api_err}"
        );
        assert!(
            !api_err.contains("I-094") && !api_err.contains("statusLine"),
            "ApiKey 卡不得落入 I-094 短路或 statusLine 通道: {api_err}"
        );
    }

    // ---- 062 S3：Claude 原生 statusLine 额度读盘单测（来源 1 / 来源 2 / 防串号 / 容错） ----

    /// 来源 1：独立副号目录内的钩子落盘 `codinghub-rate-limits.json` 直接
    /// 采纳：两窗口剩余百分比换算（25→75 / 60→40）、epoch `resets_at` 转
    /// RFC3339、计划档位与邮箱来自账号目录自身身份文件。
    #[test]
    fn claude_statusline_source1_account_file_parses_windows() {
        use std::fs;
        use tempfile::tempdir;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let account = tmp.path().join("accounts/claude-sub-1");
        fs::create_dir_all(&account).unwrap();
        fs::write(
            account.join(".claude.json"),
            json!({"oauthAccount": {"accountUuid": "uuid-sub-1", "emailAddress": "sub1@example.com"}})
                .to_string(),
        )
        .unwrap();
        fs::write(
            account.join(".credentials.json"),
            json!({"claudeAiOauth": {"subscriptionType": "default_claude_pro", "rateLimitTier": "default_claude_max_5x"}})
                .to_string(),
        )
        .unwrap();
        fs::write(
            account.join("codinghub-rate-limits.json"),
            json!({
                "rate_limits": {
                    "five_hour": {"used_percentage": 25.0, "resets_at": 1795520000i64},
                    "seven_day": {"used_percentage": 60.0}
                }
            })
            .to_string(),
        )
        .unwrap();

        let mut payload = SecretPayload::default();
        payload
            .extra_env
            .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
        let snap = read_claude_statusline_quota(&home, &payload, "2026-01-01T00:00:00+08:00".to_string());

        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].id, "five_hour");
        assert_eq!(snap.windows[0].label, "5 小时窗口");
        assert_eq!(snap.windows[0].remaining_percent, 75);
        assert_eq!(
            snap.windows[0].reset_at,
            DateTime::<Utc>::from_timestamp(1795520000, 0).map(|dt| dt.to_rfc3339())
        );
        assert_eq!(snap.windows[0].detail, None);
        assert_eq!(snap.windows[0].group, None);
        assert_eq!(snap.windows[1].id, "seven_day");
        assert_eq!(snap.windows[1].label, "7 天窗口");
        assert_eq!(snap.windows[1].remaining_percent, 40);
        assert_eq!(snap.windows[1].reset_at, None);
        assert_eq!(snap.plan_tier.as_deref(), Some("Max 5x"));
        assert_eq!(snap.account_email.as_deref(), Some("sub1@example.com"));
    }

    /// 来源 2：宿主主号读 `<user_home>/.herdr/statusline-last.json`，本地
    /// `oauthAccount.accountUuid` 与 `_herdr.account.id` 相等才采纳；
    /// `account_email` 为空时以 `_herdr.account.label` 回填；RFC3339 字符串
    /// `resets_at` 原样保留。
    #[test]
    fn claude_statusline_source2_herdr_last_json_adopts_matching_uuid() {
        use std::fs;
        use tempfile::tempdir;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/.claude.json"),
            json!({"oauthAccount": {"accountUuid": "uuid-host-1"}}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(home.join(".herdr")).unwrap();
        fs::write(
            home.join(".herdr/statusline-last.json"),
            json!({
                "_herdr": {"account": {"id": "uuid-host-1", "label": "host-label@example.com"}},
                "rate_limits": {"five_hour": {"used_percentage": 10.0, "resets_at": "2027-01-01T00:00:00Z"}}
            })
            .to_string(),
        )
        .unwrap();

        // 存量非零拷贝卡：payload 无 PANEL_ACCOUNT_DIR → 宿主主号语义。
        let payload = SecretPayload::default();
        let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());

        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].id, "five_hour");
        assert_eq!(snap.windows[0].remaining_percent, 90);
        assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert_eq!(snap.account_email.as_deref(), Some("host-label@example.com"));
    }

    /// 防串号对抗：独立副号（UUID 不匹配 / 本地 UUID 缺失）与宿主主号
    /// （本地 UUID 与 herdr 记录不一致）都必须拒绝来源 2 读数，回落到
    /// supported=true 空窗口引导文案，绝不误吃他号额度。
    #[test]
    fn claude_statusline_isolated_account_rejects_cross_account_herdr_reads() {
        use std::fs;
        use tempfile::tempdir;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".herdr")).unwrap();
        let herdr_payload = json!({
            "_herdr": {"account": {"id": "uuid-host", "label": "host@example.com"}},
            "rate_limits": {"five_hour": {"used_percentage": 10.0}}
        })
        .to_string();
        fs::write(home.join(".herdr/statusline-last.json"), &herdr_payload).unwrap();

        // 场景 1：独立副号 uuid-sub ≠ herdr 记录的 uuid-host → 拒绝。
        let account = tmp.path().join("accounts/sub");
        fs::create_dir_all(&account).unwrap();
        fs::write(
            account.join(".claude.json"),
            json!({"oauthAccount": {"accountUuid": "uuid-sub"}}).to_string(),
        )
        .unwrap();
        let mut payload = SecretPayload::default();
        payload
            .extra_env
            .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
        let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
        assert!(snap.supported, "无可用读数仍须 supported=true 引导");
        assert!(snap.windows.is_empty());
        assert!(snap.error.unwrap_or_default().contains("statusLine"));

        // 场景 2：独立副号本地缺 .claude.json（UUID 缺失）→ 同样拒绝。
        let account_no_id = tmp.path().join("accounts/sub-no-id");
        fs::create_dir_all(&account_no_id).unwrap();
        let mut payload_no_id = SecretPayload::default();
        payload_no_id.extra_env.insert(
            PANEL_ACCOUNT_DIR_ENV.to_string(),
            account_no_id.display().to_string(),
        );
        let snap = read_claude_statusline_quota(&home, &payload_no_id, "t".to_string());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());

        // 场景 3：宿主主号本地 UUID（uuid-other）与 herdr 记录（uuid-host）
        // 均有值但不相等 → 拒绝。
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude/.claude.json"),
            json!({"oauthAccount": {"accountUuid": "uuid-other"}}).to_string(),
        )
        .unwrap();
        let snap = read_claude_statusline_quota(&home, &SecretPayload::default(), "t".to_string());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
    }

    /// 容错：身份/读数文件全部畸形（坏 JSON / used_percentage 非数值）时
    /// 不 panic、不报错，静默回落 supported=true 空窗口引导快照。
    #[test]
    fn claude_statusline_tolerates_malformed_json_and_invalid_windows() {
        use std::fs;
        use tempfile::tempdir;
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let account = tmp.path().join("accounts/broken");
        fs::create_dir_all(&account).unwrap();
        fs::write(account.join(".claude.json"), "{not-json").unwrap();
        fs::write(account.join(".credentials.json"), "][").unwrap();
        fs::write(account.join("codinghub-rate-limits.json"), "{{{").unwrap();
        fs::create_dir_all(home.join(".herdr")).unwrap();
        fs::write(home.join(".herdr/statusline-last.json"), "oops").unwrap();

        let mut payload = SecretPayload::default();
        payload
            .extra_env
            .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
        let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert!(snap.plan_tier.is_none());
        assert!(snap.account_email.is_none());
        assert!(snap.error.unwrap_or_default().contains("statusLine"));

        // 畸形窗口（used_percentage 非数值）同样零命中并回落引导文案。
        fs::write(
            account.join("codinghub-rate-limits.json"),
            json!({"rate_limits": {"five_hour": {"used_percentage": "25"}}}).to_string(),
        )
        .unwrap();
        let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
    }

    // ---- I-089：Kimi 存量默认卡盘上优先回采（契约 S2 单测 ②） ----

    /// 活跃默认存量卡的盘上 RT 已被原生 CLI 轮换且未过期 ⇒ ensure_fresh_kimi
    /// 先回采盘上新 token 直接同步回库并返回 Ok(false)，零网络发包（本测试
    /// 不存在任何监听器；若误触发刷新，对 auth.kimi.com 的请求必然失败）。
    #[tokio::test]
    async fn kimi_active_default_harvests_rotated_disk_token_without_network() {
        use std::collections::HashMap;
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        row.summary.is_active_default = true;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
        fs::write(
            home.join(".kimi/credentials/kimi-code.json"),
            json!({
                "access_token": "acc-disk-new",
                "refresh_token": "rt-disk-new",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        )
        .unwrap();

        let mut payload = SecretPayload {
            files: HashMap::from([(
                KIMI_CODE_CREDENTIALS_KEY.to_string(),
                json!({
                    "access_token": "acc-db-old",
                    "refresh_token": "rt-db-old",
                    "expires_at": Utc::now().timestamp() - 1000
                })
                .to_string(),
            )]),
            ..Default::default()
        };
        row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
            .await
            .unwrap();
        assert!(!refreshed, "盘上未过期新 token 必须免刷新（零网络）");

        // 回采已同步回库：DB 里的 RT 是盘上轮换后的新 RT，绝非库里旧 RT。
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        let db_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&db_row.encrypted_payload).unwrap())
            .unwrap();
        let db_creds: Value =
            serde_json::from_str(&db_payload.files[KIMI_CODE_CREDENTIALS_KEY]).unwrap();
        assert_eq!(db_creds["refresh_token"], "rt-disk-new");
        assert_eq!(db_creds["access_token"], "acc-disk-new");
    }

    /// 盘上 RT 已轮换但 token 已过期 ⇒ ensure_fresh_kimi 用盘上**新 RT** 发
    /// 刷新（绝不拿库里旧 RT 撞 400 invalid_grant），并双向原子写回 DB 与
    /// 宿主活文件。loopback 回声端点实证请求体里的 refresh_token。
    #[tokio::test]
    async fn kimi_expired_disk_token_refreshes_with_disk_rt_loopback() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::{Arc, Mutex};
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let observed = Arc::new(Mutex::new(String::new()));
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        {
            let observed = observed.clone();
            tokio::spawn(async move {
                let (mut s, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                *observed.lock().unwrap() = req;
                let body = json!({
                    "access_token": "acc-mock-2",
                    "refresh_token": "rt-mock-2",
                    "expires_in": 7200
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        row.summary.is_active_default = true;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
        fs::write(
            home.join(".kimi/credentials/kimi-code.json"),
            json!({
                "access_token": "acc-disk-old",
                "refresh_token": "rt-disk-new",
                "expires_at": Utc::now().timestamp() - 10
            })
            .to_string(),
        )
        .unwrap();

        let mut payload = SecretPayload {
            files: HashMap::from([(
                KIMI_CODE_CREDENTIALS_KEY.to_string(),
                json!({
                    "access_token": "acc-db-old",
                    "refresh_token": "rt-db-old",
                    "expires_at": Utc::now().timestamp() - 1000
                })
                .to_string(),
            )]),
            ..Default::default()
        };
        row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_kimi_at(
            &state,
            &row,
            &mut payload,
            false,
            &format!("http://{addr}/api/oauth/token"),
        )
        .await
        .unwrap();
        assert!(refreshed);

        // 刷新请求携带的是盘上轮换后的新 RT，绝不是库里旧 RT。
        let req = observed.lock().unwrap().clone();
        let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
        assert!(form.contains("refresh_token=rt-disk-new"), "form: {form}");
        assert!(
            !form.contains("rt-db-old"),
            "stale DB RT must never be sent: {form}"
        );

        // DB 双向写回：payload 与 DB 均为 mock 轮换后的新 token 对。
        assert!(payload.files[KIMI_CODE_CREDENTIALS_KEY].contains("rt-mock-2"));
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        let db_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&db_row.encrypted_payload).unwrap())
            .unwrap();
        assert!(db_payload.files[KIMI_CODE_CREDENTIALS_KEY].contains("rt-mock-2"));

        // 宿主活文件同步写回（is_active_default 双向原子回写）。
        let disk = fs::read_to_string(home.join(".kimi/credentials/kimi-code.json")).unwrap();
        assert!(disk.contains("rt-mock-2"), "disk: {disk}");
    }

    // ---- D-017：零拷贝 Kimi 卡（契约 S2 单测 ③） ----

    /// 零拷贝 Kimi 卡直接读写 accountDir/credentials/kimi-code.json：刷新用
    /// 盘上 RT、原子回写盘上文件（0600），SQLite 密文与 payload 均不留轮换 RT。
    #[tokio::test]
    async fn kimi_zero_copy_card_reads_writes_account_dir_only() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::{Arc, Mutex};
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let observed = Arc::new(Mutex::new(String::new()));
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        {
            let observed = observed.clone();
            tokio::spawn(async move {
                let (mut s, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                *observed.lock().unwrap() = req;
                let body = json!({
                    "access_token": "zc-acc-mock",
                    "refresh_token": "zc-rt-mock",
                    "expires_in": 7200
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let account_dir = tmp.path().join("account-kimi");
        fs::create_dir_all(account_dir.join("credentials")).unwrap();
        fs::write(
            account_dir.join("credentials/kimi-code.json"),
            json!({
                "access_token": "zc-acc-old",
                "refresh_token": "zc-rt-old",
                "expires_at": Utc::now().timestamp() - 10
            })
            .to_string(),
        )
        .unwrap();

        let stale_db_creds = json!({
            "access_token": "db-acc",
            "refresh_token": "db-rt",
            "expires_at": Utc::now().timestamp() - 9999
        })
        .to_string();
        let mut payload = SecretPayload {
            files: HashMap::from([(KIMI_CODE_CREDENTIALS_KEY.to_string(), stale_db_creds.clone())]),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        row.encrypted_payload = cipher_before.clone();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_kimi_at(
            &state,
            &row,
            &mut payload,
            false,
            &format!("http://{addr}/api/oauth/token"),
        )
        .await
        .unwrap();
        assert!(refreshed);

        // 刷新请求携带盘上 RT，绝不携带 SQLite 陈旧副本 RT。
        let req = observed.lock().unwrap().clone();
        let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
        assert!(form.contains("refresh_token=zc-rt-old"), "form: {form}");
        assert!(!form.contains("db-rt"), "stale DB RT must never be sent: {form}");

        // 盘上文件原子回写新 token 对，权限 0600。
        let disk_path = account_dir.join("credentials/kimi-code.json");
        let disk = fs::read_to_string(&disk_path).unwrap();
        assert!(disk.contains("zc-rt-mock"), "disk: {disk}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&disk_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // SQLite 不留轮换 RT：密文逐字节不变；payload 内存副本亦不被改写。
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        assert_eq!(db_row.encrypted_payload, cipher_before);
        assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
    }

    /// 零拷贝 Kimi 卡盘上 token 未过期 ⇒ Ok(false) 零网络，SQLite 密文不变。
    #[tokio::test]
    async fn kimi_zero_copy_fresh_disk_token_skips_refresh_without_network() {
        use std::collections::HashMap;
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let account_dir = tmp.path().join("account-kimi");
        fs::create_dir_all(account_dir.join("credentials")).unwrap();
        fs::write(
            account_dir.join("credentials/kimi-code.json"),
            json!({
                "access_token": "zc-acc-live",
                "refresh_token": "zc-rt-live",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        )
        .unwrap();

        let stale_db_creds = json!({
            "access_token": "db-acc",
            "refresh_token": "db-rt",
            "expires_at": Utc::now().timestamp() - 9999
        })
        .to_string();
        let mut payload = SecretPayload {
            files: HashMap::from([(KIMI_CODE_CREDENTIALS_KEY.to_string(), stale_db_creds.clone())]),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        row.encrypted_payload = cipher_before.clone();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
            .await
            .unwrap();
        assert!(!refreshed, "fresh disk token must not trigger refresh");
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        assert_eq!(db_row.encrypted_payload, cipher_before);
        assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
    }

    /// 零拷贝 Kimi host_default 卡（`PANEL_ACCOUNT_DIR=__HOST_DEFAULT__`）
    /// 盘上（`.kimi-code` v2 布局）token 未过期 ⇒ 经哨兵解析直读宿主活文件，
    /// Ok(false) 零网络、零 DB 密文变化——即使 `is_active_default` 也绝不
    /// 触发 legacy 回采把宿主活 RT 回写 SQLite（D-017 权威源回归钉）。
    #[tokio::test]
    async fn kimi_host_default_zero_copy_fresh_disk_token_never_touches_db() {
        use std::collections::HashMap;
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        row.summary.is_active_default = true;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".kimi-code/credentials")).unwrap();
        fs::write(
            home.join(".kimi-code/credentials/kimi-code.json"),
            json!({
                "access_token": "hd-acc-live",
                "refresh_token": "hd-rt-live",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        )
        .unwrap();

        let stale_db_creds = json!({
            "access_token": "db-acc-stale",
            "refresh_token": "db-rt-stale",
            "expires_at": Utc::now().timestamp() - 9999
        })
        .to_string();
        let mut payload = SecretPayload {
            files: HashMap::from([(
                KIMI_CODE_CREDENTIALS_KEY.to_string(),
                stale_db_creds.clone(),
            )]),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                "__HOST_DEFAULT__".to_string(),
            )]),
            ..Default::default()
        };
        let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        row.encrypted_payload = cipher_before.clone();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
            .await
            .unwrap();
        assert!(!refreshed, "fresh host-default disk token must skip refresh");

        // 零 DB 密文变化：legacy 回采（把盘上活 RT 写进 SQLite）不得发生。
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        assert_eq!(db_row.encrypted_payload, cipher_before);
        assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);

        // 盘上活文件保持原样。
        let disk = fs::read_to_string(home.join(".kimi-code/credentials/kimi-code.json")).unwrap();
        assert!(disk.contains("hd-rt-live"), "disk: {disk}");
    }

    /// 零拷贝 Kimi host_default 卡盘上（`.kimi` 主布局）token 已过期 ⇒ 用盘上
    /// RT 经 loopback 刷新，结果只原子回写盘上活文件；SQLite 密文逐字节不变，
    /// `is_active_default` 也不触发 legacy 双向回写（D-017：轮换 RT 不进库）。
    #[tokio::test]
    async fn kimi_host_default_zero_copy_expired_token_refresh_writes_disk_only() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::{Arc, Mutex};
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let observed = Arc::new(Mutex::new(String::new()));
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        {
            let observed = observed.clone();
            tokio::spawn(async move {
                let (mut s, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                *observed.lock().unwrap() = req;
                let body = json!({
                    "access_token": "hd-acc-mock",
                    "refresh_token": "hd-rt-mock",
                    "expires_in": 7200
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        row.summary.is_active_default = true;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
        fs::write(
            home.join(".kimi/credentials/kimi-code.json"),
            json!({
                "access_token": "hd-acc-old",
                "refresh_token": "hd-rt-disk",
                "expires_at": Utc::now().timestamp() - 10
            })
            .to_string(),
        )
        .unwrap();

        let stale_db_creds = json!({
            "access_token": "db-acc-stale",
            "refresh_token": "db-rt-stale",
            "expires_at": Utc::now().timestamp() - 9999
        })
        .to_string();
        let mut payload = SecretPayload {
            files: HashMap::from([(
                KIMI_CODE_CREDENTIALS_KEY.to_string(),
                stale_db_creds.clone(),
            )]),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                "__HOST_DEFAULT__".to_string(),
            )]),
            ..Default::default()
        };
        let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        row.encrypted_payload = cipher_before.clone();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_kimi_at(
            &state,
            &row,
            &mut payload,
            false,
            &format!("http://{addr}/api/oauth/token"),
        )
        .await
        .unwrap();
        assert!(refreshed);

        // 刷新请求携带盘上 RT，绝不携带 SQLite 陈旧副本 RT。
        let req = observed.lock().unwrap().clone();
        let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
        assert!(form.contains("refresh_token=hd-rt-disk"), "form: {form}");
        assert!(
            !form.contains("db-rt-stale"),
            "stale DB RT must never be sent: {form}"
        );

        // 只写盘：宿主活文件原子回写 mock 轮换后的新 token 对。
        let disk = fs::read_to_string(home.join(".kimi/credentials/kimi-code.json")).unwrap();
        assert!(disk.contains("hd-rt-mock"), "disk: {disk}");
        assert!(disk.contains("hd-acc-mock"), "disk: {disk}");

        // 零 DB 密文变化：legacy 双向回写（is_active_default）不得发生。
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        assert_eq!(db_row.encrypted_payload, cipher_before);
        assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
    }

    /// 零拷贝 Kimi 卡的 fetch_profile_quota：Bearer 直取盘上活 token（而非
    /// SQLite 陈旧副本），经 loopback usages 端点实证并解析出额度窗口。
    #[tokio::test]
    async fn kimi_zero_copy_quota_fetch_bears_disk_token() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_task = hit.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let req_lower = req.to_ascii_lowercase();
            assert!(
                req_lower.contains("authorization: bearer zc-acc-live"),
                "req: {req}"
            );
            hit_task.store(true, Ordering::SeqCst);
            let body = json!({
                "usages": {
                    "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-29T12:00:00Z"},
                    "limit_7d": {"used_ratio": 0.5}
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let account_dir = tmp.path().join("account-kimi");
        fs::create_dir_all(account_dir.join("credentials")).unwrap();
        fs::write(
            account_dir.join("credentials/kimi-code.json"),
            json!({
                "access_token": "zc-acc-live",
                "refresh_token": "zc-rt-live",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        )
        .unwrap();

        let mut files = HashMap::new();
        files.insert(
            KIMI_CONFIG_KEY.to_string(),
            format!(
                "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
            ),
        );
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": "db-acc-stale",
                "refresh_token": "db-rt",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        );
        let payload = SecretPayload {
            files,
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        state.db.insert_profile(&row).unwrap();

        let snap = fetch_profile_quota(&state, &row).await.unwrap();
        assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
        assert!(snap.supported);
        assert!(!snap.windows.is_empty());
        assert_eq!(snap.windows[0].id, "kimi_5h");
        assert_eq!(snap.windows[0].remaining_percent, 90);
    }

    // ---- I-151: OpenCode Go quota ----

    #[test]
    fn classify_api_vendor_quota_target_recognizes_opencode_go_and_excludes_non_go() {
        use ApiVendorQuotaTarget as T;
        assert_eq!(T::OpenCodeGo.quota_url(), "https://opencode.ai/inference/go/v1/usage");

        for positive in [
            "https://opencode.ai/zen/go",
            "https://opencode.ai/zen/go/",
            "https://opencode.ai/zen/go/v1",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/go/v1",
            "HTTPS://OPENCODE.AI:443/ZEN/GO/V1?foo=bar#frag",
            "https://api.opencode.ai/inference/go/v1/",
            "opencode.ai/zen/go",
        ] {
            assert_eq!(
                classify_api_vendor_quota_target(Some(positive)),
                Some(T::OpenCodeGo),
                "expected OpenCodeGo for {positive}"
            );
        }

        for negative in [
            "https://opencode.ai/zen",
            "https://opencode.ai/zen/v1",
            "https://opencode.ai/inference",
            "https://opencode.ai/zen/goofy",
            "https://opencode.ai/inference/google",
            "https://notopencode.ai/zen/go",
            "https://relay.example.com/opencode.ai/zen/go",
            "https://opencode.ai@evil.example.com/zen/go",
        ] {
            assert_eq!(
                classify_api_vendor_quota_target(Some(negative)),
                None,
                "expected None for {negative}"
            );
        }

        assert_eq!(classify_pi_provider_quota_target(Some("opencode-go")), Some(T::OpenCodeGo));
        assert_eq!(classify_pi_provider_quota_target(Some("OpenCode-Go")), Some(T::OpenCodeGo));
        assert_eq!(classify_pi_provider_quota_target(Some("opencode")), None);
    }

    #[test]
    fn parse_opencode_go_usage_quota_extracts_all_three_windows_ok() {
        let payload = json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 45, "resetsAt": "2026-12-03T15:00:00Z" },
                "weekly": { "status": "ok", "percent": "20.4", "resetAt": "2026-12-08T00:00:00Z" },
                "monthly": { "status": "ok", "percent": 5, "reset_at": "2027-01-01T00:00:00Z" }
            }
        });
        let snap = parse_opencode_go_usage_quota(&payload, "2026-12-03T10:00:00Z".into());
        assert!(snap.supported);
        assert!(!snap.is_forbidden);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
        assert_eq!(snap.windows.len(), 3);

        assert_eq!(snap.windows[0].id, "opencode_go_rolling");
        assert_eq!(snap.windows[0].label, "5 小时额度");
        assert_eq!(snap.windows[0].remaining_percent, 55);
        assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2026-12-03T15:00:00Z"));
        assert_eq!(snap.windows[0].detail.as_deref(), Some("状态：正常 (ok)"));

        assert_eq!(snap.windows[1].id, "opencode_go_weekly");
        assert_eq!(snap.windows[1].label, "7 天额度");
        assert_eq!(snap.windows[1].remaining_percent, 80);
        assert_eq!(snap.windows[1].reset_at.as_deref(), Some("2026-12-08T00:00:00Z"));
        assert_eq!(snap.windows[1].detail.as_deref(), Some("状态：正常 (ok)"));

        assert_eq!(snap.windows[2].id, "opencode_go_monthly");
        assert_eq!(snap.windows[2].label, "月度额度");
        assert_eq!(snap.windows[2].remaining_percent, 95);
        assert_eq!(snap.windows[2].reset_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert_eq!(snap.windows[2].detail.as_deref(), Some("状态：正常 (ok)"));
    }

    #[test]
    fn parse_opencode_go_usage_quota_handles_rate_limited_and_partial_windows() {
        let rate_limited = json!({
            "usage": {
                "rolling": { "status": "rate-limited", "percent": 100, "resetsAt": "2026-12-03T15:00:00Z" },
                "weekly": { "status": "warning", "percent": 120 },
                "monthly": { "status": "ok", "percent": -5 }
            }
        });
        let snap = parse_opencode_go_usage_quota(&rate_limited, "t".into());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].remaining_percent, 0);
        assert_eq!(
            snap.windows[0].detail.as_deref(),
            Some("状态：已限流 (rate-limited)")
        );
        assert_eq!(
            snap.windows[0].reset_at.as_deref(),
            Some("2026-12-03T15:00:00Z")
        );
        assert_eq!(snap.windows[1].remaining_percent, 0);
        assert_eq!(snap.windows[1].detail.as_deref(), Some("状态：warning"));
        assert_eq!(snap.windows[2].remaining_percent, 100);

        let partial = json!({
            "usage": {
                "rolling": { "status": "ok" },
                "weekly": { "status": "ok", "percent": "NaN" },
                "monthly": { "percent": 25 }
            }
        });
        let snap = parse_opencode_go_usage_quota(&partial, "t".into());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].id, "opencode_go_monthly");
        assert_eq!(snap.windows[0].remaining_percent, 75);
        assert_eq!(snap.windows[0].detail, None);
    }

    #[test]
    fn parse_opencode_go_usage_quota_reports_missing_or_invalid_payloads() {
        for bad in [
            json!("nope"),
            json!([]),
        ] {
            let snap = parse_opencode_go_usage_quota(&bad, "t".into());
            assert!(snap.supported);
            assert!(snap.windows.is_empty());
            assert_eq!(snap.plan_tier, None);
            assert!(snap.error.as_deref().unwrap().contains("不是 JSON 对象"));
        }

        for missing in [
            json!({}),
            json!({ "usage": null }),
            json!({ "usage": { "rolling": { "status": "ok" }, "weekly": { "percent": "Infinity" }, "monthly": {} } }),
        ] {
            let snap = parse_opencode_go_usage_quota(&missing, "t".into());
            assert!(snap.supported);
            assert!(snap.windows.is_empty());
            assert_eq!(snap.plan_tier, None);
            assert_eq!(
                snap.error.as_deref(),
                Some("OpenCode Go 配额响应缺少有效用量字段")
            );
        }
    }

    #[tokio::test]
    async fn fetch_opencode_go_vendor_quota_loopback_ok_rate_limited_errors_and_redaction() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let secret = "mock-go-token-redact-01";
        let ok_body = json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 45, "resetsAt": "2026-12-03T15:00:00Z" },
                "weekly": { "status": "ok", "percent": 20, "resetsAt": "2026-12-08T00:00:00Z" },
                "monthly": { "status": "ok", "percent": 5, "resetsAt": "2027-01-01T00:00:00Z" }
            }
        })
        .to_string();
        let rl_body = json!({
            "usage": {
                "rolling": { "status": "rate-limited", "percent": 100, "resetsAt": "2026-12-03T16:00:00Z" },
                "weekly": { "status": "ok", "percent": 60 },
                "monthly": { "status": "ok", "percent": 30 }
            }
        })
        .to_string();
        let echo_401_body = format!("invalid bearer token {secret} expired");
        let invalid_json_body = format!("not-json-{secret}");

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let seq = Arc::new(AtomicUsize::new(0));
        let seq_task = seq.clone();
        tokio::spawn(async move {
            for _ in 0..6 {
                let (mut s, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let req_lower = req.to_ascii_lowercase();
                assert!(req_lower.contains("get /inference/go/v1/usage"), "req: {req}");
                assert!(
                    req.contains(&format!("Bearer {secret}"))
                        || req_lower.contains(&format!("authorization: bearer {}", secret.to_ascii_lowercase())),
                    "req: {req}"
                );
                assert!(req_lower.contains("accept: application/json"), "req: {req}");
                let idx = seq_task.fetch_add(1, Ordering::SeqCst);
                let resp = match idx {
                    0 => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        ok_body.len(),
                        ok_body
                    ),
                    1 => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        rl_body.len(),
                        rl_body
                    ),
                    2 => format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        echo_401_body.len(),
                        echo_401_body
                    ),
                    3 => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    4 => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops".to_string(),
                    _ => format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        invalid_json_body.len(),
                        invalid_json_body
                    ),
                };
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let http = reqwest::Client::new();
        let url = format!("http://{addr}/inference/go/v1/usage");

        let ok = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(ok.supported);
        assert!(ok.error.is_none());
        assert!(!ok.is_forbidden);
        assert_eq!(ok.plan_tier.as_deref(), Some("Go"));
        assert_eq!(ok.windows.len(), 3);
        assert_eq!(ok.windows[0].remaining_percent, 55);
        assert_eq!(ok.windows[1].remaining_percent, 80);
        assert_eq!(ok.windows[2].remaining_percent, 95);

        let rl = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(rl.supported);
        assert!(rl.error.is_none());
        assert_eq!(rl.windows[0].remaining_percent, 0);
        assert_eq!(
            rl.windows[0].detail.as_deref(),
            Some("状态：已限流 (rate-limited)")
        );

        let unauth = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(unauth.supported);
        assert!(!unauth.is_forbidden);
        assert!(unauth.windows.is_empty());
        let unauth_err = unauth.error.as_deref().unwrap();
        assert!(unauth_err.contains("401"), "err: {unauth_err}");
        assert!(!unauth_err.contains(secret), "secret leaked: {unauth_err}");
        assert!(unauth_err.contains("[REDACTED]"), "err: {unauth_err}");

        let forbidden = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(forbidden.supported);
        assert!(forbidden.is_forbidden);
        assert!(forbidden.windows.is_empty());
        assert!(forbidden.error.as_deref().unwrap().contains("403"));

        let err500 = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(err500.supported);
        assert!(!err500.is_forbidden);
        assert!(err500.windows.is_empty());
        assert!(err500.error.as_deref().unwrap().contains("500"));

        let bad_json = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
            .await
            .unwrap();
        assert!(bad_json.supported);
        assert!(bad_json.windows.is_empty());
        let bad_json_err = bad_json.error.as_deref().unwrap();
        assert!(bad_json_err.contains("解析失败"), "err: {bad_json_err}");
        assert!(!bad_json_err.contains(secret), "secret leaked: {bad_json_err}");

        // Closed port -> HTTP send error handled gracefully without panic or leak
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = closed.local_addr().unwrap();
        drop(closed);
        let net_err = fetch_opencode_go_vendor_quota_at(
            &http,
            &format!("http://{closed_addr}/inference/go/v1/usage"),
            secret,
            "t".into(),
        )
        .await
        .unwrap();
        assert!(net_err.supported);
        assert!(net_err.windows.is_empty());
        let net_msg = net_err.error.as_deref().unwrap();
        assert!(net_msg.contains("请求失败"), "err: {net_msg}");
        assert!(!net_msg.contains(secret), "secret leaked: {net_msg}");
    }

    #[tokio::test]
    async fn fetch_profile_quota_routes_opencode_go_across_agents_and_rejects_non_go() {
        use crate::models::{ProfileSummary, SecretPayload};
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let body = json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 15, "resetsAt": "2026-12-03T15:00:00Z" },
                "weekly": { "status": "ok", "percent": 25, "resetsAt": "2026-12-08T00:00:00Z" },
                "monthly": { "status": "ok", "percent": 10, "resetsAt": "2027-01-01T00:00:00Z" }
            }
        })
        .to_string();

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = mock.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                assert!(
                    req.to_ascii_lowercase().contains("authorization: bearer sk-go-route-test"),
                    "req: {req}"
                );
                hits_task.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = tempdir().unwrap();
        let (state, _) = kimi_quota_test_state(&tmp);
        let mock_url = format!("http://{addr}/inference/go/v1/usage");
        let now = "2026-12-03T10:00:00Z".to_string();

        let mk_card = |id: &str,
                       agent: AgentKind,
                       auth_kind: AuthKind,
                       base_url: Option<&str>,
                       opts: Vec<(&str, &str)>| {
            let mut provider_options = HashMap::new();
            for (k, v) in opts {
                provider_options.insert(k.to_string(), v.to_string());
            }
            let payload = SecretPayload {
                api_key: Some("sk-go-route-test".to_string()),
                base_url: base_url.map(str::to_string),
                model: Some("deepseek-v4.1-flash".to_string()),
                provider_options,
                ..Default::default()
            };
            let encrypted = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
            crate::db::ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent,
                    name: id.to_string(),
                    auth_kind,
                    base_url: base_url.map(str::to_string),
                    model: Some("deepseek-v4.1-flash".to_string()),
                    credential_hint: None,
                    tags: vec![],
                    notes: None,
                    is_active_default: false,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    last_checked_at: None,
                    last_check_status: None,
                    last_check_message: None,
                    quota: None,
                    runtime_settings: None,
                    cached_models: None,
                    pi_provider_id: None,
                    pi_live_enabled: None,
                    is_host_default: None,
                    host_api_remnants: None,
                },
                encrypted_payload: encrypted,
            }
        };

        let positive_cases = vec![
            mk_card("omp-opencode", AgentKind::Omp, AuthKind::ApiKey, Some("https://opencode.ai/zen/go"), vec![]),
            mk_card("omp-pi-id", AgentKind::Omp, AuthKind::ApiKey, None, vec![("piProviderId", "opencode-go")]),
            mk_card("oc-apikey", AgentKind::Opencode, AuthKind::ApiKey, Some("https://opencode.ai/zen/go/v1"), vec![]),
            mk_card("oc-live", AgentKind::Opencode, AuthKind::LiveSnapshot, Some("https://opencode.ai/zen/go"), vec![]),
            mk_card("pi-go", AgentKind::Pi, AuthKind::ApiKey, Some("https://opencode.ai/inference/go"), vec![]),
            mk_card("claude-go", AgentKind::Claude, AuthKind::ApiKey, Some("https://opencode.ai/zen/go"), vec![]),
            mk_card("codex-preset", AgentKind::Codex, AuthKind::ApiKey, None, vec![("presetId", "opencode-go")]),
            mk_card("grok-blank-preset", AgentKind::Grok, AuthKind::ApiKey, Some("   "), vec![("presetId", "opencode-go")]),
        ];

        for row in &positive_cases {
            let snap = fetch_profile_quota_inner(&state, row, Some(&mock_url))
                .await
                .unwrap();
            assert!(snap.supported, "card {} must be supported", row.summary.id);
            assert!(snap.error.is_none(), "card {} error: {:?}", row.summary.id, snap.error);
            assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
            assert_eq!(snap.windows.len(), 3);
            assert_eq!(snap.windows[0].remaining_percent, 85);
            assert_eq!(snap.windows[1].remaining_percent, 75);
            assert_eq!(snap.windows[2].remaining_percent, 90);
        }
        assert_eq!(hits.load(Ordering::SeqCst), positive_cases.len());

        // Non-Go OpenCode (/zen/v1) and custom relay with presetId must return unsupported without touching network
        let non_go_api = mk_card(
            "oc-zen-v1",
            AgentKind::Opencode,
            AuthKind::ApiKey,
            Some("https://opencode.ai/zen/v1"),
            vec![("piProviderId", "opencode")],
        );
        let snap = fetch_profile_quota(&state, &non_go_api).await.unwrap();
        assert!(!snap.supported);
        assert!(snap
            .error
            .as_deref()
            .unwrap()
            .contains("该 API 供应商暂未开放公开余额查询接口"));

        let relay_with_preset = mk_card(
            "relay-with-preset",
            AgentKind::Omp,
            AuthKind::ApiKey,
            Some("https://relay.example.com/v1"),
            vec![("presetId", "opencode-go")],
        );
        let snap = fetch_profile_quota(&state, &relay_with_preset).await.unwrap();
        assert!(!snap.supported);
        assert!(snap
            .error
            .as_deref()
            .unwrap()
            .contains("该 API 供应商暂未开放公开余额查询接口"));

        let non_go_live = mk_card(
            "oc-live-zen",
            AgentKind::Opencode,
            AuthKind::LiveSnapshot,
            Some("https://opencode.ai/zen/v1"),
            vec![],
        );
        let snap = fetch_profile_quota(&state, &non_go_live).await.unwrap();
        assert!(!snap.supported);
        assert!(snap
            .error
            .as_deref()
            .unwrap()
            .contains("该平台主要使用 API Key"));

        assert_eq!(hits.load(Ordering::SeqCst), positive_cases.len());
    }

    // ---- I-173: OpenCode LiveSnapshot reuses a sibling Go API profile key ----

    fn insert_i173_profile(
        state: &AppState,
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        payload: &SecretPayload,
        tags: Vec<&str>,
        is_active_default: bool,
    ) -> crate::db::ProfileRow {
        use crate::models::ProfileSummary;
        let now = "2026-12-03T10:00:00Z".to_string();
        let row = crate::db::ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: format!("{id}-name"),
                auth_kind,
                base_url: payload.base_url.clone(),
                model: None,
                credential_hint: None,
                tags: tags.into_iter().map(str::to_string).collect(),
                notes: None,
                is_active_default,
                created_at: now.clone(),
                updated_at: now,
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
                is_host_default: None,
                host_api_remnants: None,
            },
            encrypted_payload: state.crypto.encrypt_json(payload).unwrap().into_bytes(),
        };
        state.db.insert_profile(&row).unwrap();
        row
    }

    #[tokio::test]
    async fn opencode_live_snapshot_reuses_sibling_opencode_go_profile_quota() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let go_key = "sk-go-linked-i173";
        let body = json!({
            "usage": {
                "rolling": { "status": "ok", "percent": 20, "resetsAt": "2026-12-03T15:00:00Z" },
                "weekly": { "status": "ok", "percent": 40, "resetsAt": "2026-12-08T00:00:00Z" },
                "monthly": { "status": "ok", "percent": 10, "resetsAt": "2027-01-01T00:00:00Z" }
            }
        })
        .to_string();
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_task = hits.clone();
        let mock_body = body.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = mock.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                assert!(
                    req.to_ascii_lowercase().contains(&format!(
                        "authorization: bearer {}",
                        go_key.to_ascii_lowercase()
                    )),
                    "req: {req}"
                );
                hits_task.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    mock_body.len(),
                    mock_body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = tempdir().unwrap();
        let (state, _) = kimi_quota_test_state(&tmp);
        // `opencode 2.x` 导入的 LiveSnapshot：无 Go base_url、无 Go key。
        let live_payload = SecretPayload {
            provider_options: HashMap::from([(
                "opencodeDbSource".to_string(),
                "opencode.db".to_string(),
            )]),
            ..Default::default()
        };
        let live_row = insert_i173_profile(
            &state,
            "OpenCode-live",
            AgentKind::Opencode,
            AuthKind::LiveSnapshot,
            &live_payload,
            vec![],
            true,
        );
        let cipher_before = state
            .db
            .get_profile("OpenCode-live")
            .unwrap()
            .unwrap()
            .encrypted_payload;
        // 同保险库内的 Go API 档案（Pi 平台，自带 Go base_url + key）。
        insert_i173_profile(
            &state,
            "pi-opencode",
            AgentKind::Pi,
            AuthKind::ApiKey,
            &SecretPayload {
                api_key: Some(go_key.to_string()),
                base_url: Some("https://opencode.ai/zen/go/v1".to_string()),
                ..Default::default()
            },
            vec![],
            false,
        );

        let mock_url = format!("http://{addr}/inference/go/v1/usage");
        let snap = fetch_quota_for_profile_with_overrides(&state, &live_row, Some(&mock_url))
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(snap.supported);
        assert!(snap.error.is_none(), "error: {:?}", snap.error);
        assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
        assert_eq!(snap.windows.len(), 3);
        let labels: Vec<&str> = snap.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["5 小时额度", "7 天额度", "月度额度"]);
        assert_eq!(snap.windows[0].remaining_percent, 80);
        assert_eq!(snap.windows[1].remaining_percent, 60);
        assert_eq!(snap.windows[2].remaining_percent, 90);
        assert!(snap.account_email.is_none());

        let wire = serde_json::to_string(&snap).unwrap();
        assert!(!wire.contains(go_key), "response must not leak the Go key");
        assert!(!wire.contains('@'), "response must not leak an email: {wire}");

        // 原 LiveSnapshot 卡零改写：密文逐字节一致，解密后仍无 key/base_url。
        let live_after = state.db.get_profile("OpenCode-live").unwrap().unwrap();
        assert_eq!(live_after.encrypted_payload, cipher_before);
        let decrypted: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&live_after.encrypted_payload).unwrap())
            .unwrap();
        assert!(decrypted.api_key.is_none());
        assert!(decrypted.base_url.is_none());
    }

    #[tokio::test]
    async fn opencode_live_snapshot_without_sibling_go_profile_reports_unsupported() {
        use std::collections::HashMap;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, _) = kimi_quota_test_state(&tmp);
        let live_payload = SecretPayload {
            provider_options: HashMap::from([(
                "opencodeDbSource".to_string(),
                "opencode.db".to_string(),
            )]),
            ..Default::default()
        };
        let live_row = insert_i173_profile(
            &state,
            "OpenCode-live-no-go",
            AgentKind::Opencode,
            AuthKind::LiveSnapshot,
            &live_payload,
            vec![],
            true,
        );
        // 非 Go 的 API 档案绝不能被误用。
        insert_i173_profile(
            &state,
            "pi-deepseek",
            AgentKind::Pi,
            AuthKind::ApiKey,
            &SecretPayload {
                api_key: Some("sk-deepseek-not-go".to_string()),
                base_url: Some("https://api.deepseek.com".to_string()),
                ..Default::default()
            },
            vec![],
            false,
        );

        let snap = fetch_quota_for_profile_with_overrides(
            &state,
            &live_row,
            Some("http://127.0.0.1:9/inference/go/v1/usage"),
        )
        .await
        .unwrap();
        assert!(!snap.supported);
        assert!(snap.windows.is_empty());
        assert!(!snap.is_forbidden);
        let err = snap.error.as_deref().unwrap();
        assert!(
            err.contains("未在面板中找到可用的 OpenCode Go API 档案"),
            "error: {err}"
        );
    }

    #[test]
    fn find_linked_opencode_go_api_key_prefers_non_test_copy_active_preferred_agent_then_id() {
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let (state, _) = kimi_quota_test_state(&tmp);
        let payload = |key: &str| SecretPayload {
            api_key: Some(key.to_string()),
            base_url: Some("https://opencode.ai/zen/go/v1".to_string()),
            ..Default::default()
        };
        insert_i173_profile(
            &state,
            "go-00-testcopy",
            AgentKind::Opencode,
            AuthKind::ApiKey,
            &payload("key-00"),
            vec!["test-full-copy"],
            true,
        );
        insert_i173_profile(
            &state,
            "go-01-inactive-opencode",
            AgentKind::Opencode,
            AuthKind::ApiKey,
            &payload("key-01"),
            vec![],
            false,
        );
        insert_i173_profile(
            &state,
            "go-02-active-claude",
            AgentKind::Claude,
            AuthKind::ApiKey,
            &payload("key-02"),
            vec![],
            true,
        );
        insert_i173_profile(
            &state,
            "go-03-active-opencode",
            AgentKind::Opencode,
            AuthKind::ApiKey,
            &payload("key-03"),
            vec![],
            true,
        );
        insert_i173_profile(
            &state,
            "go-04-active-opencode",
            AgentKind::Opencode,
            AuthKind::ApiKey,
            &payload("key-04"),
            vec![],
            true,
        );
        // 非 ApiKey 的卡（即使带 Go key）绝不参与。
        insert_i173_profile(
            &state,
            "go-05-live-go",
            AgentKind::Opencode,
            AuthKind::LiveSnapshot,
            &payload("key-05"),
            vec![],
            true,
        );

        let (key, source_name) =
            find_linked_opencode_go_api_key(&state, "some-live-card").expect("linked Go key");
        assert_eq!(key, "key-03");
        assert_eq!(source_name, "go-03-active-opencode-name");
    }

    #[test]
    fn live_native_cli_detection_with_fake_proc_root() {
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let codex_dir = tmp.path().join("account-codex");
        fs::create_dir_all(&codex_dir).unwrap();
        let codex_proc = proc_root.join("4242");
        fs::create_dir_all(&codex_proc).unwrap();
        fs::write(codex_proc.join("cmdline"), "/usr/local/bin/codex\u{0}").unwrap();
        fs::write(
            codex_proc.join("environ"),
            format!("CODEX_HOME={}\u{0}PATH=/usr/bin\u{0}", codex_dir.display()),
        )
        .unwrap();
        assert!(has_live_codex_cli_process(&proc_root, &codex_dir));
        assert!(should_skip_panel_oauth_refresh(
            &proc_root,
            AgentKind::Codex,
            &codex_dir
        ));
        assert!(!has_live_grok_cli_process(&proc_root, &codex_dir));

        // Same binary bound to a different home: no skip for this dir.
        let other_dir = tmp.path().join("other-codex-home");
        fs::write(
            codex_proc.join("environ"),
            format!("CODEX_HOME={}\u{0}", other_dir.display()),
        )
        .unwrap();
        assert!(!has_live_codex_cli_process(&proc_root, &codex_dir));

        // Grok twin: grok binary + GROK_HOME binding.
        let grok_dir = tmp.path().join("account-grok");
        fs::create_dir_all(&grok_dir).unwrap();
        let grok_proc = proc_root.join("4343");
        fs::create_dir_all(&grok_proc).unwrap();
        fs::write(grok_proc.join("cmdline"), "grok\u{0}").unwrap();
        fs::write(
            grok_proc.join("environ"),
            format!("GROK_HOME={}\u{0}", grok_dir.display()),
        )
        .unwrap();
        assert!(has_live_grok_cli_process(&proc_root, &grok_dir));
        assert!(!should_skip_panel_oauth_refresh(
            &proc_root,
            AgentKind::Codex,
            &grok_dir
        ));

        // Missing proc tree: safely false.
        assert!(!has_live_codex_cli_process(
            &tmp.path().join("no-such-proc"),
            &codex_dir
        ));
    }

    #[tokio::test]
    async fn kimi_zero_copy_quota_reads_fallback_credentials_and_bound_config() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        let hit = Arc::new(AtomicBool::new(false));
        let hit_task = hit.clone();
        tokio::spawn(async move {
            let (mut stream, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer zc-fallback-acc"),
                "req: {req}"
            );
            hit_task.store(true, Ordering::SeqCst);
            let body = json!({
                "usages": {
                    "limit_5h": {"used_ratio": 0.25, "reset_time": "2026-11-29T12:00:00Z"}
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let account_dir = tmp.path().join("account-kimi-fallback");
        fs::create_dir_all(&account_dir).unwrap();
        // Fallback flat credentials file (no credentials/kimi-code.json).
        fs::write(
            account_dir.join("credentials.json"),
            json!({
                "access_token": "zc-fallback-acc",
                "refresh_token": "zc-fallback-rt",
                "expires_at": Utc::now().timestamp() + 3600
            })
            .to_string(),
        )
        .unwrap();
        fs::write(account_dir.join("device_id"), "device-bound-1\n").unwrap();
        fs::write(
            account_dir.join("config.toml"),
            format!(
                "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
            ),
        )
        .unwrap();

        let payload = SecretPayload {
            files: HashMap::new(),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        assert_eq!(
            zero_copy_kimi_device_id(&payload, &state.config.user_home).as_deref(),
            Some("device-bound-1")
        );
        row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        state.db.insert_profile(&row).unwrap();

        let snap = fetch_profile_quota(&state, &row).await.unwrap();
        assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].remaining_percent, 75);
    }

    #[tokio::test]
    async fn kimi_zero_copy_refresh_uses_bound_device_id_and_fallback_credentials() {
        use std::collections::HashMap;
        use std::fs;
        use std::sync::{Arc, Mutex};
        use tempfile::tempdir;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let observed = Arc::new(Mutex::new(String::new()));
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        {
            let observed = observed.clone();
            tokio::spawn(async move {
                let (mut stream, _) = mock.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                *observed.lock().unwrap() = req;
                let body = json!({
                    "access_token": "fallback-acc-new",
                    "refresh_token": "fallback-rt-new",
                    "expires_in": 7200
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }

        let tmp = tempdir().unwrap();
        let (state, mut row) = kimi_quota_test_state(&tmp);
        let account_dir = tmp.path().join("account-kimi-refresh");
        fs::create_dir_all(&account_dir).unwrap();
        fs::write(
            account_dir.join("credentials.json"),
            json!({
                "access_token": "fallback-acc-old",
                "refresh_token": "fallback-rt-old",
                "expires_at": Utc::now().timestamp() - 10
            })
            .to_string(),
        )
        .unwrap();
        fs::write(account_dir.join("device_id"), "device-bound-123\n").unwrap();

        let mut payload = SecretPayload {
            files: HashMap::from([
                (
                    KIMI_DEVICE_ID_KEY.to_string(),
                    "device-stale-999\n".to_string(),
                ),
                (
                    KIMI_CODE_CREDENTIALS_KEY.to_string(),
                    json!({
                        "access_token": "db-acc",
                        "refresh_token": "db-rt-stale",
                        "expires_at": Utc::now().timestamp() - 9999
                    })
                    .to_string(),
                ),
            ]),
            extra_env: HashMap::from([(
                "PANEL_ACCOUNT_DIR".to_string(),
                account_dir.display().to_string(),
            )]),
            ..Default::default()
        };
        let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        row.encrypted_payload = cipher_before.clone();
        state.db.insert_profile(&row).unwrap();

        let refreshed = ensure_fresh_kimi_at(
            &state,
            &row,
            &mut payload,
            false,
            &format!("http://{addr}/api/oauth/token"),
        )
        .await
        .unwrap();
        assert!(refreshed);

        let req = observed.lock().unwrap().clone();
        let req_lower = req.to_ascii_lowercase();
        assert!(
            req_lower.contains("x-msh-device-id: device-bound-123"),
            "bound device_id must win: {req}"
        );
        assert!(!req.contains("device-stale-999"), "stale snapshot device: {req}");
        let (_, form) = req.split_once("\r\n\r\n").expect("request body separator");
        assert!(form.contains("refresh_token=fallback-rt-old"), "form: {form}");
        assert!(!form.contains("db-rt-stale"), "form: {form}");

        let disk = fs::read_to_string(account_dir.join("credentials.json")).unwrap();
        assert!(disk.contains("fallback-rt-new"), "disk: {disk}");
        assert!(
            !account_dir.join("credentials/kimi-code.json").exists(),
            "fallback file stays the write-back target"
        );
        let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
        assert_eq!(db_row.encrypted_payload, cipher_before);
    }

    #[test]
    fn sanitize_vendor_error_text_quota_redacts_multibyte_long_body() {
        let secret = ["sk-", "quota-secret-value-9988776655"].concat();
        let raw = format!(
            "Bearer {secret} api_key={secret} Cookie: session={secret} {} {secret}",
            "错误信息".repeat(120)
        );
        let sanitized = sanitize_vendor_error_text(&raw, &secret);
        assert!(!sanitized.contains(&secret), "{sanitized}");
        assert!(sanitized.chars().count() <= 240);
        assert!(!sanitized.contains('\n'));
    }

    #[tokio::test]
    async fn kimi_coding_vendor_error_body_is_limited_and_sanitized() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let secret = "kimi-coding-secret-998877";
        let distinct = ["sk-", "distinct-token-112233"].concat();
        let distinct_for_mock = distinct.clone();
        let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap_or(0);
            let body = format!(
                "Bearer {secret} {distinct_for_mock} {}",
                "错".repeat(400)
            );
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let snap = fetch_kimi_coding_vendor_quota_at(
            &reqwest::Client::new(),
            &format!("http://{addr}/coding/v1/usages"),
            secret,
            "t".into(),
        )
        .await
        .unwrap();
        let err = snap.error.expect("500 snapshot error");
        assert!(!err.contains(secret), "{err}");
        assert!(!err.contains(&distinct), "{err}");
        assert!(err.chars().count() <= 290, "chars={} err={err}", err.chars().count());
    }
}
