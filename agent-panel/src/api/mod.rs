pub mod agent_defaults;
pub mod api_environment;
pub mod api_pool;
pub mod github;
pub mod instances;
pub mod oauth;
pub mod profiles;
pub mod system;
pub mod usage;
pub mod vendors;

use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::{HerdrClient, HerdrError};
use crate::oauth::OAuthManager;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tower_http::trace::TraceLayer;

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub db: Db,
    pub crypto: CryptoService,
    pub herdr: HerdrClient,
    pub oauth: OAuthManager,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
    pub code: Option<String>,
    pub reason: Option<String>,
}

impl ApiError {
    fn bare(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            code: None,
            reason: None,
        }
    }

    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::BAD_REQUEST, msg)
    }

    /// T140（I-322/I-327）：带稳定 `code` 的错误——响应 JSON 含
    /// `"code": "<code>"`（见 `IntoResponse`），供前端按码分支处理。
    pub fn with_code(
        status: StatusCode,
        code: impl Into<String>,
        msg: impl Into<String>,
    ) -> Self {
        Self {
            status,
            message: msg.into(),
            code: Some(code.into()),
            reason: None,
        }
    }

    pub fn bad_request_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self::with_code(StatusCode::BAD_REQUEST, code, msg)
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::NOT_FOUND, msg)
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::CONFLICT, msg)
    }

    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::FORBIDDEN, msg)
    }

    pub fn service_unavailable(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::SERVICE_UNAVAILABLE, msg)
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self::bare(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn terminal_locked(
        status: StatusCode,
        msg: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            status,
            message: msg.into(),
            code: Some("terminal_locked".to_string()),
            reason: Some(reason.into()),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        if let Some(herdr_err) = err.downcast_ref::<HerdrError>() {
            return match herdr_err {
                HerdrError::Unavailable { .. } => Self::service_unavailable(herdr_err.to_string()),
                HerdrError::Rpc { kind, .. } => match kind.as_str() {
                    "not_found" => Self::not_found(herdr_err.to_string()),
                    "invalid_params" | "usage" => Self::bad_request(herdr_err.to_string()),
                    "conflict" | "already_exists" => Self::conflict(herdr_err.to_string()),
                    _ => Self::bad_request(herdr_err.to_string()),
                },
            };
        }
        Self::internal(err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::Map::new();
        body.insert(
            "error".to_string(),
            serde_json::Value::String(self.message),
        );
        if let Some(code) = self.code {
            body.insert("code".to_string(), serde_json::Value::String(code));
        }
        if let Some(reason) = self.reason {
            body.insert("reason".to_string(), serde_json::Value::String(reason));
        }
        (
            self.status,
            Json(serde_json::Value::Object(body)),
        )
            .into_response()
    }
}

/// Best-effort startup housekeeping (rotate-capabilities snapshot refresh and
/// expired trash sweep). Safe to call once before mounting embedded routers.
pub fn run_startup_housekeeping(state: &AppState) {
    // I-029: best-effort rotate-capabilities snapshot refresh at service
    // startup. Any failure (e.g. an unwritable data dir) must never block
    // routing — it only leaves the on-disk snapshot stale until the next
    // profile write.
    if let Err(err) = system::write_rotate_capabilities_snapshot(state) {
        eprintln!("rotate-capabilities snapshot refresh failed at startup: {err}");
    }
    // 阶段 134 S2b：panel 启动时顺带清理过期回收站条目（不新增常驻定时器）。
    let startup_trash_root = crate::sessions::resolve_trash_sessions_root(
        &state.config.data_dir,
        &state.config.user_home,
    );
    if let Err(err) = crate::sessions::purge_expired_trash(&startup_trash_root, chrono::Utc::now())
    {
        eprintln!("trash expiration sweep failed at startup: {err}");
    }
}

pub fn build_router(state: AppState) -> Router {
    run_startup_housekeeping(&state);
    let api_routes = build_api_routes();

    Router::new()
        .nest("/api/v1", api_routes)
        .fallback(api_not_found)
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            ip_allowlist_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(middleware::from_fn(origin_middleware))
        .with_state(state)
}

/// Embedded router for `codinghub-webd` mounting under `/_panel`.
///
/// Intentionally omits the standalone `ip_allowlist_middleware`, bearer
/// `auth_middleware`, and `origin_middleware` because `codinghub-webd` wraps
/// outer portal authentication (denying `watch`), same-origin validation, and
/// active-seat guards. Calls `.with_state(state)` to erase `AppState` /
/// `CryptoService` from the returned `Router` type.
pub fn build_embedded_router(state: AppState) -> Router {
    Router::new()
        .nest("/api/v1", build_api_routes())
        .fallback(api_not_found)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Internal Unix domain socket router for `0600`
/// `$XDG_RUNTIME_DIR/codinghub-agent-panel.sock` (used by `codinghub-core`
/// `rotate`/`revive`). Omits Cookie/auth/IP/origin middleware and returns JSON
/// `404` for unknown paths instead of SPA HTML.
pub fn build_internal_uds_router(state: AppState) -> Router {
    Router::new()
        .nest("/api/v1", build_api_routes())
        .fallback(api_not_found)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn build_api_routes() -> Router<AppState> {
    Router::new()
        .route("/health", get(system::health))
        .route("/system/engines", get(instances::system_engines))
        .route("/system/overview", get(system::overview))
        .route("/system/active-projects", get(system::active_projects))
        .route(
            "/system/rotate-capabilities",
            get(system::rotate_capabilities),
        )
        .route("/system/backups", get(system::list_backups))
        .route("/system/backups/{id}/restore", post(system::restore_backup))
        // 阶段 135 S2a（C568）：供应商预设（config/vendors/*.toml 单一事实源，
        // 只读链路，camelCase 与前端 vendorRegistry 对齐）。
        // 阶段 138 S3（T584）：用户自定义供应商 CRUD（合并读取 + 落盘）。
        .route(
            "/system/vendor-presets",
            get(vendors::list_vendor_presets).post(vendors::create_vendor_preset),
        )
        .route(
            "/system/vendor-presets/{id}",
            put(vendors::update_vendor_preset).delete(vendors::delete_vendor_preset),
        )
        // 阶段 135 S2a（C568）：API 账号池（只管账号：加密 key / 已选模型 /
        // 查额快照；受管卡同步面见 api_pool 模块头注）。
        .route(
            "/api-pool",
            get(api_pool::list_api_pool).post(api_pool::create_api_pool_entry),
        )
        .route("/api-pool/fetch-models", post(api_pool::fetch_models_for_pool))
        .route(
            "/api-pool/agent-entries",
            post(api_pool::create_agent_entry),
        )
        .route("/api-pool/bind", post(api_pool::bind_api_pool))
        // 阶段 137 S1（T575）：一次性整理接口，必须位于 /api-pool/{id} 之前。
        .route(
            "/api-pool/reconcile",
            post(api_pool::reconcile_api_pool),
        )
        .route(
            "/api-pool/import-existing",
            post(api_pool::import_existing),
        )
        .route(
            "/api-pool/{id}",
            put(api_pool::update_api_pool_entry).delete(api_pool::delete_api_pool_entry),
        )
        .route(
            "/api-pool/{id}/fetch-models",
            post(api_pool::fetch_models_for_entry),
        )
        .route(
            "/api-pool/{id}/refresh-models",
            post(api_pool::refresh_pool_entry_models),
        )
        .route("/api-pool/{id}/test", post(api_pool::test_entry_endpoint))
        .route(
            "/api-pool/{id}/quota",
            get(api_pool::get_entry_quota).post(api_pool::refresh_entry_quota),
        )
        .route("/profiles", get(profiles::list_profiles).post(profiles::create_profile))
        .route("/profiles/import-live", post(profiles::import_live))
        .route("/profiles/import-oauth", post(profiles::import_oauth))
        .route("/profiles/accounts", post(profiles::create_zero_copy_account))
        .route(
            "/profiles/{id}/login-terminal",
            post(profiles::launch_account_login_terminal),
        )
        .route(
            "/system/account-manifests",
            get(profiles::list_account_manifests),
        )
        .route(
            "/system/account-manifests/{agent}",
            put(profiles::update_account_manifest),
        )
        .route(
            "/profiles/antigravity/accounts",
            post(profiles::create_antigravity_account),
        )
        .route(
            "/profiles/{id}/antigravity/login-terminal",
            post(profiles::antigravity_login_terminal),
        )
        .route("/profiles/refresh-quotas", post(profiles::refresh_quotas_batch))
        // 阶段 137 契约 5（S7）：统一额度刷新（POST 触发一轮后台刷新并立即
        // 202，GET 只读进度绝不触发查询）。
        .route(
            "/usage/refresh",
            get(usage::get_usage_refresh).post(usage::post_usage_refresh),
        )
        .route("/profiles/test-endpoint", post(profiles::test_endpoint))
        .route("/profiles/fetch-models", post(profiles::fetch_models))
        .route(
            "/profiles/{id}",
            get(profiles::get_profile)
                .put(profiles::update_profile)
                .delete(profiles::delete_profile),
        )
        .route(
            "/profiles/{id}/account-env",
            get(profiles::get_profile_account_env),
        )
        .route(
            "/profiles/{id}/agy-account",
            get(profiles::get_profile_account_env),
        )
        .route("/profiles/{id}/activate", post(profiles::activate_profile))
        .route(
            "/profiles/{id}/pi-attach",
            post(profiles::pi_attach_profile),
        )
        .route(
            "/profiles/{id}/pi-detach",
            post(profiles::pi_detach_profile),
        )
        .route(
            "/profiles/{id}/runtime-settings",
            get(profiles::get_profile_runtime_settings).put(profiles::update_profile_runtime_settings),
        )
        .route(
            "/profiles/{id}/runtime-settings/refresh-models",
            post(profiles::refresh_profile_runtime_models),
        )
        .route(
            "/agents/{agent}/global-runtime-settings",
            get(profiles::get_global_runtime_settings)
                .put(profiles::update_global_runtime_settings),
        )
        .route(
            "/agents/{agent}/global-runtime-settings/refresh-models",
            post(profiles::refresh_global_runtime_models),
        )
        .route(
            "/agents/{agent}/default-runtime-settings",
            get(agent_defaults::get_agent_default_runtime_settings)
                .put(agent_defaults::put_agent_default_runtime_settings),
        )
        // 阶段 137 S5（T579 / I-289 / I-291）：pi 登录与检测、opencode 登录、
        // opencode 模型实时刷新（GET default-runtime-settings 只返缓存）。
        .route(
            "/agents/pi/login-terminal",
            post(profiles::pi_login_terminal),
        )
        .route("/agents/pi/auth-check", get(profiles::pi_auth_check))
        .route(
            "/agents/opencode/login-terminal",
            post(profiles::opencode_login_terminal),
        )
        .route(
            "/agents/opencode/refresh-models",
            post(profiles::refresh_opencode_models),
        )
        // Stage 165 (C1 / C3): 泛化单目录与多副本 TUI 登录终端与手动刷新只读扫描端点。
        .route(
            "/agents/{agent}/login-terminal",
            post(profiles::agent_login_terminal),
        )
        .route(
            "/agents/{agent}/refresh-env",
            post(system::refresh_agent_env),
        )
        .route(
            "/agents/{agent}/env-summary",
            get(system::get_agent_env_summary),
        )
        // 阶段 137 S2（T576 / I-288）：API 专用环境挂载记录（仅 claude/codex，
        // 只写挂载表，与 activate / 默认指针互不相干）。
        .route(
            "/agents/{agent}/api-environment",
            get(api_environment::get_api_environment),
        )
        .route(
            "/agents/{agent}/api-environment/mount",
            post(api_environment::mount_api_environment),
        )
        // 090 S1 (C188)：OMP 已录 API 只读汇总（分组展示用，绝不回传密钥/路径）。
        .route("/agents/omp/providers", get(profiles::list_omp_providers))
        .route("/agents/pi/providers", get(profiles::list_pi_providers))
        .route("/profiles/{id}/check", post(profiles::check_profile))
        .route("/profiles/{id}/reveal-key", post(profiles::reveal_profile_key))
        .route("/profiles/{id}/quota", post(profiles::refresh_profile_quota))
        .route(
            "/profiles/{id}/refresh-token",
            post(profiles::refresh_profile_token),
        )
        .route("/oauth/start", post(oauth::start_oauth))
        .route(
            "/oauth/sessions/{id}",
            get(oauth::get_oauth_session).delete(oauth::cancel_oauth_session),
        )
        .route(
            "/oauth/sessions/{id}/complete",
            post(oauth::complete_oauth_session),
        )
        // I-048：独立非 Agent「GitHub 登录鉴权」——与 Agent profiles / Copilot
        // OAuth 物理隔离的 9 条路由（绝不入 AgentKind / AGENT_ORDER）。
        .route(
            "/github/accounts",
            get(github::list_github_accounts).post(github::create_github_pat),
        )
        .route(
            "/github/accounts/{id}",
            put(github::update_github_account).delete(github::delete_github_account),
        )
        .route(
            "/github/accounts/{id}/activate",
            post(github::activate_github_account),
        )
        .route(
            "/github/accounts/{id}/verify",
            post(github::verify_github_account),
        )
        .route("/github/oauth/start", post(github::start_github_oauth))
        .route(
            "/github/oauth/{session_id}/status",
            get(github::get_github_oauth_status),
        )
        .route(
            "/github/oauth/{session_id}",
            delete(github::cancel_github_oauth),
        )
        .route("/sessions", get(instances::list_sessions))
        .route("/sessions/delete", post(instances::delete_sessions))
        .route("/sessions/trash", get(instances::list_trashed_sessions))
        .route(
            "/sessions/trash/restore",
            post(instances::restore_trashed_session),
        )
        .route(
            "/sessions/trash/purge",
            post(instances::purge_trashed_session),
        )
        .route("/instances", get(instances::list_instances))
        .route("/instances/subclis", get(instances::list_subclis))
        .route("/instances/launch", post(instances::launch_instance))
        .route("/instances/resume", post(instances::resume_session))
        .route("/instances/{target}/ws", get(instances::ws_terminal))
        .route("/instances/{target}/screen", get(instances::read_screen))
        .route("/instances/{target}/send", post(instances::send_text))
        .route("/instances/{target}/keys", post(instances::send_keys))
        .route("/instances/{target}/interrupt", post(instances::interrupt))
        .route("/instances/{target}/kill", post(instances::kill))
        .route(
            "/instances/{target}/switch-options",
            get(instances::get_switch_options),
        )
        .route(
            "/instances/{target}/switch-profile",
            post(instances::switch_instance_profile),
        )
        .route(
            "/instances/{target}/restart",
            post(instances::restart_instance),
        )
        .route("/instances/{target}", delete(instances::delete_instance))
}

async fn ip_allowlist_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        if !state.config.allowlist.is_allowed(addr.ip()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "error": format!("Forbidden: IP {} is not in allowed CIDR ranges", addr.ip())
                })),
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let digest_a = Sha256::digest(a.as_bytes());
    let digest_b = Sha256::digest(b.as_bytes());
    let mut diff = 0u8;
    for i in 0..digest_a.len() {
        diff |= digest_a[i] ^ digest_b[i];
    }
    diff == 0
}

