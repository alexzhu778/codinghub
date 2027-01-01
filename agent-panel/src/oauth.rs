use crate::crypto::CryptoService;
use crate::db::{Db, ProfileRow};
use crate::models::{
    AgentKind, AuthKind, OAuthSessionStatusResponse, OAuthStartResponse, ProfileSummary,
    SecretPayload,
};
use crate::providers::copilot::{CopilotProvider, OAUTH_FILE_KEY as COPILOT_OAUTH_KEY};
use crate::providers::devin::CREDENTIALS_FILE_KEY as DEVIN_CREDENTIALS_KEY;
use crate::providers::gemini::{GeminiProvider, OAUTH_CREDS_KEY as GEMINI_OAUTH_KEY};
use crate::providers::muse::{MuseProvider, AUTH_FILE_KEY as MUSE_AUTH_KEY};
use crate::providers::opencode::{strip_json_comments, CONFIG_FILE_KEY as OPENCODE_CONFIG_KEY};
use crate::providers::pi::{extract_hint_from_auth_bytes, AUTH_FILE_KEY as PI_AUTH_KEY};
use crate::providers::zcode::{ZcodeProvider, CREDENTIALS_KEY as ZCODE_CREDENTIALS_KEY};
use crate::providers::{inspect_jwt, mask_secret};
use anyhow::{anyhow, bail, Context, Result};
use base64::{
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
    Engine,
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use toml_edit::{value as toml_value, DocumentMut};
use uuid::Uuid;

// Codex (OpenAI ChatGPT)：仅保留托管 refresh_token 续期通道的常量；浏览器
// PKCE 授权端点 / 回调端口 / 重定向 URI 已随 D-017（063 S1）浏览器 OAuth
// 流程整体拆除（登录统一走 D-017 零拷贝独立账号目录 + 原版 CLI 原生登录）。
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_TOKEN_ENDPOINT: &str = "https://auth.openai.com/oauth/token";

// Kimi Code CLI v2 (managed OAuth refresh only; the panel never starts a
// browser OAuth session for Kimi — see `start_session`.
pub const KIMI_OAUTH_TOKEN_ENDPOINT: &str = "https://auth.kimi.com/api/oauth/token";
pub const KIMI_OAUTH_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
const KIMI_MSH_PLATFORM: &str = "kimi_cli";
const KIMI_MSH_VERSION: &str = "2.8.1";

// I-094 / D-017：Claude 官方订阅的伪造 OAuth 常量与换码/刷新发包已整体拆除
// （伪造第三方 UA + 硬编码客户端 ID 的换码/刷新请求），登录与续期改走固定
// 独立账号目录（CLAUDE_CONFIG_DIR）+ 原版 claude CLI 原生自管。

// GitHub Copilot (Device Flow)
pub const COPILOT_DEVICE_CODE_URL: &str = "https://github.com/login/device/code";
pub const COPILOT_ACCESS_TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
pub const COPILOT_CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const COPILOT_SCOPE: &str = "read:user copilot";
pub const GITHUB_USER_URL: &str = "https://api.github.com/user";

// Grok (xAI OAuth refresh)
pub const GROK_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
pub const GROK_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

const FINISHED_RETENTION_SECS: i64 = 600;

/// Shared ceiling for vendor error/response bodies read by the panel
/// (64 KiB), plus the character ceiling applied to sanitized vendor
/// error text before it is stored or returned.
pub(crate) const ERROR_RESPONSE_MAX_BYTES: usize = 64 * 1024;
const SANITIZED_ERROR_MAX_CHARS: usize = 240;
const REDACTED_PLACEHOLDER: &str = "[REDACTED]";

/// Stream-read a response body up to `max_bytes` bytes and stop there,
/// returning lossy UTF-8 text trimmed back to a character boundary so
/// the result never exceeds the byte ceiling. Replaces unbounded
/// `resp.text().await` reads of vendor error bodies.
pub(crate) async fn read_response_text_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, reqwest::Error> {
    let mut buffer: Vec<u8> = Vec::new();
    while buffer.len() < max_bytes {
        let Some(chunk) = resp.chunk().await? else {
            break;
        };
        let remaining = max_bytes - buffer.len();
        let take = chunk.len().min(remaining);
        buffer.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(truncate_bytes_to_limited_text(&buffer, max_bytes))
}

fn truncate_bytes_to_limited_text(bytes: &[u8], max_bytes: usize) -> String {
    let slice = &bytes[..bytes.len().min(max_bytes)];
    // Lossy decoding a slice that ends mid-character expands the tail
    // into a replacement character, so the length check must run on
    // the decoded text even when the byte slice itself is within cap.
    let mut text = String::from_utf8_lossy(slice).into_owned();
    if text.len() > max_bytes {
        let mut cut = max_bytes;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    text
}

/// Sanitize a vendor error string against one known secret value.
pub(crate) fn sanitize_vendor_error_text(raw: &str, secret: &str) -> String {
    sanitize_vendor_error_text_with_secrets(raw, &[secret])
}

/// Sanitize a vendor error string: strip exact secret values plus any
/// generic Bearer token, `sk-` key, credential assignment
/// (`api_key=` / `access_token:` / `Cookie:` / ...), or JWT-shaped
/// token fragment; fold control characters and whitespace to single
/// spaces; truncate to 240 Unicode characters without splitting a
/// multi-byte character.
pub(crate) fn sanitize_vendor_error_text_with_secrets(raw: &str, secrets: &[&str]) -> String {
    let mut text = raw.to_string();
    for secret in secrets {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            text = text.replace(trimmed, REDACTED_PLACEHOLDER);
        }
        if !secret.is_empty() && *secret != trimmed {
            text = text.replace(secret, REDACTED_PLACEHOLDER);
        }
    }
    let mut text: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    text = redact_bearer_tokens(&text);
    text = redact_sk_prefixed_tokens(&text);
    for key in [
        "set-cookie",
        "client_secret",
        "access_token",
        "refresh_token",
        "authorization",
        "x-api-key",
        "api_key",
        "api-key",
        "apikey",
        "id_token",
        "password",
        "passwd",
        "cookie",
        "secret",
        "token",
        "auth",
    ] {
        text = redact_value_after_key(&text, key);
    }
    text = redact_jwt_like_tokens(&text);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(SANITIZED_ERROR_MAX_CHARS).collect()
}

fn find_ascii_case_insensitive(haystack: &str, needle_lower: &str, from: usize) -> Option<usize> {
    let haystack_bytes = haystack.as_bytes();
    let needle_bytes = needle_lower.as_bytes();
    if needle_bytes.is_empty() || from > haystack_bytes.len() {
        return None;
    }
    if haystack_bytes.len() - from < needle_bytes.len() {
        return None;
    }
    let last_start = haystack_bytes.len() - needle_bytes.len();
    (from..=last_start).find(|&start| {
        haystack_bytes[start..start + needle_bytes.len()]
            .iter()
            .zip(needle_bytes.iter())
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

fn has_word_boundary_before(bytes: &[u8], position: usize) -> bool {
    if position == 0 || position > bytes.len() {
        return true;
    }
    let previous = bytes[position - 1];
    !(previous.is_ascii_alphanumeric() || previous == b'_' || previous == b'-')
}

fn is_error_value_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';' | b'}' | b']' | b')'
    )
}

fn redact_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(position) = find_ascii_case_insensitive(input, "bearer", cursor) {
        let word_end = position + "bearer".len();
        if !has_word_boundary_before(bytes, position) {
            result.push_str(&input[cursor..word_end]);
            cursor = word_end;
            continue;
        }
        let mut index = word_end;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b':' | b'"' | b'\'') {
            index += 1;
        }
        let value_start = index;
        while index < bytes.len() && !is_error_value_delimiter(bytes[index]) {
            index += 1;
        }
        if index == value_start {
            result.push_str(&input[cursor..word_end]);
            cursor = word_end;
            continue;
        }
        result.push_str(&input[cursor..value_start]);
        result.push_str(REDACTED_PLACEHOLDER);
        cursor = index;
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_sk_prefixed_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(position) = find_ascii_case_insensitive(input, "sk-", cursor) {
        if !has_word_boundary_before(bytes, position) {
            let next = (position + 3).min(bytes.len());
            result.push_str(&input[cursor..next]);
            cursor = next;
            continue;
        }
        let mut index = position + 3;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric()
                || matches!(bytes[index], b'-' | b'_' | b'.' | b'~'))
        {
            index += 1;
        }
        if index == position + 3 {
            let next = (position + 3).min(bytes.len());
            result.push_str(&input[cursor..next]);
            cursor = next;
            continue;
        }
        result.push_str(&input[cursor..position]);
        result.push_str(REDACTED_PLACEHOLDER);
        cursor = index;
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_value_after_key(input: &str, key: &str) -> String {
    let bytes = input.as_bytes();
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(position) = find_ascii_case_insensitive(input, key, cursor) {
        let key_end = position + key.len();
        if !has_word_boundary_before(bytes, position) {
            result.push_str(&input[cursor..key_end]);
            cursor = key_end;
            continue;
        }
        let mut index = key_end;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'"' | b'\'') {
            index += 1;
        }
        if index >= bytes.len() || !matches!(bytes[index], b':' | b'=') {
            result.push_str(&input[cursor..key_end]);
            cursor = key_end;
            continue;
        }
        index += 1;
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t' | b'"' | b'\'') {
            index += 1;
        }
        let value_start = index;
        while index < bytes.len() && !is_error_value_delimiter(bytes[index]) {
            index += 1;
        }
        if index == value_start {
            result.push_str(&input[cursor..key_end]);
            cursor = key_end;
            continue;
        }
        result.push_str(&input[cursor..value_start]);
        result.push_str(REDACTED_PLACEHOLDER);
        cursor = index;
    }
    result.push_str(&input[cursor..]);
    result
}

fn looks_like_jwt_core(core: &str) -> bool {
    if core.len() < 20 {
        return false;
    }
    let mut segments = core.split('.');
    let mut count = 0usize;
    for segment in &mut segments {
        count += 1;
        if segment.len() < 8
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
            return false;
        }
    }
    count >= 3
}

