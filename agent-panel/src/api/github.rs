//! I-048：独立非 Agent「GitHub 鉴权」HTTP 路由层（9 端点，T228–T229）。
//!
//! 物理隔离红线：绝不与 Agent profiles / instances / rotate-capabilities
//! 互通；任何响应与错误体绝不回显明文 token。

use super::{ApiError, AppState};
use crate::db::GitHubAccountRow;
use crate::github_auth::{
    apply_github_account_to_host, cancel_device_flow, clear_active_github_credentials,
    device_flow_exists, github_api_base, github_oauth_base, mask_github_token, poll_device_flow,
    start_device_flow, verify_github_token, AUTH_KIND_PAT, GitHubAccountSummary,
    GitHubDeviceStartResponse, GitHubDeviceStatusResponse,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

/// POST /api/v1/github/accounts —— PAT（Classic / Fine-grained）直录入库。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGitHubPatRequest {
    pub token: String,
    pub label: Option<String>,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
}

/// PUT /api/v1/github/accounts/{id} —— 更新 label / Git 署名 / 可选换 token。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGitHubAccountRequest {
    pub label: Option<String>,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
    pub token: Option<String>,
}

/// POST /api/v1/github/oauth/start —— RFC 8628 Device Flow 发起。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartGitHubDeviceFlowRequest {
    pub label: Option<String>,
    pub git_user_name: Option<String>,
    pub git_user_email: Option<String>,
}

fn clean_text(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn validate_github_token_input(raw: &str) -> Result<String, ApiError> {
    let token = raw.trim();
    if token.is_empty() {
        return Err(ApiError::bad_request("GitHub token 不能为空"));
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ApiError::bad_request(
            "GitHub token 不能包含空白或控制字符",
        ));
    }
    Ok(token.to_string())
}

async fn get_row_or_404(state: &AppState, id: &str) -> Result<GitHubAccountRow, ApiError> {
    state
        .db
        .get_github_account(id)
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found(format!("GitHub 账号 {id} 不存在")))
}

fn decrypt_stored_token(state: &AppState, row: &GitHubAccountRow) -> Result<String, ApiError> {
    let bytes = state
        .crypto
        .decrypt(&row.encrypted_token)
        .map_err(ApiError::from)?;
    String::from_utf8(bytes)
        .map(|s| s.trim().to_string())
        .map_err(|_| ApiError::internal("存储的 GitHub token 解码失败"))
}

/// GET /api/v1/github/accounts —— 账号列表（零明文 token）。
pub async fn list_github_accounts(
    State(state): State<AppState>,
) -> Result<Json<Vec<GitHubAccountSummary>>, ApiError> {
    let rows = state.db.list_github_accounts().map_err(ApiError::from)?;
    Ok(Json(
        rows.iter().map(GitHubAccountSummary::from).collect(),
    ))
}

/// POST /api/v1/github/accounts —— PAT 录入 + `GET /user` 验活后入库。
pub async fn create_github_pat(
    State(state): State<AppState>,
    Json(req): Json<CreateGitHubPatRequest>,
) -> Result<(StatusCode, Json<GitHubAccountSummary>), ApiError> {
    let token = validate_github_token_input(&req.token)?;
    let http = state.oauth.http_client().clone();
    let verified = verify_github_token(&http, &github_api_base(), &token)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let now = chrono::Utc::now().to_rfc3339();
    let row = GitHubAccountRow {
        id: uuid::Uuid::new_v4().to_string(),
        label: clean_text(req.label).unwrap_or_else(|| format!("{} 的 GitHub", verified.login)),
        login: verified.login.clone(),
        display_name: verified.display_name.clone(),
        email: verified.email.clone(),
        auth_kind: AUTH_KIND_PAT.to_string(),
        scopes: verified.scopes.join(" "),
        token_hint: mask_github_token(&token),
        encrypted_token: state
            .crypto
            .encrypt(token.as_bytes())
            .map_err(ApiError::from)?,
        git_user_name: clean_text(req.git_user_name),
        git_user_email: clean_text(req.git_user_email),
        is_active: false,
        created_at: now.clone(),
        updated_at: now.clone(),
        last_verified_at: Some(now),
        last_error: None,
    };
    state.db.insert_github_account(&row).map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(GitHubAccountSummary::from(&row))))
}

