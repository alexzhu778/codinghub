//! I-048：独立非 Agent「GitHub 登录鉴权」底座（T228）。
//!
//! GitHub 账号属于宿主机「Git 推送 / 建仓 / 多账号切换」的工具凭据，物理隔离红线：
//! - 绝不加入 [`crate::models::AgentKind`]，绝不出现在 profiles / instances /
//!   rotate-capabilities 等任何 Agent 视图，与 Copilot OAuth 物理隔离；
//! - Device Flow 使用 GitHub CLI 官方独立 `client_id`（可用环境变量覆盖），
//!   绝不复用 Copilot OAuth 的任何 client_id；
//! - 任何 API 响应、报错与日志绝不回显明文 token；入库前经
//!   [`CryptoService`] AES-256-GCM 加密。

use crate::backup::atomic_write_file;
use crate::crypto::CryptoService;
use crate::db::{Db, GitHubAccountRow};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// GitHub CLI 官方 Device Flow 独立 client_id（与 Copilot OAuth 完全物理分离、
/// 零共用；可用 `AGENT_PANEL_GITHUB_CLIENT_ID` 覆盖）。
pub const GITHUB_CLI_CLIENT_ID: &str = "178c6fc778ccc68e1d6a";
/// Device Flow 默认申请的 scope 集合。
pub const GITHUB_DEFAULT_SCOPES: &str = "repo read:user workflow";
pub const DEFAULT_GITHUB_API_BASE: &str = "https://api.github.com";
pub const DEFAULT_GITHUB_OAUTH_BASE: &str = "https://github.com";

/// `auth_kind` 取值：PAT（Classic / Fine-grained）直录。
pub const AUTH_KIND_PAT: &str = "pat";
/// `auth_kind` 取值：RFC 8628 Device Flow 换票。
pub const AUTH_KIND_DEVICE_FLOW: &str = "device_flow";

const GITHUB_USER_AGENT: &str = "codinghub-agent-panel";
const GITHUB_API_VERSION: &str = "2022-11-28";
/// 已终结（completed / failed / expired）会话在进程内的保留时长。
const DEVICE_FINISHED_RETENTION_SECS: u64 = 600;
/// 收到 `slow_down` 后追加的轮询间隔（RFC 8628 §3.5）。
const DEVICE_SLOW_DOWN_DELTA_SECS: u64 = 5;

// ---- 环境变量解析（显式参数注入优先供集成测试全离线 loopback 实测）----

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

pub fn github_client_id() -> String {
    env_or("AGENT_PANEL_GITHUB_CLIENT_ID", GITHUB_CLI_CLIENT_ID)
}

pub fn github_api_base() -> String {
    env_or("AGENT_PANEL_GITHUB_API_BASE", DEFAULT_GITHUB_API_BASE)
}

pub fn github_oauth_base() -> String {
    env_or("AGENT_PANEL_GITHUB_OAUTH_BASE", DEFAULT_GITHUB_OAUTH_BASE)
}

// ---- API 响应结构体（camelCase；绝不含明文 token）----

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubAccountSummary {
    pub id: String,
    pub label: String,
    pub login: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub auth_kind: String,
    pub scopes: Vec<String>,
    pub token_hint: String,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_verified_at: Option<String>,
    pub last_error: Option<String>,
}