fn redact_jwt_like_tokens(input: &str) -> String {
    input
        .split_whitespace()
        .map(|token| {
            let prefix_len = token
                .char_indices()
                .take_while(|(_, ch)| matches!(ch, '"' | '\'' | '(' | '[' | '{'))
                .map(|(index, ch)| index + ch.len_utf8())
                .last()
                .unwrap_or(0);
            let suffix_start = token
                .char_indices()
                .rev()
                .take_while(|(_, ch)| matches!(ch, '"' | '\'' | '.' | ',' | ';' | ')' | ']' | '}'))
                .map(|(index, _)| index)
                .last()
                .unwrap_or(token.len());
            if suffix_start <= prefix_len {
                return token.to_string();
            }
            let core = &token[prefix_len..suffix_start];
            // A trailing dot was trimmed as punctuation above; a JWT core
            // therefore keeps its internal dots and still qualifies.
            if looks_like_jwt_core(core) {
                format!(
                    "{}{}{}",
                    &token[..prefix_len],
                    REDACTED_PLACEHOLDER,
                    &token[suffix_start..]
                )
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone)]
enum SessionState {
    Pending,
    Completing,
    Completed(ProfileSummary),
    Failed(String),
}

struct OAuthSession {
    id: String,
    agent: AgentKind,
    name: Option<String>,
    tags: Option<Vec<String>>,
    notes: Option<String>,
    mode: String,
    code_verifier: Option<String>,
    expires_at: DateTime<Utc>,
    status: SessionState,
    cancel_tx: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
pub struct OAuthManager {
    sessions: Arc<Mutex<HashMap<String, OAuthSession>>>,
    db: Db,
    crypto: CryptoService,
    http: reqwest::Client,
    quota_http: reqwest::Client,
}

#[derive(Debug, Deserialize)]
struct CopilotDeviceCodeResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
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
struct CopilotAccessTokenResponse {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubUserProfile {
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    email: Option<String>,
}

impl OAuthManager {
    pub fn new(db: Db, crypto: CryptoService) -> Self {
        let http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build().expect("failed to build OAuth HTTP client");
        let quota_http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).timeout(Duration::from_secs(20)).redirect(reqwest::redirect::Policy::none()).build().expect("failed to build quota HTTP client");
        Self { sessions: Arc::new(Mutex::new(HashMap::new())), db, crypto, http, quota_http }
    }

    pub async fn start_session(
        &self,
        agent: AgentKind,
        name: Option<String>,
        tags: Option<Vec<String>>,
        notes: Option<String>,
    ) -> Result<OAuthStartResponse> {
        self.cleanup_expired();

        let session_id = Uuid::new_v4().to_string();
        let now = Utc::now();
        let clean_name = name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let clean_notes = notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // D-017（063 S1）：五家零拷贝平台（ZERO_COPY_AGENTS）统一拒止面板代发
        // OAuth —— 在任何 I/O、任何监听端口与会话注册之前立即拒绝。
        // Antigravity / Claude 沿用既有精确文案；Codex / Kimi / Grok 与其看齐，
        // 官方订阅统一走 D-017 零拷贝独立账号目录 + 原版 CLI 原生登录与自管续期。
        match agent {
            // D-015 方案 A1：面板不再代发伪造 Antigravity OAuth（无客户端密钥 / 伪造 UA），
            // 引导用户使用原版 agy 独立账号目录登录。
            AgentKind::Antigravity => bail!(
                "Antigravity 已停止面板伪造 OAuth 登录：请使用「新建 Antigravity 账号」创建独立账号目录，并在登录终端中用原版 agy CLI 完成 Google 登录"
            ),
            // I-094 / D-017：Claude 官方订阅切换为合规独立账号目录方案（原版
            // claude CLI 原生登录与自管续期），面板不再代发任何伪造 OAuth 请求。
            AgentKind::Claude => bail!(
                "Claude 官方订阅已切换为 D-017 合规独立账号目录方案（由原版 claude CLI 原生登录与自管续期），面板不再代发 OAuth 请求；请通过「新建独立账号」流程创建并登录"
            ),
            AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok => bail!(
                "{agent} 官方订阅已统一切换为 D-017 零拷贝独立账号目录方案（由原版 CLI 官方登录与自管续期），面板不再代发 OAuth 请求；请通过「新建 / 绑定账号」向导选择「绑定宿主主号」或「新建独立副号」"
            ),
            AgentKind::Gemini => {
                bail!("Gemini CLI 暂不提供控制面浏览器 OAuth 登录，请使用「导入 OAuth JSON (oauth_creds.json)」或「导入本机登录态」。")
            }
            AgentKind::Copilot => {
                let device =
                    request_copilot_device_code_with_client(&self.http, COPILOT_DEVICE_CODE_URL)
                        .await?;
                let interval_secs = device.interval.max(5);
                let ttl_secs = device.expires_in.clamp(60, 1800);
                let dev_expires_at = now + ChronoDuration::seconds(ttl_secs);
                let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

                let session = OAuthSession {
                    id: session_id.clone(),
                    agent,
                    name: clean_name,
                    tags,
                    notes: clean_notes,
                    mode: "device_code".to_string(),
                    code_verifier: Some(device.device_code.clone()),
                    expires_at: dev_expires_at,
                    status: SessionState::Pending,
                    cancel_tx: Some(cancel_tx),
                };

                self.insert_session(session);
                self.spawn_copilot_device_poller(
                    session_id.clone(),
                    device.device_code,
                    interval_secs,
                    dev_expires_at,
                    cancel_rx,
                );

                let instructions = format!(
                    "请打开 {} 输入设备验证码 {} 完成 GitHub Copilot 授权，然后点击「检查是否已自动完成」；也可直接粘贴 gho_/ghu_ Token。",
                    device.verification_uri, device.user_code
                );

                Ok(OAuthStartResponse {
                    session_id,
                    agent,
                    auth_url: device.verification_uri,
                    redirect_uri: device.user_code,
                    mode: "device_code".to_string(),
                    instructions,
                    expires_at: dev_expires_at.to_rfc3339(),
                })
            }
            AgentKind::Zcode | AgentKind::Devin | AgentKind::Muse | AgentKind::Pi
            | AgentKind::Opencode => {
                bail!(
                    "{} 暂不提供控制面浏览器 OAuth 登录，请使用「粘贴 OAuth 凭据导入」、「导入本机当前鉴权」或「新建 API 预设」。",
                    agent
                )
            }
            // D4（088 S2）：omp 已退出配置体系，不提供任何鉴权入口。
            AgentKind::Omp => bail!(
                "omp 已退出配置体系，仅保留历史档案展示与已有实例启动"
            ),
        }
    }

    pub fn get_session_status(&self, session_id: &str) -> Option<OAuthSessionStatusResponse> {
        self.cleanup_expired();
        let guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.get(session_id).map(session_to_status_response)
    }

    pub fn cancel_session(&self, session_id: &str) -> bool {
        self.cleanup_expired();
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut session) = guard.remove(session_id) {
            if let Some(tx) = session.cancel_tx.take() {
                let _ = tx.send(());
            }
            true
        } else {
            false
        }
    }

    pub async fn complete_session(
        &self,
        session_id: &str,
        callback_input: &str,
        name_override: Option<String>,
        tags_override: Option<Vec<String>>,
        notes_override: Option<String>,
    ) -> Result<OAuthSessionStatusResponse> {
        self.cleanup_expired();

        // Snapshot validation metadata first so bad input doesn't destroy a pending session.
        let (agent, mode, code_verifier, expires_at) = {
            let guard = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let session = guard
                .get(session_id)
                .context("OAuth 会话不存在或已过期，请重新发起授权")?;
            match &session.status {
                SessionState::Completed(_) => return Ok(session_to_status_response(session)),
                SessionState::Failed(err) => bail!("OAuth 会话已失败: {err}"),
                SessionState::Completing => bail!("OAuth 会话正在处理回调，请稍候"),
                SessionState::Pending => {}
            }
            (
                session.agent,
                session.mode.clone(),
                session.code_verifier.clone(),
                session.expires_at,
            )
        };

        if Utc::now() > expires_at {
            self.mark_failed(session_id, "OAuth 授权会话已超时（10 分钟），请重新发起");
            bail!("OAuth 授权会话已超时（10 分钟），请重新发起");
        }

        if mode == "device_code" && agent == AgentKind::Copilot {
            let trimmed_input = callback_input.trim();
            let github_token = if is_copilot_direct_token(trimmed_input) {
                trimmed_input.to_string()
            } else {
                let device_code = code_verifier
                    .as_deref()
                    .context("Copilot OAuth 会话缺少 device_code")?;
                match poll_copilot_device_token_with_client(
                    &self.http,
                    COPILOT_ACCESS_TOKEN_URL,
                    device_code,
                )
                .await?
                {
                    CopilotPollResult::AccessToken(tok) => tok,
                    CopilotPollResult::Pending | CopilotPollResult::SlowDown => {
                        bail!("GitHub 尚未完成授权确认，请先在浏览器输入设备验证码完成授权后再试");
                    }
                    CopilotPollResult::Fatal(err) => {
                        self.mark_failed(session_id, &err);
                        bail!("{err}");
                    }
                }
            };

            let (eff_name, eff_tags, eff_notes) = {
                let mut guard = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let session = guard
                    .get_mut(session_id)
                    .context("OAuth 会话不存在或已过期")?;
                match &session.status {
                    SessionState::Completed(_) => return Ok(session_to_status_response(session)),
                    SessionState::Failed(err) => bail!("OAuth 会话已失败: {err}"),
                    SessionState::Completing => bail!("OAuth 会话正在处理回调，请稍候"),
                    SessionState::Pending => {
                        session.status = SessionState::Completing;
                        if let Some(tx) = session.cancel_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                }
                let eff_name = name_override
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| session.name.clone());
                let eff_tags = tags_override.or_else(|| session.tags.clone());
                let eff_notes = notes_override
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| session.notes.clone());
                (eff_name, eff_tags, eff_notes)
            };

            let res = async {
                let (payload, hint) = build_copilot_oauth_payload_with_client(
                    &self.http,
                    GITHUB_USER_URL,
                    &github_token,
                )
                .await?;
                save_oauth_profile(
                    &self.db,
                    &self.crypto,
                    agent,
                    eff_name,
                    payload,
                    hint,
                    eff_tags,
                    eff_notes,
                )
            }
            .await;

            return match res {
                Ok(profile) => {
                    self.mark_completed(session_id, profile.clone());
                    Ok(OAuthSessionStatusResponse {
                        session_id: session_id.to_string(),
                        agent,
                        status: "completed".to_string(),
                        error: None,
                        profile: Some(profile),
                    })
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.mark_failed(session_id, &msg);
                    Err(err)
                }
            };
        }

        // D-017（063 S1）：浏览器回调换码会话已随 Codex 浏览器 OAuth 整体拆除，
        // 能走到这里的只有上面已处理完的 GitHub Copilot Device Flow 会话。
        bail!("{agent} 浏览器 OAuth 回调会话已统一下线（D-017 零拷贝），请改用「新建 / 绑定账号」向导接入官方订阅");
    }

    pub fn http_client(&self) -> &reqwest::Client { &self.http }
    pub fn quota_http_client(&self) -> &reqwest::Client { &self.quota_http }

    pub async fn refresh_codex_token(&self, refresh_token: &str) -> Result<Value> {
        refresh_codex_token_with_client(&self.http, CODEX_TOKEN_ENDPOINT, refresh_token).await
    }

    pub async fn refresh_grok_token(&self, refresh_token: &str) -> Result<Value> {
        refresh_grok_token_with_client(&self.http, GROK_TOKEN_URL, refresh_token).await
    }

    fn spawn_copilot_device_poller(
        &self,
        session_id: String,
        device_code: String,
        initial_interval_secs: u64,
        expires_at: DateTime<Utc>,
        mut cancel_rx: oneshot::Receiver<()>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut interval_secs = initial_interval_secs.max(5);
            loop {
                if Utc::now() >= expires_at {
                    manager.mark_failed(&session_id, "GitHub Copilot 设备授权超时");
                    break;
                }
                tokio::select! {
                    _ = &mut cancel_rx => {
                        break;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(interval_secs)) => {}
                }

                if Utc::now() >= expires_at {
                    manager.mark_failed(&session_id, "GitHub Copilot 设备授权超时");
                    break;
                }

                match poll_copilot_device_token_with_client(
                    &manager.http,
                    COPILOT_ACCESS_TOKEN_URL,
                    &device_code,
                )
                .await
                {
                    Ok(CopilotPollResult::Pending) => continue,
                    Ok(CopilotPollResult::SlowDown) => {
                        interval_secs = interval_secs.saturating_add(5);
                        continue;
                    }
                    Ok(CopilotPollResult::Fatal(err)) => {
                        manager.mark_failed(&session_id, &err);
                        break;
                    }
                    Err(_) => continue,
                    Ok(CopilotPollResult::AccessToken(github_token)) => {
                        let meta = {
                            let mut guard = manager
                                .sessions
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            let Some(session) = guard.get_mut(&session_id) else {
                                break;
                            };
                            if !matches!(session.status, SessionState::Pending) {
                                break;
                            }
                            session.status = SessionState::Completing;
                            session.cancel_tx = None;
                            (
                                session.name.clone(),
                                session.tags.clone(),
                                session.notes.clone(),
                            )
                        };
                        let (name, tags, notes) = meta;
                        match build_copilot_oauth_payload_with_client(
                            &manager.http,
                            GITHUB_USER_URL,
                            &github_token,
                        )
                        .await
                        .and_then(|(payload, hint)| {
                            save_oauth_profile(
                                &manager.db,
                                &manager.crypto,
                                AgentKind::Copilot,
                                name,
                                payload,
                                hint,
                                tags,
                                notes,
                            )
                        }) {
                            Ok(profile) => manager.mark_completed(&session_id, profile),
                            Err(err) => manager.mark_failed(&session_id, &err.to_string()),
                        }
                        break;
                    }
                }
            }
        });
    }

    fn insert_session(&self, session: OAuthSession) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.insert(session.id.clone(), session);
    }

    fn mark_completed(&self, session_id: &str, profile: ProfileSummary) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = guard.get_mut(session_id) {
            session.status = SessionState::Completed(profile);
            session.cancel_tx = None;
        }
    }

    fn mark_failed(&self, session_id: &str, error: &str) {
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = guard.get_mut(session_id) {
            session.status =
                SessionState::Failed(sanitize_vendor_error_text(error, ""));
            session.cancel_tx = None;
        }
    }

    fn cleanup_expired(&self) {
        let now = Utc::now();
        let mut guard = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut remove_ids = Vec::new();
        for (id, session) in guard.iter_mut() {
            if now > session.expires_at {
                match session.status {
                    SessionState::Pending => {
                        session.status =
                            SessionState::Failed("OAuth 授权会话已超时（10 分钟）".to_string());
                        if let Some(tx) = session.cancel_tx.take() {
                            let _ = tx.send(());
                        }
                    }
                    SessionState::Completed(_) | SessionState::Failed(_) => {
                        if now
                            > session.expires_at + ChronoDuration::seconds(FINISHED_RETENTION_SECS)
                        {
                            remove_ids.push(id.clone());
                        }
                    }
                    SessionState::Completing => {}
                }
            }
        }
        for id in remove_ids {
            guard.remove(&id);
        }
    }
}