/// PUT /api/v1/github/accounts/{id} —— 更新 label / gitUserName / gitUserEmail，
/// 可选替换 token（替换前先验活并刷新 login / scopes / token_hint）。
/// C051-3：若目标账号当前激活且本次请求修改了 gitUserName / gitUserEmail /
/// token 任一，则成功落库后解密最新 token 并即刻同步宿主机
/// （`<data_dir>/git-credentials` + `~/.gitconfig` + 既有 `.config/gh/hosts.yml`）。
pub async fn update_github_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateGitHubAccountRequest>,
) -> Result<Json<GitHubAccountSummary>, ApiError> {
    // C051-3：在字段 move 前先记录本次请求是否触碰署名 / token（None=保留，
    // Some=写入或清空，均计为“本次请求修改了该字段”）。
    let git_user_changed = req.git_user_name.is_some() || req.git_user_email.is_some();
    let token_changed = req.token.is_some();
    let mut row = get_row_or_404(&state, &id).await?;
    if let Some(label) = clean_text(req.label) {
        row.label = label;
    }
    // Some("") 视为清空字段；None 保留原值。
    if let Some(value) = req.git_user_name {
        row.git_user_name = clean_text(Some(value));
    }
    if let Some(value) = req.git_user_email {
        row.git_user_email = clean_text(Some(value));
    }
    row.updated_at = chrono::Utc::now().to_rfc3339();
    if let Some(raw_token) = req.token {
        let token = validate_github_token_input(&raw_token)?;
        let http = state.oauth.http_client().clone();
        let verified = verify_github_token(&http, &github_api_base(), &token)
            .await
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let now = chrono::Utc::now().to_rfc3339();
        row.login = verified.login;
        row.display_name = verified.display_name;
        row.email = verified.email;
        row.scopes = verified.scopes.join(" ");
        row.token_hint = mask_github_token(&token);
        row.encrypted_token = state
            .crypto
            .encrypt(token.as_bytes())
            .map_err(ApiError::from)?;
        row.last_verified_at = Some(now.clone());
        row.updated_at = now;
        row.last_error = None;
    }
    state.db.update_github_account(&row).map_err(ApiError::from)?;
    let refreshed = get_row_or_404(&state, &id).await?;
    // C051-3：当前激活账号的署名/换 token 变更即刻同步宿主机（解密最新已落库
    // token；错误仅携带路径/git stderr，绝不回显 token）。
    if refreshed.is_active && (git_user_changed || token_changed) {
        let token = decrypt_stored_token(&state, &refreshed)?;
        apply_github_account_to_host(
            &state.config.data_dir,
            &state.config.user_home,
            &refreshed.login,
            &token,
            refreshed.git_user_name.as_deref(),
            refreshed.git_user_email.as_deref(),
        )
        .map_err(ApiError::from)?;
    }
    Ok(Json(GitHubAccountSummary::from(&refreshed)))
}

/// DELETE /api/v1/github/accounts/{id} —— 删当前激活号时自动清理
/// `<data_dir>/git-credentials`（及面板同步的 gh hosts.yml）防残留凭据。
pub async fn delete_github_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = get_row_or_404(&state, &id).await?;
    let was_active = row.is_active;
    state.db.delete_github_account(&id).map_err(ApiError::from)?;
    if was_active {
        clear_active_github_credentials(&state.config.data_dir, &state.config.user_home);
    }
    Ok(Json(json!({
        "deleted": true,
        "id": id,
        "clearedHostCredentials": was_active,
    })))
}

