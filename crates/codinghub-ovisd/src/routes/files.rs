//! Group 1 File System read-only endpoints wired to `ovis_file_view_edit` & `ovis_store_primitives`.
//! - `GET /api/fs/stat`
//! - `GET /api/fs/file`
//! - `GET /api/fs/favicon`

use crate::routes::{api_error, blocking_error_response, json_utf8, resolve_pane};
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use ovis_file_view_edit::error::FileEditError;
use ovis_file_view_edit::file_edit::{
    read_editable_text, save_editable_text, MAX_TEXT_SAVE_BODY_BYTES,
};
use ovis_file_view_edit::file_view::{
    cross_site_file_read, file_response, find_file, FileRequest, LocatedFile, ResponseBody,
};
use ovis_store_primitives::project_favicon::find_project_favicon;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Deserialize)]
pub struct FsQuery {
    pub path: Option<String>,
    pub pane_id: Option<String>,
    pub download: Option<String>,
    pub render: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct FaviconQuery {
    pub root: Option<String>,
}

fn check_cross_site(headers: &HeaderMap) -> Option<Response> {
    let site = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok());
    let mode = headers.get("sec-fetch-mode").and_then(|v| v.to_str().ok());
    if cross_site_file_read(site, mode) {
        return Some(api_error(
            StatusCode::FORBIDDEN,
            "cross_site",
            "A file is read from this app or opened in a tab, not loaded by another page",
        ));
    }
    None
}

/// `GET /api/fs/stat`
pub async fn get_fs_stat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FsQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers) {
        return resp;
    }

    let mut cwd: Option<String> = None;
    let mut pane_unread = false;
    if let Some(ref pane_id) = query.pane_id {
        if !pane_id.is_empty() {
            match resolve_pane(&state, pane_id).await {
                Ok(p) => cwd = Some(p.cwd),
                Err(_) => pane_unread = true,
            }
        }
    }
    let path = query.path.unwrap_or_default();

    match state
        .blocking
        .run(move || {
            let found = find_file(&path, cwd.as_deref(), || None, |_| false);
            (found, path, pane_unread)
        })
        .await
    {
        Ok((None, path, pane_unread)) => {
            if pane_unread && !Path::new(&path).is_absolute() {
                api_error(
                    StatusCode::NOT_FOUND,
                    "pane_unknown",
                    "the pane a relative path belongs to could not be read",
                )
            } else {
                api_error(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "no readable file at that path",
                )
            }
        }
        Ok((Some(LocatedFile::Candidates { candidates }), _, _)) => json_utf8(
            StatusCode::CONFLICT,
            &json!({
                "error": {
                    "code": "ambiguous_path",
                    "message": "several files have that name",
                    "candidates": candidates,
                }
            }),
        ),
        Ok((Some(LocatedFile::Info { info, .. }), _, _)) => json_utf8(StatusCode::OK, &info),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/fs/file`
pub async fn get_fs_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FsQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers) {
        return resp;
    }

    let mut cwd: Option<String> = None;
    let mut pane_unread = false;
    if let Some(ref pane_id) = query.pane_id {
        if !pane_id.is_empty() {
            match resolve_pane(&state, pane_id).await {
                Ok(p) => cwd = Some(p.cwd),
                Err(_) => pane_unread = true,
            }
        }
    }

    let path = query.path.unwrap_or_default();
    let download = query.download.as_deref() == Some("1");
    let render = query.render.as_deref() == Some("1");
    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let if_range = headers.contains_key(header::IF_RANGE);

    match state
        .blocking
        .run(move || {
            let found = find_file(&path, cwd.as_deref(), || None, |_| false);
            match found {
                None => {
                    if pane_unread && !Path::new(&path).is_absolute() {
                        Err((
                            StatusCode::NOT_FOUND,
                            "pane_unknown",
                            "the pane a relative path belongs to could not be read".to_string(),
                            None,
                        ))
                    } else {
                        Err((
                            StatusCode::NOT_FOUND,
                            "not_found",
                            "no readable file at that path".to_string(),
                            None,
                        ))
                    }
                }
                Some(LocatedFile::Candidates { candidates }) => Err((
                    StatusCode::CONFLICT,
                    "ambiguous_path",
                    "several files have that name".to_string(),
                    Some(candidates),
                )),
                Some(LocatedFile::Info { info, within }) => {
                    let mut freq = FileRequest::get();
                    if let Some(r) = range_hdr {
                        freq = freq.with_range(r);
                    }
                    if if_range {
                        freq = freq.with_if_range(true);
                    }
                    let resp = file_response(
                        &info,
                        download,
                        render,
                        None,
                        Some(&freq),
                        None,
                        within.as_deref(),
                        false,
                    );
                    let status = resp.status;
                    let hdrs: Vec<(String, String)> = resp.headers.into_iter().collect();
                    let body_bytes = match resp.body {
                        ResponseBody::Empty => Vec::new(),
                        ResponseBody::Bytes(b) => b,
                        ResponseBody::Stream(stream) => stream.collect_all().unwrap_or_default(),
                    };
                    Ok((status, hdrs, body_bytes))
                }
            }
        })
        .await
    {
        Ok(Ok((status_u16, hdrs, bytes))) => {
            let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(status);
            for (k, v) in hdrs {
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(&v),
                ) {
                    builder = builder.header(name, val);
                }
            }
            builder.body(Body::from(bytes)).unwrap_or_else(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "response_build_failed",
                    "failed to build file response",
                )
            })
        }
        Ok(Err((status, code, msg, Some(candidates)))) => json_utf8(
            status,
            &json!({
                "error": {
                    "code": code,
                    "message": msg,
                    "candidates": candidates,
                }
            }),
        ),
        Ok(Err((status, code, msg, None))) => api_error(status, code, msg),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/fs/favicon` — uses `ovis_store_primitives::project_favicon::find_project_favicon`.
pub async fn get_fs_favicon(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FaviconQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers) {
        return resp;
    }
    let root = query.root.unwrap_or_default();
    if root.trim().is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "missing_root", "root is required");
    }

    match state
        .blocking
        .run(move || find_project_favicon(&root))
        .await
    {
        Ok(icon) => json_utf8(StatusCode::OK, &json!({ "icon": icon })),
        Err(err) => blocking_error_response(err),
    }
}