impl From<&GitHubAccountRow> for GitHubAccountSummary {
    fn from(row: &GitHubAccountRow) -> Self {
        Self {
            id: row.id.clone(),
            label: row.label.clone(),
            login: row.login.clone(),
            display_name: row.display_name.clone(),
            email: row.email.clone(),
            auth_kind: row.auth_kind.clone(),
            scopes: parse_github_scopes(&row.scopes),
            token_hint: row.token_hint.clone(),
            git_user_name: row.git_user_name.clone(),
            git_user_email: row.git_user_email.clone(),
            is_active: row.is_active,
            created_at: row.created_at.clone(),
            updated_at: row.updated_at.clone(),
            last_verified_at: row.last_verified_at.clone(),
            last_error: row.last_error.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubDeviceStartResponse {
    pub session_id: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: i64,
    pub interval: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubDeviceStatusResponse {
    /// `"pending" | "completed" | "failed" | "expired"`
    pub status: String,
    pub account: Option<GitHubAccountSummary>,
    pub error: Option<String>,
}

/// `GET {api_base}/user` 验活结果。
#[derive(Debug, Clone)]
pub struct VerifiedGitHubUser {
    pub login: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub scopes: Vec<String>,
}

// ---- 纯函数工具 ----

/// 令牌脱敏摘要：长度 >= 10 显示前 4 + `...` + 后 4，其余 `***`。
/// 确保原始 token 绝不出现在任何响应或报错日志中。
pub fn mask_github_token(token: &str) -> String {
    let trimmed = token.trim();
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    if chars.len() < 10 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

/// RFC 3986 percent-encoding：仅保留 unreserved 字符
/// （ALPHA / DIGIT / `-` / `.` / `_` / `~`），其余全部转义，
/// 防止特殊字符破坏 credential-store 行格式。
pub fn percent_encode_rfc3986(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// 解析 GitHub scopes 原始串（`x-oauth-scopes` 以逗号分隔；入库以空格连接）。
pub fn parse_github_scopes(raw: &str) -> Vec<String> {
    raw.split([',', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn clean_optional(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn clean_str(value: Option<&str>) -> Option<&str> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// ---- 验活 ----

/// `GET {api_base}/user` 验活：校验 token 并解析 login / name / email 与
/// 响应头 `x-oauth-scopes`。失败返回清晰中文错误且绝不回显 token。
pub async fn verify_github_token(
    http: &reqwest::Client,
    api_base: &str,
    token: &str,
) -> Result<VerifiedGitHubUser> {
    let response = http
        .get(format!("{api_base}/user"))
        .header("Authorization", format!("Bearer {}", token.trim()))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", GITHUB_USER_AGENT)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .send()
        .await
        .context("无法连接 GitHub API，请检查网络后重试")?;
    let status = response.status();
    let scopes = response
        .headers()
        .get("x-oauth-scopes")
        .and_then(|v| v.to_str().ok())
        .map(parse_github_scopes)
        .unwrap_or_default();
    if !status.is_success() {
        let hint = match status.as_u16() {
            401 => "token 无效或已过期，请检查后重新填写",
            403 => "GitHub 拒绝了本次访问（资源限制或权限不足）",
            404 => "GitHub API 路径不存在（请检查 AGENT_PANEL_GITHUB_API_BASE 配置）",
            429 => "GitHub API 限流，请稍后重试",
            _ => "GitHub API 返回错误",
        };
        bail!("GitHub token 验活失败（HTTP {}）：{hint}", status.as_u16());
    }
    let payload: serde_json::Value = response
        .json()
        .await
        .context("GitHub API 响应不是有效 JSON，无法验活")?;
    let login = payload
        .get("login")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("GitHub API 响应缺少 login 字段，无法验活")?
        .to_string();
    let display_name = payload
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let email = payload
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    Ok(VerifiedGitHubUser {
        login,
        display_name,
        email,
        scopes,
    })
}

// ---- Device Flow 管理器（进程级，带过期清理与取消）----

#[derive(Debug, Clone)]
enum DeviceFlowStatus {
    Pending,
    Completed { account_id: String },
    Failed(String),
    Expired,
}

#[derive(Debug)]
struct DeviceSession {
    device_code: String,
    expires_in_secs: i64,
    interval_secs: u64,
    label: Option<String>,
    git_user_name: Option<String>,
    git_user_email: Option<String>,
    created_at: Instant,
    status: DeviceFlowStatus,
}

fn lock_sessions() -> MutexGuard<'static, HashMap<String, DeviceSession>> {
    static DEVICE_SESSIONS: OnceLock<Mutex<HashMap<String, DeviceSession>>> = OnceLock::new();
    DEVICE_SESSIONS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn cleanup_expired_device_sessions() {
    let mut sessions = lock_sessions();
    sessions.retain(|_, session| {
        let elapsed = session.created_at.elapsed().as_secs();
        match session.status {
            DeviceFlowStatus::Pending => {
                // 未终结会话在过期后仍保留一段时间，供 status 端点返回 expired。
                elapsed < session.expires_in_secs as u64 + DEVICE_FINISHED_RETENTION_SECS
            }
            _ => elapsed < DEVICE_FINISHED_RETENTION_SECS,
        }
    });
}

/// 会话是否存在（未过期清理）。
pub fn device_flow_exists(session_id: &str) -> bool {
    cleanup_expired_device_sessions();
    lock_sessions().contains_key(session_id)
}

#[derive(Debug, Deserialize)]
struct GitHubDeviceCodeResponse {
    device_code: String,
    user_code: String,
    #[serde(default)]
    verification_uri: Option<String>,
    #[serde(default = "default_device_expires_in")]
    expires_in: i64,
    #[serde(default = "default_device_interval")]
    interval: u64,
}

fn default_device_expires_in() -> i64 {
    900
}

fn default_device_interval() -> u64 {
    5
}

#[derive(Debug, Deserialize)]
struct GitHubAccessTokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
    #[serde(default)]
    interval: Option<u64>,
}

/// 发起 RFC 8628 Device Flow：调 `POST {oauth_base}/login/device/code`，
/// 注册进程级会话并返回 user_code / verification_uri 等。
pub async fn start_device_flow(
    http: &reqwest::Client,
    oauth_base: &str,
    label: Option<String>,
    git_user_name: Option<String>,
    git_user_email: Option<String>,
) -> Result<GitHubDeviceStartResponse> {
    cleanup_expired_device_sessions();
    let response = http
        .post(format!("{oauth_base}/login/device/code"))
        .header("Accept", "application/json")
        .header("User-Agent", GITHUB_USER_AGENT)
        .json(&json!({
            "client_id": github_client_id(),
            "scope": GITHUB_DEFAULT_SCOPES,
        }))
        .send()
        .await
        .context("无法连接 GitHub 设备码授权端点，请检查网络")?;
    let status = response.status();
    if !status.is_success() {
        bail!("GitHub 设备码授权请求失败（HTTP {}）", status.as_u16());
    }
    let payload: GitHubDeviceCodeResponse = response
        .json()
        .await
        .context("GitHub 设备码授权响应格式异常")?;
    let verification_uri = payload
        .verification_uri
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{DEFAULT_GITHUB_OAUTH_BASE}/login/device"));
    let interval_secs = payload.interval.max(1);
    let expires_in = payload.expires_in.clamp(60, 1800);
    let session_id = Uuid::new_v4().to_string();
    lock_sessions().insert(
        session_id.clone(),
        DeviceSession {
            device_code: payload.device_code,
            expires_in_secs: expires_in,
            interval_secs,
            label: clean_optional(label),
            git_user_name: clean_optional(git_user_name),
            git_user_email: clean_optional(git_user_email),
            created_at: Instant::now(),
            status: DeviceFlowStatus::Pending,
        },
    );
    Ok(GitHubDeviceStartResponse {
        session_id,
        user_code: payload.user_code,
        verification_uri,
        expires_in,
        interval: interval_secs,
    })
}

fn pending_status_response() -> GitHubDeviceStatusResponse {
    GitHubDeviceStatusResponse {
        status: "pending".to_string(),
        account: None,
        error: None,
    }
}

fn failed_status_response(error: String) -> GitHubDeviceStatusResponse {
    GitHubDeviceStatusResponse {
        status: "failed".to_string(),
        account: None,
        error: Some(error),
    }
}

fn expired_status_response() -> GitHubDeviceStatusResponse {
    GitHubDeviceStatusResponse {
        status: "expired".to_string(),
        account: None,
        error: Some("设备码已过期，请重新发起授权".to_string()),
    }
}

/// 按需轮询换票：调 `POST {oauth_base}/login/oauth/access_token`，处理
/// `authorization_pending` / `slow_down` / `expired_token` / `access_denied`；
/// 拿到 `access_token` 后立刻验活 + AES-256-GCM 加密入库 `github_accounts`。
pub async fn poll_device_flow(
    db: &Db,
    crypto: &CryptoService,
    http: &reqwest::Client,
    oauth_base: &str,
    api_base: &str,
    session_id: &str,
) -> Result<GitHubDeviceStatusResponse> {
    cleanup_expired_device_sessions();
    let mut already_terminal: Option<GitHubDeviceStatusResponse> = None;
    let mut needs_token_exchange = false;
    let (device_code, label, git_user_name, git_user_email) = {
        let mut sessions = lock_sessions();
        let session = sessions
            .get_mut(session_id)
            .context("GitHub 设备码会话不存在或已清理")?;
        if session.created_at.elapsed() >= Duration::from_secs(session.expires_in_secs as u64)
            && matches!(session.status, DeviceFlowStatus::Pending)
        {
            session.status = DeviceFlowStatus::Expired;
        }
        match &session.status {
            DeviceFlowStatus::Pending => {
                needs_token_exchange = true;
                (
                    session.device_code.clone(),
                    session.label.clone(),
                    session.git_user_name.clone(),
                    session.git_user_email.clone(),
                )
            }
            DeviceFlowStatus::Completed { account_id } => {
                let summary = db
                    .get_github_account(account_id)?
                    .map(|row| GitHubAccountSummary::from(&row));
                already_terminal = Some(GitHubDeviceStatusResponse {
                    status: "completed".to_string(),
                    account: summary,
                    error: None,
                });
                (String::new(), None, None, None)
            }
            DeviceFlowStatus::Failed(error) => {
                already_terminal = Some(failed_status_response(error.clone()));
                (String::new(), None, None, None)
            }
            DeviceFlowStatus::Expired => {
                already_terminal = Some(expired_status_response());
                (String::new(), None, None, None)
            }
        }
    };
    if let Some(terminal) = already_terminal {
        return Ok(terminal);
    }
    if !needs_token_exchange {
        return Ok(pending_status_response());
    }

    let token_response = http
        .post(format!("{oauth_base}/login/oauth/access_token"))
        .header("Accept", "application/json")
        .header("User-Agent", GITHUB_USER_AGENT)
        .json(&json!({
            "client_id": github_client_id(),
            "device_code": device_code,
            "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
        }))
        .send()
        .await
        .context("无法连接 GitHub 换票端点，请检查网络")?;
    let status = token_response.status();
    if !status.is_success() {
        bail!("GitHub 换票请求失败（HTTP {}）", status.as_u16());
    }
    let payload: GitHubAccessTokenResponse = token_response
        .json()
        .await
        .context("GitHub 换票响应格式异常")?;

    if let Some(error) = payload
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let description = payload
            .error_description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        return match error {
            "authorization_pending" => Ok(pending_status_response()),
            "slow_down" => {
                if let Some(session) = lock_sessions().get_mut(session_id) {
                    session.interval_secs += DEVICE_SLOW_DOWN_DELTA_SECS;
                    if let Some(extra) = payload.interval {
                        session.interval_secs = session.interval_secs.max(extra);
                    }
                }
                Ok(pending_status_response())
            }
            "expired_token" => {
                if let Some(session) = lock_sessions().get_mut(session_id) {
                    session.status = DeviceFlowStatus::Expired;
                }
                Ok(expired_status_response())
            }
            "access_denied" => {
                let message = "用户拒绝了本次 GitHub 授权".to_string();
                if let Some(session) = lock_sessions().get_mut(session_id) {
                    session.status = DeviceFlowStatus::Failed(message.clone());
                }
                Ok(failed_status_response(message))
            }
            other => {
                let mut message = format!("GitHub 设备码授权失败（{other}）");
                if let Some(desc) = description {
                    message.push_str(&format!("：{desc}"));
                }
                if let Some(session) = lock_sessions().get_mut(session_id) {
                    session.status = DeviceFlowStatus::Failed(message.clone());
                }
                Ok(failed_status_response(message))
            }
        };
    }

    let token = payload
        .access_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(token) = token else {
        let message = "GitHub 换票响应缺少 access_token，授权中止".to_string();
        if let Some(session) = lock_sessions().get_mut(session_id) {
            session.status = DeviceFlowStatus::Failed(message.clone());
        }
        return Ok(failed_status_response(message));
    };

    // 换票成功：立刻验活，失败则把会话标记为 failed 且绝不入库明文 token。
    let verified = match verify_github_token(http, api_base, &token).await {
        Ok(verified) => verified,
        Err(err) => {
            let message = err.to_string();
            if let Some(session) = lock_sessions().get_mut(session_id) {
                session.status = DeviceFlowStatus::Failed(message.clone());
            }
            return Ok(failed_status_response(message));
        }
    };

    let now = Utc::now().to_rfc3339();
    let row = GitHubAccountRow {
        id: Uuid::new_v4().to_string(),
        label: label.unwrap_or_else(|| format!("{} 的 GitHub", verified.login)),
        login: verified.login.clone(),
        display_name: verified.display_name.clone(),
        email: verified.email.clone(),
        auth_kind: AUTH_KIND_DEVICE_FLOW.to_string(),
        scopes: verified.scopes.join(" "),
        token_hint: mask_github_token(&token),
        encrypted_token: crypto
            .encrypt(token.as_bytes())
            .context("GitHub token 加密失败，未入库")?,
        git_user_name,
        git_user_email,
        is_active: false,
        created_at: now.clone(),
        updated_at: now.clone(),
        last_verified_at: Some(now),
        last_error: None,
    };
    db.insert_github_account(&row)?;
    let summary = GitHubAccountSummary::from(&row);
    if let Some(session) = lock_sessions().get_mut(session_id) {
        session.status = DeviceFlowStatus::Completed {
            account_id: row.id,
        };
    }
    Ok(GitHubDeviceStatusResponse {
        status: "completed".to_string(),
        account: Some(summary),
        error: None,
    })
}

/// 取消并移除设备码会话。
pub fn cancel_device_flow(session_id: &str) -> bool {
    cleanup_expired_device_sessions();
    lock_sessions().remove(session_id).is_some()
}

// ---- 零 gh 强依赖的宿主机 Git 凭据落盘 ----

/// 面板托管的 Git 凭据文件：`<data_dir>/git-credentials`。
pub fn git_credentials_file(data_dir: &Path) -> PathBuf {
    data_dir.join("git-credentials")
}

fn run_git_config(config_file: &Path, args: &[&str]) -> Result<()> {
    let mut cmd = Command::new("git");
    cmd.arg("config").arg("--file").arg(config_file);
    for arg in args {
        cmd.arg(arg);
    }
    // 绝不让 git 读取系统级配置（只允许触碰显式 --file 指定的文件）。
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    let output = cmd
        .output()
        .with_context(|| format!("执行 git config 失败（请确认宿主机已安装 git）：{}", config_file.display()))?;
    if !output.status.success() {
        bail!(
            "git config 写入 {} 失败（exit {:?}）：{}",
            config_file.display(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// 把激活的 GitHub 账号落盘到宿主机（零 gh CLI 强依赖）：
/// 1. 以 `0o600` 原子写 `<data_dir>/git-credentials`（URL-encoded）；
/// 2. `git config --file <user_home>/.gitconfig credential.https://github.com.helper ...`
///    精准限定仅对 `https://github.com` 生效（绝不动全局 `credential.helper`）；
/// 3. 若提供 `git_user_name` / `git_user_email` 则同步 `.gitconfig` 的
///    `user.name` / `user.email`；
/// 4. 若 `<user_home>/.config/gh` 已存在则顺带以 `0o600` 原子同步 `hosts.yml`。
pub fn apply_github_account_to_host(
    data_dir: &Path,
    user_home: &Path,
    login: &str,
    token: &str,
    git_user_name: Option<&str>,
    git_user_email: Option<&str>,
) -> Result<()> {
    let login = login.trim();
    let token = token.trim();
    if login.is_empty() || token.is_empty() {
        bail!("GitHub 登录名与 token 不能为空，无法写入宿主机 Git 凭据");
    }

    // 1. credential-store 标准格式（URL-encoded），0600 原子落盘。
    let cred_file = git_credentials_file(data_dir);
    let line = format!(
        "https://{}:{}@github.com\n",
        percent_encode_rfc3986(login),
        percent_encode_rfc3986(token)
    );
    atomic_write_file(&cred_file, line.as_bytes(), true)
        .with_context(|| format!("写入 Git 凭据文件失败：{}", cred_file.display()))?;

    // 2. 精准绑定 https://github.com 的 credential helper。
    let gitconfig = user_home.join(".gitconfig");
    let helper_value = format!("store --file {}", cred_file.display());
    run_git_config(&gitconfig, &["credential.https://github.com.helper", &helper_value])?;

    // 3. 可选 Git 署名（仅在填写了对应字段时才写入）。
    if let Some(name) = clean_str(git_user_name) {
        run_git_config(&gitconfig, &["user.name", name])?;
    }
    if let Some(email) = clean_str(git_user_email) {
        run_git_config(&gitconfig, &["user.email", email])?;
    }

    // 4. gh CLI hosts.yml（仅当其配置目录已存在时顺带同步）。
    let gh_dir = user_home.join(".config").join("gh");
    if gh_dir.is_dir() {
        let hosts = gh_dir.join("hosts.yml");
        let content =
            format!("github.com:\n    user: {login}\n    oauth_token: {token}\n    git_protocol: https\n");
        atomic_write_file(&hosts, content.as_bytes(), true)
            .with_context(|| format!("同步 gh hosts.yml 失败：{}", hosts.display()))?;
    }
    Ok(())
}

/// 清理当前激活 GitHub 账号的宿主机凭据残留：删除
/// `<data_dir>/git-credentials`，并仅在 `hosts.yml` 由面板同步（内容为面板
/// 写入的标准四行格式）时移除之；绝不触碰 `.gitconfig` 中用户的任何配置。
pub fn clear_active_github_credentials(data_dir: &Path, user_home: &Path) {
    let cred_file = git_credentials_file(data_dir);
    if cred_file.exists() {
        if let Err(err) = fs::remove_file(&cred_file) {
            tracing::warn!("清理 Git 凭据文件 {} 失败：{err}", cred_file.display());
        }
    }
    let hosts = user_home.join(".config").join("gh").join("hosts.yml");
    if hosts.exists() {
        match fs::read_to_string(&hosts) {
            Ok(content) if is_panel_synced_hosts_yml(&content) => {
                if let Err(err) = fs::remove_file(&hosts) {
                    tracing::warn!("清理面板同步的 gh hosts.yml 失败：{err}");
                }
            }
            Ok(_) => {
                // 用户自管的 hosts.yml，绝不动。
            }
            Err(err) => tracing::warn!("读取 gh hosts.yml 失败，跳过清理：{err}"),
        }
    }
}

/// 判断 hosts.yml 是否为面板同步写入的标准格式（github.com 四行块）。
fn is_panel_synced_hosts_yml(content: &str) -> bool {
    let mut lines = content.lines();
    let matched = lines.next() == Some("github.com:")
        && lines
            .next()
            .is_some_and(|l| l.starts_with("    user: "))
        && lines
            .next()
            .is_some_and(|l| l.starts_with("    oauth_token: "))
        && lines.next() == Some("    git_protocol: https");
    matched && lines.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_github_token_masks_short_and_long_tokens() {
        assert_eq!(mask_github_token(""), "");
        assert_eq!(mask_github_token("short"), "***");
        assert_eq!(mask_github_token("123456789"), "***");
        assert_eq!(mask_github_token(concat!("ghp_", "Abcd1234Efgh5678")), "ghp_...5678");
        assert_eq!(mask_github_token("gho_XXYZ1234QWER"), "gho_...QWER");
        assert!(!mask_github_token(concat!("ghp_", "Abcd1234Efgh5678")).contains("Abcd1234"));
    }

    #[test]
    fn percent_encode_rfc3986_escapes_reserved_chars() {
        assert_eq!(percent_encode_rfc3986("octo-cat"), "octo-cat");
        assert_eq!(percent_encode_rfc3986("octo@two"), "octo%40two");
        assert_eq!(percent_encode_rfc3986("a/b c"), "a%2Fb%20c");
        assert_eq!(percent_encode_rfc3986("safe~._-09"), "safe~._-09");
    }

    #[test]
    fn parse_github_scopes_splits_commas_and_spaces() {
        assert_eq!(
            parse_github_scopes("repo, read:user ,  workflow"),
            vec!["repo", "read:user", "workflow"]
        );
        assert_eq!(parse_github_scopes(""), Vec::<String>::new());
        assert_eq!(
            parse_github_scopes("repo read:user"),
            vec!["repo", "read:user"]
        );
    }

    #[test]
    fn panel_synced_hosts_yml_detection_is_exact() {
        let panel = "github.com:\n    user: octo-a\n    oauth_token: ghp_x\n    git_protocol: https\n";
        assert!(is_panel_synced_hosts_yml(panel));
        assert!(!is_panel_synced_hosts_yml(
            "github.com:\n    user: octo-a\n    oauth_token: ghp_x\n    git_protocol: https\notherhost.com:\n    user: keep\n"
        ));
        assert!(!is_panel_synced_hosts_yml("user-managed: true\n"));
        assert!(!is_panel_synced_hosts_yml(""));
    }

    #[test]
    fn apply_and_clear_github_account_host_files_roundtrip() {
        // 防无 git 环境误报：无 git 时跳过（正式环境由集成测试覆盖）。
        if which::which("git").is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(home.join(".config").join("gh")).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = LegacyName\n[credential]\n\thelper = cache\n[init]\n\tdefaultBranch = main\n",
        )
        .unwrap();

        let token = concat!("ghp_", "MockTOKEN1234567890");
        apply_github_account_to_host(
            &data,
            &home,
            "octo-mock",
            token,
            Some("Alice Mock"),
            Some("alice@example.com"),
        )
        .unwrap();

        // 凭据文件内容与 0600 权限。
        let cred = git_credentials_file(&data);
        assert_eq!(
            fs::read_to_string(&cred).unwrap(),
            format!("https://octo-mock:{token}@github.com\n")
        );
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&cred).unwrap().permissions().mode() & 0o777, 0o600);

        // hosts.yml 内容与 0600 权限。
        let hosts = home.join(".config").join("gh").join("hosts.yml");
        assert_eq!(
            fs::read_to_string(&hosts).unwrap(),
            format!("github.com:\n    user: octo-mock\n    oauth_token: {token}\n    git_protocol: https\n")
        );
        assert_eq!(fs::metadata(&hosts).unwrap().permissions().mode() & 0o777, 0o600);

        // 精准限定：仅 https://github.com 绑定 helper，全局 helper / 其他配置零变化。
        let cfg_get = |key: &str| -> Option<String> {
            let out = Command::new("git")
                .arg("config")
                .arg("--file")
                .arg(home.join(".gitconfig"))
                .arg("--get")
                .arg(key)
                .output()
                .unwrap();
            if out.status.success() {
                Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
            } else {
                None
            }
        };
        assert_eq!(
            cfg_get("credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred.display())
        );
        assert_eq!(cfg_get("credential.helper").unwrap(), "cache");
        assert_eq!(cfg_get("user.name").unwrap(), "Alice Mock");
        assert_eq!(cfg_get("user.email").unwrap(), "alice@example.com");
        assert_eq!(cfg_get("init.defaultBranch").unwrap(), "main");

        // 特殊字符 token / login 走 RFC 3986 编码；未填署名字段时 user.name 保留。
        apply_github_account_to_host(&data, &home, "octo@two", "gho_a@b/c d~", None, None).unwrap();
        assert_eq!(
            fs::read_to_string(&cred).unwrap(),
            concat!("https://octo%40two:", "gho_a%40b%2Fc%20d~", "@github.com\n")
        );
        assert_eq!(
            fs::read_to_string(&hosts).unwrap(),
            "github.com:\n    user: octo@two\n    oauth_token: gho_a@b/c d~\n    git_protocol: https\n"
        );
        assert_eq!(cfg_get("user.name").unwrap(), "Alice Mock");

        // 清理：删凭据 + 删面板同步的 hosts.yml；.gitconfig 原样保留。
        clear_active_github_credentials(&data, &home);
        assert!(!cred.exists());
        assert!(!hosts.exists());
        assert_eq!(
            cfg_get("credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred.display())
        );
        assert_eq!(cfg_get("credential.helper").unwrap(), "cache");
        assert_eq!(cfg_get("user.name").unwrap(), "Alice Mock");

        // 用户自管 hosts.yml 绝不被清理。
        fs::write(&hosts, "users:\n    octo-a:\n        oauth_token: manual\n").unwrap();
        clear_active_github_credentials(&data, &home);
        assert!(hosts.exists());
    }
}