/// POST /api/v1/github/accounts/{id}/activate —— 一键激活切换：`0o600` 原子写
/// `<data_dir>/git-credentials` + 精准 `git config --file <user_home>/.gitconfig
/// credential.https://github.com.helper ...` + 可选同步署名与 gh hosts.yml。
pub async fn activate_github_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<GitHubAccountSummary>, ApiError> {
    let row = get_row_or_404(&state, &id).await?;
    let token = decrypt_stored_token(&state, &row)?;
    apply_github_account_to_host(
        &state.config.data_dir,
        &state.config.user_home,
        &row.login,
        &token,
        row.git_user_name.as_deref(),
        row.git_user_email.as_deref(),
    )
    .map_err(ApiError::from)?;
    state
        .db
        .set_active_github_account(&id, &chrono::Utc::now().to_rfc3339())
        .map_err(ApiError::from)?;
    let refreshed = get_row_or_404(&state, &id).await?;
    Ok(Json(GitHubAccountSummary::from(&refreshed)))
}

/// POST /api/v1/github/accounts/{id}/verify —— 按需调 `GET /user` 刷新
/// login / scopes / 状态；失败时把清晰中文错误记入 `lastError`（绝不回显 token）。
pub async fn verify_github_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<GitHubAccountSummary>, ApiError> {
    let row = get_row_or_404(&state, &id).await?;
    let token = decrypt_stored_token(&state, &row)?;
    let http = state.oauth.http_client().clone();
    let now = chrono::Utc::now().to_rfc3339();
    match verify_github_token(&http, &github_api_base(), &token).await {
        Ok(verified) => {
            state
                .db
                .update_github_account_verification(
                    &id,
                    Some(&now),
                    Some(&verified.login),
                    verified.display_name.as_deref(),
                    verified.email.as_deref(),
                    Some(&verified.scopes.join(" ")),
                    None,
                    None,
                )
                .map_err(ApiError::from)?;
        }
        Err(err) => {
            state
                .db
                .update_github_account_verification(
                    &id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(&err.to_string()),
                )
                .map_err(ApiError::from)?;
        }
    }
    let refreshed = get_row_or_404(&state, &id).await?;
    Ok(Json(GitHubAccountSummary::from(&refreshed)))
}

/// POST /api/v1/github/oauth/start —— RFC 8628 Device Flow（独立 client_id）。
pub async fn start_github_oauth(
    State(state): State<AppState>,
    Json(req): Json<StartGitHubDeviceFlowRequest>,
) -> Result<(StatusCode, Json<GitHubDeviceStartResponse>), ApiError> {
    let resp = start_device_flow(
        state.oauth.http_client(),
        &github_oauth_base(),
        req.label,
        req.git_user_name,
        req.git_user_email,
    )
    .await
    .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(resp)))
}

/// GET /api/v1/github/oauth/{session_id}/status —— 按需轮询换票并自动验活入库。
pub async fn get_github_oauth_status(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<GitHubDeviceStatusResponse>, ApiError> {
    if !device_flow_exists(&session_id) {
        return Err(ApiError::not_found(format!(
            "GitHub 设备码会话 {session_id} 不存在或已清理"
        )));
    }
    let resp = poll_device_flow(
        &state.db,
        &state.crypto,
        state.oauth.http_client(),
        &github_oauth_base(),
        &github_api_base(),
        &session_id,
    )
    .await
    .map_err(ApiError::from)?;
    Ok(Json(resp))
}

/// DELETE /api/v1/github/oauth/{session_id} —— 取消设备码会话。
pub async fn cancel_github_oauth(
    State(_state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !cancel_device_flow(&session_id) {
        return Err(ApiError::not_found(format!(
            "GitHub 设备码会话 {session_id} 不存在"
        )));
    }
    Ok(Json(json!({
        "cancelled": true,
        "deleted": true,
        "sessionId": session_id,
    })))
}