/// Parse an `Origin` value into `(host, explicit_port, scheme_default_port)`.
/// `explicit_port` is `None` when the Origin omits the port (the common
/// browser form for standard 80/443 origins); `scheme_default_port` is the
/// scheme's known default (`80`/`443`), if any.
fn parse_origin_authority(origin: &str) -> Option<(String, Option<u16>, Option<u16>)> {
    let url = url::Url::parse(origin.trim()).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    // `Url::host_str` keeps brackets on IPv6 literals (`[::1]`) while the
    // Host-header parser strips them; normalize both sides to bare form.
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .map(str::to_string)
        .unwrap_or(host);
    Some((host, url.port(), url.port_or_known_default()))
}

/// Parse a `Host` header value into `(host, port)`; `port` is `None` when
/// the header omits it (browsers omit default ports behind a reverse proxy).
fn parse_host_authority(host: &str) -> Option<(String, Option<u16>)> {
    let raw = host.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let end = rest.find(']')?;
        let inner = &rest[..end];
        let after = &rest[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p.parse::<u16>().ok()?)
        } else {
            return None;
        };
        return Some((inner.to_ascii_lowercase(), port));
    }
    if raw.matches(':').count() == 1 {
        let (inner, port_raw) = raw.split_once(':')?;
        if inner.is_empty() {
            return None;
        }
        let port = port_raw.parse::<u16>().ok()?;
        Some((inner.to_ascii_lowercase(), Some(port)))
    } else {
        Some((raw.to_ascii_lowercase(), None))
    }
}

