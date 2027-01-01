//! Stage 191 (`189-D1` / `DenyCredentialPathsLayer`): credential-directory denylist.
use crate::guards::decode_uri_component;
use crate::static_dist::RespBody;
use bytes::Bytes;
use http::{Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};

const CREDENTIAL_REL_DIRS: &[&str] = &[
    ".agent-panel", ".config/codinghub",
    ".config/codinghub/auth.json", ".config/codinghub/devices.json",
    ".config/ovis/devices.json", ".config/ovis/env", ".claude", ".codex", ".gemini",
];
const PATH_KEYS: &[&str] = &[
    "path", "old_path", "dir", "directory", "root", "projectDir", "parent", "cwd", "expected_checkout",
];

pub fn is_credential_guarded_path(p: &str) -> bool {
    matches!(
        p,
        "/api/subcli/worktrees"
            | "/api/subcli/gc"
            | "/_portal/api/workspaces"
            | "/_portal/api/workspaces/preflight"
            | "/_internal/mail/system-now"
            | "/api/fs"
            | "/api/workspace"
            | "/api/worktree"
    ) || p.starts_with("/_init/api/")
        || p.starts_with("/api/fs/")
        || p.starts_with("/api/workspace/")
        || p.starts_with("/api/worktree/")
}

pub fn forbidden_path_response() -> Response<RespBody> {
    let body = json!({ "error": "禁止访问凭据目录", "code": "forbidden_path" }).to_string();
    Response::builder().status(StatusCode::FORBIDDEN)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed()).expect("403 resp")
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp { Component::CurDir => {} Component::ParentDir => { out.pop(); } other => out.push(other.as_os_str()) }
    }
    out
}

/// Canonicalize `path` directly or its deepest existing ancestor (resolves symlinks and `..`).
fn canonicalize_with_ancestor(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) { return canon; }
    let normalized = lexical_normalize(path);
    if let Ok(canon) = std::fs::canonicalize(&normalized) { return canon; }
    let (mut suffix, mut cur) = (Vec::new(), normalized.as_path());
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent().filter(|p| !p.as_os_str().is_empty()) else { break; };
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in suffix.into_iter().rev() { canon.push(seg); }
            return lexical_normalize(&canon);
        }
        cur = parent;
    }
    normalized
}

fn expand_candidate(raw: &str, home: &Path) -> Option<PathBuf> {
    let t = raw.trim();
    if t.is_empty() { return None; }
    if t == "~" { return Some(home.to_path_buf()); }
    if let Some(rest) = t.strip_prefix("~/") { return Some(home.join(rest)); }
    let p = PathBuf::from(t);
    Some(if p.is_absolute() { p } else { home.join(p) })
}

pub fn is_forbidden_credential_path(raw_path: &str, home: &Path, extra: &[PathBuf]) -> bool {
    let Some(candidate) = expand_candidate(raw_path, home) else { return false; };
    let (resolved, canon_home) = (canonicalize_with_ancestor(&candidate), canonicalize_with_ancestor(home));
    CREDENTIAL_REL_DIRS.iter().any(|rel| {
        let forbidden = canonicalize_with_ancestor(&canon_home.join(rel));
        resolved == forbidden || resolved.starts_with(&forbidden)
    }) || extra.iter().any(|p| {
        let forbidden = canonicalize_with_ancestor(p);
        resolved == forbidden || resolved.starts_with(&forbidden)
    })
}

fn decode_query_part(s: &str) -> String {
    let plus = s.replace('+', " ");
    decode_uri_component(&plus).unwrap_or(plus)
}

pub fn check_query_credential_paths(pathname: &str, raw_uri: &str, home: &Path, extra: &[PathBuf]) -> Option<Response<RespBody>> {
    if !is_credential_guarded_path(pathname) { return None; }
    let (_, query) = raw_uri.split_once('?')?;
    for (raw_k, raw_v) in query.split('&').filter_map(|p| p.split_once('=')) {
        if raw_v.is_empty() { continue; }
        let k = decode_query_part(raw_k);
        if PATH_KEYS.contains(&k.as_str()) && is_forbidden_credential_path(&decode_query_part(raw_v), home, extra) {
            return Some(forbidden_path_response());
        }
    }
    None
}

pub fn check_json_body_credential_paths(pathname: &str, body: &[u8], home: &Path, extra: &[PathBuf]) -> Option<Response<RespBody>> {
    if !is_credential_guarded_path(pathname) || body.is_empty() { return None; }
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else { return None; };
    let child_segs: Vec<&str> = ["name", "folderName"].iter()
        .filter_map(|k| map.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    for raw in PATH_KEYS.iter().filter_map(|k| map.get(*k).and_then(Value::as_str)) {
        if is_forbidden_credential_path(raw, home, extra)
            || child_segs.iter().any(|s| is_forbidden_credential_path(&format!("{}/{s}", raw.trim_end_matches('/')), home, extra))
        { return Some(forbidden_path_response()); }
    }
    None
}
