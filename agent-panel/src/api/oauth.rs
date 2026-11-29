use super::{ApiError, AppState};
use crate::models::{
    OAuthCompleteRequest, OAuthSessionStatusResponse, OAuthStartRequest, OAuthStartResponse,
    ProfileSummary,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

pub async fn start_oauth(
    State(state): State<AppState>,
    Json(req): Json<OAuthStartRequest>,
) -> Result<(StatusCode, Json<OAuthStartResponse>), ApiError> {
    let resp = state
        .oauth
        .start_session(req.agent, req.name, req.tags, req.notes)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok((StatusCode::CREATED, Json(resp)))
}

pub async fn get_oauth_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<OAuthSessionStatusResponse>, ApiError> {
    let status = state
        .oauth
        .get_session_status(&id)
        .ok_or_else(|| ApiError::not_found(format!("OAuth 会话 {id} 不存在或已清理")))?;
    Ok(Json(status))
}

pub async fn complete_oauth_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<OAuthCompleteRequest>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let resp = state
        .oauth
        .complete_session(&id, &req.callback_input, req.name, req.tags, req.notes)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let profile = resp
        .profile
        .ok_or_else(|| ApiError::internal("OAuth 授权已完成但未生成 Profile 记录"))?;
    Ok(Json(profile))
}

pub async fn cancel_oauth_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let cancelled = state.oauth.cancel_session(&id);
    if !cancelled {
        return Err(ApiError::not_found(format!("OAuth 会话 {id} 不存在")));
    }
    Ok(Json(json!({
        "cancelled": true,
        "deleted": true,
        "sessionId": id,
    })))
}