fn origin_matches_host(origin: &str, host: &str) -> bool {
    let (Some((o_host, o_explicit_port, o_default_port)), Some((h_host, h_port))) = (
        parse_origin_authority(origin),
        parse_host_authority(host),
    ) else {
        return false;
    };
    o_host == h_host && (o_explicit_port == h_port || o_default_port == h_port)
}

fn origin_check_required(
    method: &Method,
    path: &str,
    origin: Option<&str>,
    upgrade: Option<&str>,
) -> bool {
    let Some(_origin) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    let is_ws_upgrade = upgrade
        .map(|u| {
            u.to_ascii_lowercase()
                .split(',')
                .any(|t| t.trim() == "websocket")
        })
        .unwrap_or(false);
    if is_ws_upgrade {
        return true;
    }
    *method == Method::GET
        && path.starts_with("/api/v1/instances/")
        && path.ends_with("/ws")
}

fn origin_request_allowed(
    method: &Method,
    path: &str,
    origin: Option<&str>,
    host: Option<&str>,
    upgrade: Option<&str>,
) -> bool {
    if !origin_check_required(method, path, origin, upgrade) {
        return true;
    }
    match (origin, host) {
        (Some(o), Some(h)) => origin_matches_host(o, h),
        _ => false,
    }
}

async fn origin_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri().authority().map(|a| a.as_str().to_string()));
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !origin_request_allowed(
        &method,
        &path,
        origin.as_deref(),
        host.as_deref(),
        upgrade.as_deref(),
    ) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "Forbidden: cross-origin Origin is not allowed"
            })),
        )
            .into_response();
    }
    next.run(req).await
}