fn file_edit_err_response(err: FileEditError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut err_obj = json!({
        "code": err.code(),
        "message": err.to_string(),
    });
    if let Some(rev) = err.revision() {
        err_obj["revision"] = Value::String(rev.to_string());
    }
    json_utf8(status, &json!({ "error": err_obj }))
}

/// `GET /api/fs/text` — `ovis_file_view_edit::file_edit::read_editable_text`.
pub async fn get_fs_text(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<FsQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers) {
        return resp;
    }
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane",
            "pane_id is required",
        );
    }
    let pane = match resolve_pane(&state, &pane_id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let path = query.path.unwrap_or_default();

    match state
        .blocking
        .run(move || read_editable_text(&path, &pane.cwd))
        .await
    {
        Ok(Ok(editable)) => json_utf8(StatusCode::OK, &editable),
        Ok(Err(err)) => file_edit_err_response(err),
        Err(err) => blocking_error_response(err),
    }
}

/// `PUT /api/fs/text` — `ovis_file_view_edit::file_edit::save_editable_text`.
pub async fn put_fs_text(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = check_cross_site(&headers) {
        return resp;
    }
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase());
    if ct.as_deref() != Some("application/json") {
        return api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "invalid_content_type",
            "send application/json",
        );
    }
    if body.len() > MAX_TEXT_SAVE_BODY_BYTES {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            "request body exceeds maximum text save size",
        );
    }
    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be JSON",
            );
        }
    };
    let Some(obj) = parsed.as_object() else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body must be a JSON object",
        );
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane",
            "pane_id is required",
        );
    }
    let (Some(path), Some(revision), Some(text)) = (
        obj.get("path").and_then(Value::as_str).map(ToString::to_string),
        obj.get("revision").and_then(Value::as_str).map(ToString::to_string),
        obj.get("text").and_then(Value::as_str).map(ToString::to_string),
    ) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "path, revision and text are strings",
        );
    };

    let pane = match resolve_pane(&state, pane_id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || save_editable_text(&path, &pane.cwd, &revision, &text))
        .await
    {
        Ok(Ok(saved)) => json_utf8(StatusCode::OK, &saved),
        Ok(Err(err)) => file_edit_err_response(err),
        Err(err) => blocking_error_response(err),
    }
}