fn session_to_status_response(session: &OAuthSession) -> OAuthSessionStatusResponse {
    let (status, error, profile) = match &session.status {
        SessionState::Pending | SessionState::Completing => ("pending".to_string(), None, None),
        SessionState::Completed(p) => ("completed".to_string(), None, Some(p.clone())),
        SessionState::Failed(e) => ("failed".to_string(), Some(e.clone()), None),
    };
    OAuthSessionStatusResponse {
        session_id: session.id.clone(),
        agent: session.agent,
        status,
        error,
        profile,
    }
}


fn decode_jwt_payload_json(token: &str) -> Option<Value> {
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

pub fn extract_codex_identity(
    id_token: &str,
    access_token: &str,
) -> (Option<String>, Option<String>) {
    let email = inspect_jwt(id_token)
        .and_then(|(_, e)| e)
        .or_else(|| inspect_jwt(access_token).and_then(|(_, e)| e))
        .or_else(|| {
            decode_jwt_payload_json(access_token).and_then(|v| {
                v.pointer("/https:~1~1api.openai.com~1profile/email")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        });

    let account_id = decode_jwt_payload_json(access_token)
        .or_else(|| decode_jwt_payload_json(id_token))
        .and_then(|v| {
            v.get("https://api.openai.com/auth").and_then(|auth| {
                auth.get("chatgpt_account_id")
                    .or_else(|| auth.get("account_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        });

    (email, account_id)
}

pub async fn refresh_codex_token_with_client(
    http: &reqwest::Client,
    token_endpoint: &str,
    refresh_token: &str,
) -> Result<Value> {
    let trimmed_rt = refresh_token.trim();
    if trimmed_rt.is_empty() {
        bail!("refresh_token 不能为空");
    }

    let params = [
        ("grant_type", "refresh_token"),
        ("client_id", CODEX_CLIENT_ID),
        ("refresh_token", trimmed_rt),
    ];

    let resp = http
        .post(token_endpoint)
        .form(&params)
        .send()
        .await
        .context("Codex refresh_token 刷新请求失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, trimmed_rt);
        bail!("Codex refresh_token 刷新失败 ({status}): {safe_body}");
    }

    let mut val: Value = serde_json::from_str(&body).map_err(|err| {
        anyhow!(
            "Codex 刷新响应解析失败: {}",
            sanitize_vendor_error_text(&err.to_string(), trimmed_rt)
        )
    })?;

    let has_access = val
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_access {
        bail!("Codex 刷新响应缺少 access_token");
    }

    let has_rt = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_rt {
        val["refresh_token"] = Value::String(trimmed_rt.to_string());
    }

    Ok(val)
}

/// Free-function variant of [`OAuthManager::refresh_kimi_token`] with an
/// injectable token endpoint, mirroring the codex/grok refresh seam so
/// loopback tests never touch the real `auth.kimi.com`.
pub async fn refresh_kimi_token_with_client(
    http: &reqwest::Client,
    token_endpoint: &str,
    refresh_token: &str,
    device_id: Option<&str>,
) -> Result<Value> {
    let trimmed_rt = refresh_token.trim();
    if trimmed_rt.is_empty() {
        bail!("refresh_token 不能为空");
    }

    let request = http
        .post(token_endpoint)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("X-Msh-Platform", KIMI_MSH_PLATFORM)
        .header("X-Msh-Version", KIMI_MSH_VERSION);
    let mut request = request;
    if let Some(id) = device_id
        .map(str::trim)
        .filter(|id| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        })
    {
        request = request.header("X-Msh-Device-Id", id);
    }

    let resp = request
        .form(&[
            ("client_id", KIMI_OAUTH_CLIENT_ID),
            ("grant_type", "refresh_token"),
            ("refresh_token", trimmed_rt),
        ])
        .send()
        .await
        .context("Kimi refresh_token 刷新请求失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text_with_secrets(
            &body,
            &[trimmed_rt, device_id.unwrap_or("")],
        );
        bail!("Kimi refresh_token 刷新失败 ({status}): {safe_body}");
    }

    let mut val: Value = serde_json::from_str(&body).map_err(|err| {
        anyhow!(
            "Kimi 刷新响应解析失败: {}",
            sanitize_vendor_error_text_with_secrets(
                &err.to_string(),
                &[trimmed_rt, device_id.unwrap_or("")]
            )
        )
    })?;

    let has_access = val
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_access {
        bail!("Kimi 刷新响应缺少 access_token");
    }

    let has_rt = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_rt {
        val["refresh_token"] = Value::String(trimmed_rt.to_string());
    }

    Ok(val)
}

fn is_copilot_direct_token(input: &str) -> bool {
    let t = input.trim();
    t.starts_with("gho_") || t.starts_with("ghu_") || t.starts_with("github_pat_")
}

enum CopilotPollResult {
    Pending,
    SlowDown,
    AccessToken(String),
    Fatal(String),
}

async fn request_copilot_device_code_with_client(
    http: &reqwest::Client,
    device_code_url: &str,
) -> Result<CopilotDeviceCodeResponse> {
    let resp = http
        .post(device_code_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[("client_id", COPILOT_CLIENT_ID), ("scope", COPILOT_SCOPE)])
        .send()
        .await
        .context("请求 GitHub Copilot 设备码失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, "");
        bail!("GitHub Copilot 设备码接口返回失败 ({status}): {safe_body}");
    }

    serde_json::from_str::<CopilotDeviceCodeResponse>(&body).map_err(|err| {
        anyhow!(
            "GitHub Copilot 设备码响应解析失败: {}",
            sanitize_vendor_error_text(&err.to_string(), "")
        )
    })
}

async fn poll_copilot_device_token_with_client(
    http: &reqwest::Client,
    token_url: &str,
    device_code: &str,
) -> Result<CopilotPollResult> {
    let resp = http
        .post(token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("client_id", COPILOT_CLIENT_ID),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .send()
        .await
        .context("轮询 GitHub Copilot Token 失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body =
            sanitize_vendor_error_text_with_secrets(&body, &[device_code, ""]);
        bail!("GitHub Copilot Token 接口返回失败 ({status}): {safe_body}");
    }

    let parsed: CopilotAccessTokenResponse =
        serde_json::from_str(&body).map_err(|err| {
            anyhow!(
                "GitHub Copilot Token 响应解析失败: {}",
                sanitize_vendor_error_text_with_secrets(&err.to_string(), &[device_code, ""])
            )
        })?;

    if let Some(token) = parsed
        .access_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return Ok(CopilotPollResult::AccessToken(token));
    }

    match parsed.error.as_deref() {
        Some("authorization_pending") | None => Ok(CopilotPollResult::Pending),
        Some("slow_down") => Ok(CopilotPollResult::SlowDown),
        Some("expired_token") => Ok(CopilotPollResult::Fatal(
            "GitHub Copilot 设备验证码已过期，请重新发起授权".to_string(),
        )),
        Some("access_denied") => Ok(CopilotPollResult::Fatal(
            "GitHub Copilot 授权已被用户拒绝".to_string(),
        )),
        Some(other) => {
            let desc = parsed.error_description.unwrap_or_default();
            Ok(CopilotPollResult::Fatal(sanitize_vendor_error_text_with_secrets(
                &format!("GitHub Copilot 授权失败 ({other}): {desc}"),
                &[device_code, ""],
            )))
        }
    }
}

async fn build_copilot_oauth_payload_with_client(
    http: &reqwest::Client,
    user_url: &str,
    github_token: &str,
) -> Result<(SecretPayload, String)> {
    let trimmed = github_token.trim();
    if trimmed.is_empty() {
        bail!("GitHub Token 不能为空");
    }

    let resp = http
        .get(user_url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {trimmed}"))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header(reqwest::header::USER_AGENT, "agent-panel")
        .send()
        .await
        .context("请求 GitHub 用户信息失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, trimmed);
        bail!("GitHub Token 校验失败 ({status}): {safe_body}");
    }

    let user: GitHubUserProfile = serde_json::from_str(&body).map_err(|err| {
        anyhow!(
            "GitHub 用户信息解析失败: {}",
            sanitize_vendor_error_text(&err.to_string(), trimmed)
        )
    })?;

    let oauth_json = json!({
        "github_token": trimmed,
        "login": user.login,
        "email": user.email,
        "token_type": "bearer",
    });
    let normalized = serde_json::to_string_pretty(&oauth_json)?;
    let hint = CopilotProvider::extract_hint_from_oauth(normalized.as_bytes())
        .unwrap_or_else(|| mask_secret(trimmed));

    let mut payload = SecretPayload::default();
    payload
        .files
        .insert(COPILOT_OAUTH_KEY.to_string(), normalized);
    Ok((payload, hint))
}

pub async fn refresh_grok_token_with_client(
    http: &reqwest::Client,
    token_url: &str,
    refresh_token: &str,
) -> Result<Value> {
    let trimmed_rt = refresh_token.trim();
    if trimmed_rt.is_empty() {
        bail!("refresh_token 不能为空");
    }

    let resp = http
        .post(token_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", GROK_CLIENT_ID),
            ("refresh_token", trimmed_rt),
        ])
        .send()
        .await
        .context("Grok refresh_token 刷新请求失败")?;

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, trimmed_rt);
        bail!("Grok refresh_token 刷新失败 ({status}): {safe_body}");
    }

    let mut val: Value = serde_json::from_str(&body).map_err(|err| {
        anyhow!(
            "Grok 刷新响应解析失败: {}",
            sanitize_vendor_error_text(&err.to_string(), trimmed_rt)
        )
    })?;

    let has_access = val
        .get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_access {
        bail!("Grok 刷新响应缺少 access_token");
    }

    let has_rt = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_rt {
        val["refresh_token"] = Value::String(trimmed_rt.to_string());
    }

    Ok(val)
}

/// Validate and convert pasted native OAuth JSON / Token for any supported platform into a
/// `SecretPayload` + masked/email hint.
pub fn parse_native_oauth_import(
    agent: AgentKind,
    raw_json: &str,
) -> Result<(SecretPayload, String)> {
    let trimmed = raw_json.trim();
    if trimmed.is_empty() {
        bail!("OAuth JSON 内容不能为空");
    }

    let mut payload = SecretPayload::default();
    match agent {
        // D-015 方案 A1：面板不再入库任何 Antigravity OAuth 凭据快照，
        // 引导用户走「新建 Antigravity 账号」+ 原版 agy 独立账号目录登录。
        AgentKind::Antigravity => bail!(
            "Antigravity 已停止 OAuth JSON 粘贴入库：请使用「新建 Antigravity 账号」创建独立账号目录，并在登录终端中用原版 agy CLI 完成 Google 登录"
        ),
        // I-094 / D-017 + 063 S1：五家零拷贝平台统一拒止粘贴 OAuth 凭据拷贝入库
        // （原始输入绝不回显），引导改用「新建 / 绑定账号」零拷贝向导。
        AgentKind::Claude => bail!(
            "Claude 官方订阅已切换为 D-017 合规独立账号目录方案（由原版 claude CLI 原生登录与自管续期），面板不再接受 OAuth JSON 粘贴入库；请通过「新建独立账号」流程创建并登录"
        ),
        AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok => bail!(
            "{agent} 官方订阅已统一切换为 D-017 零拷贝独立账号目录方案（由原版 CLI 官方登录与自管续期），面板不再接受 OAuth JSON 粘贴入库；请通过「新建 / 绑定账号」向导选择「绑定宿主主号」或「新建独立副号」"
        ),
        AgentKind::Gemini => {
            let val: Value = serde_json::from_str(trimmed)
                .context("Gemini oauth_creds.json 不是合法的 JSON 格式")?;
            let obj = val
                .as_object()
                .context("Gemini oauth_creds.json 必须是 JSON 对象")?;
            let has_tok = ["access_token", "refresh_token"].iter().any(|k| {
                obj.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            });
            if !has_tok {
                bail!("Gemini oauth_creds.json 缺少有效的 access_token 或 refresh_token");
            }
            let normalized = serde_json::to_string_pretty(&val)?;
            let hint = GeminiProvider::extract_email_from_oauth(normalized.as_bytes())
                .unwrap_or_else(|| "Google OAuth".to_string());
            payload
                .files
                .insert(GEMINI_OAUTH_KEY.to_string(), normalized);
            Ok((payload, hint))
        }
        AgentKind::Copilot => {
            if is_copilot_direct_token(trimmed) {
                let normalized = serde_json::to_string_pretty(&json!({
                    "github_token": trimmed,
                    "token_type": "bearer",
                }))?;
                payload
                    .files
                    .insert(COPILOT_OAUTH_KEY.to_string(), normalized);
                return Ok((payload, mask_secret(trimmed)));
            }
            let mut val: Value = serde_json::from_str(trimmed)
                .context("Copilot 凭据既不是 gho_/ghu_ Token 也不是合法的 JSON 格式")?;
            let tok = CopilotProvider::extract_token_from_oauth(&val)
                .context("Copilot JSON 缺少 github_token / oauth_token / access_token")?;
            if let Some(obj) = val.as_object_mut() {
                obj.entry("github_token".to_string())
                    .or_insert_with(|| Value::String(tok.clone()));
                obj.entry("token_type".to_string())
                    .or_insert_with(|| Value::String("bearer".to_string()));
            }
            let normalized = serde_json::to_string_pretty(&val)?;
            let hint = CopilotProvider::extract_hint_from_oauth(normalized.as_bytes())
                .unwrap_or_else(|| mask_secret(&tok));
            payload
                .files
                .insert(COPILOT_OAUTH_KEY.to_string(), normalized);
            Ok((payload, hint))
        }
        AgentKind::Zcode => {
            let val: Value = serde_json::from_str(trimmed)
                .context("ZCode credentials.json 不是合法的 JSON 格式")?;
            let obj = val
                .as_object()
                .context("ZCode credentials.json 必须是 JSON 对象")?;
            let has_tok = [
                "zcode_jwt_token",
                "zcodejwttoken",
                "access_token",
                "oauth:active_provider",
                "oauth:bigmodel:access_token",
                "oauth:zai:access_token",
            ]
            .iter()
            .any(|k| {
                obj.get(*k)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
            });
            if !has_tok {
                bail!("ZCode 凭据缺少 zcode_jwt_token / zcodejwttoken / access_token");
            }
            let normalized = serde_json::to_string_pretty(&val)?;
            let hint = ZcodeProvider::extract_hint_from_credentials(normalized.as_bytes())
                .unwrap_or_else(|| "ZCode Credentials".to_string());
            payload
                .files
                .insert(ZCODE_CREDENTIALS_KEY.to_string(), normalized);
            Ok((payload, hint))
        }
        AgentKind::Devin => {
            let (toml_str, tok) = if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                let obj = val.as_object().context("Devin JSON 凭据必须是对象")?;
                let tok = ["token", "api_key", "access_token"]
                    .iter()
                    .find_map(|k| {
                        obj.get(*k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .context("Devin JSON 缺少 token / api_key / access_token")?;
                let mut doc = DocumentMut::new();
                doc["token"] = toml_value(tok.as_str());
                doc["api_key"] = toml_value(tok.as_str());
                (doc.to_string(), tok)
            } else {
                let doc = trimmed
                    .parse::<DocumentMut>()
                    .context("Devin credentials.toml 不是合法的 TOML 或 JSON 格式")?;
                let tok = ["token", "api_key", "access_token"]
                    .iter()
                    .find_map(|k| {
                        doc.get(*k)
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .context("Devin credentials.toml 缺少 token / api_key")?;
                (doc.to_string(), tok)
            };
            payload
                .files
                .insert(DEVIN_CREDENTIALS_KEY.to_string(), toml_str);
            Ok((payload, mask_secret(&tok)))
        }
        AgentKind::Muse => {
            if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                let key = MuseProvider::extract_api_key_from_auth(&val)
                    .context("Muse auth.json 缺少有效的 api_key / token / LLM_* 字段")?;
                let normalized = serde_json::to_string_pretty(&val)?;
                payload.files.insert(MUSE_AUTH_KEY.to_string(), normalized);
                return Ok((payload, mask_secret(&key)));
            }
            if trimmed.starts_with("LLM_") {
                let (json_val, key) = if let Some((k, v)) = trimmed.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if v.is_empty() {
                        bail!("Muse LLM key 不能为空");
                    }
                    (json!({ k: v, "api_key": v }), v.to_string())
                } else {
                    (json!({ "api_key": trimmed }), trimmed.to_string())
                };
                payload.files.insert(
                    MUSE_AUTH_KEY.to_string(),
                    serde_json::to_string_pretty(&json_val)?,
                );
                return Ok((payload, mask_secret(&key)));
            }
            bail!("Muse 凭据必须是 auth.json JSON 或 LLM_ 开头的 Key")
        }
        AgentKind::Pi => {
            let val: Value = serde_json::from_str(trimmed)
                .with_context(|| format!("{agent} auth.json 不是合法的 JSON 格式"))?;
            let obj = val
                .as_object()
                .with_context(|| format!("{agent} auth.json 必须是 JSON 对象"))?;
            if obj.is_empty() {
                bail!("{agent} auth.json 不能为空对象");
            }
            let normalized = serde_json::to_string_pretty(&val)?;
            let hint = extract_hint_from_auth_bytes(normalized.as_bytes())
                .unwrap_or_else(|| format!("{agent} auth.json"));
            payload.files.insert(PI_AUTH_KEY.to_string(), normalized);
            Ok((payload, hint))
        }
        // D4（088 S2）：omp 已退出配置体系，拒绝任何 OAuth / auth.json 粘贴导入。
        AgentKind::Omp => bail!(
            "omp 已退出配置体系，仅保留历史档案展示与已有实例启动"
        ),
        AgentKind::Opencode => {
            // Accept a plain JSON object or a JSONC document (comments stripped
            // before parsing); normalized JSON is stored as `opencode.json`.
            let parsed: Value = match serde_json::from_str(trimmed) {
                Ok(val) => val,
                Err(_) => serde_json::from_str(&strip_json_comments(trimmed))
                    .context("OpenCode 凭据不是合法的 JSON/JSONC 格式")?,
            };
            let obj = parsed
                .as_object()
                .context("OpenCode 凭据必须是 JSON 对象")?;
            if obj.is_empty() {
                bail!("OpenCode 凭据不能为空对象");
            }
            let normalized = serde_json::to_string_pretty(&parsed)?;
            let hint = opencode_import_hint(&parsed).unwrap_or_else(|| "OpenCode 配置".to_string());
            payload
                .files
                .insert(OPENCODE_CONFIG_KEY.to_string(), normalized);
            Ok((payload, hint))
        }
    }
}

/// Masked hint for a pasted OpenCode config (first `provider.*.options.apiKey`).
fn opencode_import_hint(val: &Value) -> Option<String> {
    val.get("provider")
        .and_then(Value::as_object)?
        .values()
        .find_map(|entry| {
            entry
                .get("options")
                .and_then(|o| o.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(mask_secret)
        })
        .map(|masked| format!("OpenCode API Key ({masked})"))
}

pub fn save_oauth_profile(
    db: &Db,
    crypto: &CryptoService,
    agent: AgentKind,
    name: Option<String>,
    payload: SecretPayload,
    hint: String,
    tags: Option<Vec<String>>,
    notes: Option<String>,
) -> Result<ProfileSummary> {
    let clean_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if hint.contains('@') {
                format!("{agent} ({hint})")
            } else {
                format!("{agent} OAuth")
            }
        });

    let encrypted = crypto.encrypt_json(&payload)?;
    let now = Utc::now().to_rfc3339();
    let summary = ProfileSummary {
        id: Uuid::new_v4().to_string(),
        agent,
        name: clean_name,
        auth_kind: AuthKind::OAuth,
        base_url: payload.base_url.clone(),
        model: payload.model.clone(),
        credential_hint: Some(hint),
        tags: tags.unwrap_or_default(),
        notes: notes
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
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
    };

    let row = ProfileRow {
        summary: summary.clone(),
        encrypted_payload: encrypted.into_bytes(),
    };
    db.insert_profile(&row)?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_jwt(payload_json: &str) -> String {
        let h = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
        let p = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
        format!("{h}.{p}.sig")
    }

    #[test]
    fn parse_native_oauth_import_supports_gemini_and_rejects_zero_copy_agents() {
        // D-015: Antigravity OAuth JSON import is rejected with clear guidance.
        let id_tok = make_jwt(r#"{"email":"agy@gmail.com","exp":4102444800}"#);
        let agy_json = json!({
            "token": {
                "access_token": "ya29.x",
                "refresh_token": "1//rt",
                "expiry": "2030-01-01T00:00:00Z"
            },
            "id_token": id_tok
        })
        .to_string();
        let agy_b64 = format!("go-keyring-base64:{}", STANDARD.encode(agy_json.as_bytes()));
        let err = parse_native_oauth_import(AgentKind::Antigravity, &agy_b64)
            .expect_err("antigravity oauth import must be rejected");
        assert!(err.to_string().contains("独立账号目录"));

        // 063 S1：Claude / Codex / Kimi / Grok 粘贴 OAuth 凭据全部拒止（原始
        // 输入绝不回显），统一引导 D-017 零拷贝独立账号目录向导。
        for (kind, raw, anchor, guide) in [
            (
                AgentKind::Claude,
                r#"{"accessToken":"claude-paste-tok-001","refreshToken":"claude-paste-rt-001"}"#.to_string(),
                "D-017 合规独立账号目录方案",
                "新建独立账号",
            ),
            (
                AgentKind::Codex,
                json!({
                    "auth_mode": "chatgpt",
                    "tokens": {
                        "id_token": make_jwt(r#"{"email":"user@example.com"}"#),
                        "access_token": "codex-paste-acc-001",
                        "refresh_token": "codex-paste-rt-001"
                    }
                })
                .to_string(),
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
            (
                AgentKind::Kimi,
                r#"{"access_token":"kimi-paste-acc-001","refresh_token":"kimi-paste-rt-001"}"#.to_string(),
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
            (
                AgentKind::Grok,
                r#"{"access_token":"grok-paste-acc-001","refresh_token":"grok-paste-rt-001"}"#.to_string(),
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
        ] {
            let err = parse_native_oauth_import(kind, &raw)
                .expect_err("zero-copy paste import must be rejected");
            let msg = err.to_string();
            assert!(msg.contains(anchor), "{kind}: {msg}");
            assert!(msg.contains(guide), "{kind}: {msg}");
            assert!(!msg.contains("-paste-"), "错误文案零原始输入回显: {msg}");
        }

        let gem_id = make_jwt(r#"{"email":"gem@gmail.com"}"#);
        let gem_json = json!({
            "access_token": "ya29.gem",
            "refresh_token": "1//gem-rt",
            "id_token": gem_id
        })
        .to_string();
        let (p_gem, h_gem) = parse_native_oauth_import(AgentKind::Gemini, &gem_json).unwrap();
        assert_eq!(h_gem, "gem@gmail.com");
        assert!(p_gem.files.contains_key(GEMINI_OAUTH_KEY));
    }

    /// I-094 / D-017（063 S1）：五家零拷贝平台的浏览器 OAuth 会话已彻底拆除——
    /// `start_session` 必须在任何 I/O 之前明确拒绝（各自 D-017 引导文案）、
    /// 零会话入库、零网络发包、零监听端口。
    #[tokio::test]
    async fn oauth_manager_rejects_zero_copy_agents_without_network() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let crypto = CryptoService::load_or_create(tmp.path()).unwrap();
        let manager = OAuthManager::new(db, crypto);

        assert!(manager
            .start_session(AgentKind::Gemini, None, None, None)
            .await
            .is_err());

        for (kind, anchor, guide) in [
            (AgentKind::Antigravity, "独立账号目录", "新建 Antigravity 账号"),
            (AgentKind::Claude, "D-017 合规独立账号目录方案", "新建独立账号"),
            (
                AgentKind::Codex,
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
            (
                AgentKind::Kimi,
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
            (
                AgentKind::Grok,
                "D-017 零拷贝独立账号目录方案",
                "新建 / 绑定账号",
            ),
        ] {
            let err = manager
                .start_session(kind, Some("S1 拒止回归".into()), None, None)
                .await
                .expect_err("zero-copy browser oauth must be rejected");
            let msg = err.to_string();
            assert!(msg.contains(anchor), "{kind}: {msg}");
            if kind != AgentKind::Antigravity {
                assert!(msg.contains("面板不再代发 OAuth"), "{kind}: {msg}");
            }
            assert!(msg.contains(guide), "{kind}: {msg}");
        }

        // 零会话残留：拒绝路径不会创建任何 OAuthSession。
        let guard = manager.sessions.lock().unwrap();
        assert!(
            guard.is_empty(),
            "rejected zero-copy sessions must not be registered"
        );
    }

    #[test]
    fn parse_native_oauth_import_supports_remaining_platforms() {
        // Copilot plain token and JSON
        let (p_cop1, _) =
            parse_native_oauth_import(AgentKind::Copilot, "gho_abcdef123456").unwrap();
        assert!(p_cop1
            .files
            .get(COPILOT_OAUTH_KEY)
            .unwrap()
            .contains("gho_abcdef123456"));

        let (p_cop2, h_cop2) = parse_native_oauth_import(
            AgentKind::Copilot,
            r#"{"access_token":"ghu_xyz98765","login":"octocat"}"#,
        )
        .unwrap();
        assert_eq!(h_cop2, "@octocat");
        assert!(p_cop2
            .files
            .get(COPILOT_OAUTH_KEY)
            .unwrap()
            .contains("github_token"));

        // ZCode
        let zcode_json = json!({
            "zcodejwttoken": make_jwt(r#"{"email":"zc@z.ai"}"#)
        })
        .to_string();
        let (p_zcode, h_zcode) = parse_native_oauth_import(AgentKind::Zcode, &zcode_json).unwrap();
        assert_eq!(h_zcode, "zc@z.ai");
        assert!(p_zcode.files.contains_key(ZCODE_CREDENTIALS_KEY));

        // Devin TOML and JSON
        let (p_devin_t, _) =
            parse_native_oauth_import(AgentKind::Devin, "token = \"devin_tok_1234\"").unwrap();
        assert!(p_devin_t.files.contains_key(DEVIN_CREDENTIALS_KEY));
        let (p_devin_j, _) =
            parse_native_oauth_import(AgentKind::Devin, r#"{"api_key":"devin_json_9999"}"#)
                .unwrap();
        assert!(p_devin_j
            .files
            .get(DEVIN_CREDENTIALS_KEY)
            .unwrap()
            .contains("devin_json_9999"));

        // Muse JSON and LLM_ key
        let (p_muse_j, _) =
            parse_native_oauth_import(AgentKind::Muse, r#"{"api_key":"muse-key-1234"}"#).unwrap();
        assert!(p_muse_j.files.contains_key(MUSE_AUTH_KEY));
        let (p_muse_l, _) =
            parse_native_oauth_import(AgentKind::Muse, "LLM_API_KEY=muse_env_5678").unwrap();
        assert!(p_muse_l
            .files
            .get(MUSE_AUTH_KEY)
            .unwrap()
            .contains("muse_env_5678"));

        // Pi remains supported; D4（088 S2）omp exited the config system and
        // rejects pasted auth.json imports.
        let (p_pi, _) = parse_native_oauth_import(
            AgentKind::Pi,
            r#"{"anthropic":{"type":"api_key","key":"sk-ant-123"}}"#,
        )
        .unwrap();
        assert!(p_pi.files.contains_key(PI_AUTH_KEY));
        let err = parse_native_oauth_import(
            AgentKind::Omp,
            r#"{"openai":{"type":"api_key","key":"sk-oai-123"}}"#,
        )
        .expect_err("omp auth.json import must be rejected");
        assert!(err.to_string().contains("omp 已退出配置体系"));
    }

    #[tokio::test]
    async fn copilot_device_flow_and_grok_refresh_and_unsupported_oauth_work() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        let crypto = CryptoService::load_or_create(tmp.path()).unwrap();
        let manager = OAuthManager::new(db, crypto);

        for kind in [
            AgentKind::Antigravity,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Grok,
            AgentKind::Zcode,
            AgentKind::Devin,
            AgentKind::Muse,
            AgentKind::Pi,
            AgentKind::Omp,
        ] {
            assert!(manager.start_session(kind, None, None, None).await.is_err());
        }

        // Mock Copilot device code, token polling, and GitHub /user
        let mock_gh = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gh_addr = mock_gh.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut s, _)) = mock_gh.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body = if req.contains("POST /login/device/code") {
                        json!({
                            "device_code": "dc_123",
                            "user_code": "ABCD-1234",
                            "verification_uri": "https://github.com/login/device",
                            "expires_in": 900,
                            "interval": 5
                        })
                        .to_string()
                    } else if req.contains("POST /login/oauth/access_token") {
                        json!({
                            "access_token": "gho_mocked_token_999",
                            "token_type": "bearer",
                            "scope": "read:user copilot"
                        })
                        .to_string()
                    } else if req.contains("POST /oauth2/token") {
                        json!({
                            "access_token": "grok_new_acc",
                            "refresh_token": "grok_new_ref",
                            "expires_in": 3600
                        })
                        .to_string()
                    } else {
                        json!({
                            "login": "octocat",
                            "email": "octocat@github.com"
                        })
                        .to_string()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                });
            }
        });

        let dc = request_copilot_device_code_with_client(
            &manager.http,
            &format!("http://{gh_addr}/login/device/code"),
        )
        .await
        .unwrap();
        assert_eq!(dc.user_code, "ABCD-1234");

        let poll = poll_copilot_device_token_with_client(
            &manager.http,
            &format!("http://{gh_addr}/login/oauth/access_token"),
            &dc.device_code,
        )
        .await
        .unwrap();
        let tok = match poll {
            CopilotPollResult::AccessToken(t) => t,
            _ => panic!("expected AccessToken"),
        };
        let (cop_payload, cop_hint) = build_copilot_oauth_payload_with_client(
            &manager.http,
            &format!("http://{gh_addr}/user"),
            &tok,
        )
        .await
        .unwrap();
        assert!(cop_hint.contains("octocat"));
        assert!(cop_payload
            .files
            .get(COPILOT_OAUTH_KEY)
            .unwrap()
            .contains("gho_mocked_token_999"));

        let grok_refreshed = refresh_grok_token_with_client(
            &manager.http,
            &format!("http://{gh_addr}/oauth2/token"),
            "grok_old_ref",
        )
        .await
        .unwrap();
        assert_eq!(grok_refreshed["access_token"], "grok_new_acc");
    }

    /// Kimi Code v2 managed OAuth refresh posts the documented form fields
    /// (client_id + grant_type=refresh_token + refresh_token) with the CLI's
    /// `X-Msh-*` identity headers, and passes the refreshed token payload
    /// through untouched. Fully loopback: never touches `auth.kimi.com`.
    #[tokio::test]
    async fn refresh_kimi_token_posts_form_and_msh_headers() {
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            // Echo the observed request back inside the body so assertions can
            // verify form fields and headers without a real auth server.
            let body = json!({
                "access_token": "kimi_new_acc",
                "refresh_token": "kimi_new_ref",
                "expires_in": 3600,
                "scope": "coding",
                "token_type": "Bearer",
                "observedRequest": req
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });

        let tmp_dir = tempdir().unwrap();
        let crypto = CryptoService::load_or_create(tmp_dir.path()).unwrap();
        let db = Db::open(&tmp_dir.path().join("kimi-refresh.db")).unwrap();
        let manager = OAuthManager::new(db, crypto);

        let refreshed = refresh_kimi_token_with_client(
            manager.http_client(),
            &format!("http://{addr}/api/oauth/token"),
            "kimi_old_ref",
            Some("0f5d2c9e-1111-4aaa-8bbb-222233334444"),
        )
        .await
        .unwrap();
        assert_eq!(refreshed["access_token"], "kimi_new_acc");
        assert_eq!(refreshed["refresh_token"], "kimi_new_ref");
        assert_eq!(refreshed["expires_in"], 3600);

        let observed = refreshed["observedRequest"].as_str().unwrap();
        // HTTP/1.1 wire header names are lowercase (reqwest normalizes them).
        let observed_lower = observed.to_ascii_lowercase();
        assert!(observed_lower.contains("post /api/oauth/token"));
        assert!(observed_lower.contains("x-msh-platform: kimi_cli"));
        assert!(observed_lower.contains("x-msh-version: 2.8.1"));
        assert!(observed_lower.contains(
            "x-msh-device-id: 0f5d2c9e-1111-4aaa-8bbb-222233334444"
        ));
        let (_, form) = observed
            .split_once("\r\n\r\n")
            .expect("request must have a body separator");
        assert!(form.contains("client_id=17e5f671-d194-4dfb-9706-5516cb48c098"));
        assert!(form.contains("grant_type=refresh_token"));
        assert!(form.contains("refresh_token=kimi_old_ref"));
    }

    #[test]
    fn sanitize_vendor_error_text_redacts_secrets_and_truncates_multibyte() {
        let secret = ["sk-", "live-secret-value-1234567890"].concat();
        let generic_bearer = "genericBearerTok998877";
        let generic_sk = ["sk-", "genericDistinct998877"].concat();
        let generic_access = "genericAccess998877";
        let jwt_like = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepart123";
        let raw = format!(
            "Bearer {secret} Bearer {generic_bearer} {generic_sk} access_token={generic_access} api_key={secret} Cookie: session={secret} Authorization: Bearer {jwt_like} \u{1}\u{7}错误 {secret} {}",
            "错".repeat(200)
        );
        let sanitized = sanitize_vendor_error_text(&raw, &secret);
        for leaked in [
            secret.as_str(),
            generic_bearer,
            generic_sk.as_str(),
            generic_access,
            jwt_like,
        ] {
            assert!(!sanitized.contains(leaked), "leaked fragment in: {sanitized}");
        }
        assert!(!sanitized.contains('\n'));
        assert!(!sanitized.contains('\u{1}'));
        assert!(sanitized.chars().count() <= 240);

        let long = "错".repeat(500);
        let truncated = sanitize_vendor_error_text(&long, "");
        assert_eq!(truncated.chars().count(), 240);
    }

    #[tokio::test]
    async fn read_response_text_limited_truncates_oversized_body_to_64kib() {
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap_or(0);
            let body = "错".repeat(30_000);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let resp = reqwest::Client::new()
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .unwrap();
        let text = read_response_text_limited(resp, 64 * 1024).await.unwrap();
        assert!(!text.is_empty());
        assert!(text.len() <= 64 * 1024, "len={}", text.len());

        // Byte cap landing mid-character never panics and stays in cap.
        let source = "错".repeat(100);
        let cut = truncate_bytes_to_limited_text(source.as_bytes(), 100);
        assert!(cut.len() <= 100);
        assert!(cut.chars().all(|ch| ch == '错'));
    }

    #[tokio::test]
    async fn refresh_grok_token_error_body_is_sanitized_and_truncated() {
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap_or(0);
            let body = format!(
                "Bearer grok-secret-token-998877 sk-abcdef-ghijkl {}",
                "错".repeat(400)
            );
            let resp = format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let err = refresh_grok_token_with_client(
            &reqwest::Client::new(),
            &format!("http://{addr}/oauth2/token"),
            "grok-rt-secret-123",
        )
        .await
        .expect_err("500 must fail");
        let msg = err.to_string();
        assert!(!msg.contains("grok-secret-token-998877"), "{msg}");
        assert!(!msg.contains("sk-abcdef-ghijkl"), "{msg}");
        assert!(!msg.contains("grok-rt-secret-123"), "{msg}");
        assert!(msg.chars().count() <= 293, "chars={} msg={msg}", msg.chars().count());
    }
}