async fn auth_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.config.token.as_deref() else {
        return next.run(req).await;
    };

    let path = req.uri().path();
    if req.method() == Method::OPTIONS || path == "/api/v1/health" || !path.starts_with("/api/") {
        return next.run(req).await;
    }

    let auth_header_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .is_some_and(|tok| constant_time_eq(tok, expected));

    let panel_header_ok = req
        .headers()
        .get("X-Panel-Token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|tok| constant_time_eq(tok, expected));

    let ws_query_token_ok = path.ends_with("/ws")
        && req.uri().query().is_some_and(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
                k == "token" && constant_time_eq(v.as_ref().trim(), expected)
            })
        });

    if auth_header_ok || panel_header_ok || ws_query_token_ok {
        return next.run(req).await;
    }

    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Unauthorized: invalid or missing token" })),
    )
        .into_response()
}

async fn api_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "API endpoint not found" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod embedded_tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    fn make_test_state(
        token: Option<&str>,
        allow_cidrs: Vec<String>,
    ) -> (tempfile::TempDir, AppState) {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();
        let config = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            token.map(str::to_string),
            allow_cidrs,
        )
        .unwrap();
        config.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&config.data_dir).unwrap();
        let db = Db::open(&config.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config,
            db,
            crypto,
            herdr,
            oauth,
        };
        (tmp, state)
    }

    async fn spawn_router(router: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        addr
    }

    async fn send_get(addr: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        let (head, body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        (status, body.to_string())
    }

    #[tokio::test]
    async fn standalone_enforces_ip_allowlist_and_auth_while_embedded_and_uds_omit_them() {
        let (_tmp, state) = make_test_state(
            Some("secret-token"),
            vec!["192.168.10.0/24".to_string()],
        );
        let standalone_addr = spawn_router(build_router(state.clone())).await;
        let embedded_addr = spawn_router(build_embedded_router(state.clone())).await;
        let uds_addr = spawn_router(build_internal_uds_router(state)).await;

        // Standalone rejects non-allowlisted IP (127.0.0.1) even on /health.
        let (code, body) = send_get(standalone_addr, "/api/v1/health", None).await;
        assert_eq!(code, 403, "standalone must enforce ip allowlist: {body}");

        // Embedded omits ip_allowlist_middleware and auth_middleware.
        let (code, body) = send_get(embedded_addr, "/api/v1/health", None).await;
        assert_eq!(code, 200, "embedded must allow non-allowlisted peer: {body}");
        let (code, body) = send_get(embedded_addr, "/api/v1/profiles", None).await;
        assert_eq!(code, 200, "embedded must omit bearer auth middleware: {body}");

        // Internal UDS router omits auth/ip middleware and returns JSON 404 on unknown paths.
        let (code, body) = send_get(uds_addr, "/api/v1/profiles", None).await;
        assert_eq!(code, 200, "uds router must omit auth/ip middleware: {body}");
        let (code, body) = send_get(uds_addr, "/unknown-path", None).await;
        assert_eq!(code, 404, "uds router must return 404 on non-API path: {body}");
        assert!(body.contains("API endpoint not found"), "body={body}");

        // Standalone with loopback allowlisted still enforces bearer auth_middleware.
        let (_tmp2, auth_state) = make_test_state(
            Some("secret-token"),
            vec!["127.0.0.1/32".to_string()],
        );
        let auth_addr = spawn_router(build_router(auth_state)).await;
        let (code, body) = send_get(auth_addr, "/api/v1/profiles", None).await;
        assert_eq!(code, 401, "standalone must reject missing token: {body}");
        let (code, body) = send_get(auth_addr, "/api/v1/profiles", Some("secret-token")).await;
        assert_eq!(code, 200, "standalone must accept valid bearer token: {body}");
    }
}
