pub mod github;
pub mod instances;
pub mod oauth;
pub mod profiles;
pub mod system;

use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::{HerdrClient, HerdrError};
use crate::oauth::OAuthManager;
use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use rust_embed::RustEmbed;
use serde_json::json;
use std::net::SocketAddr;
use tower_http::{
    cors::{Any, CorsLayer},
    trace::TraceLayer,
};

#[derive(RustEmbed)]
#[folder = "web/dist"]
struct WebAssets;

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub db: Db,
    pub crypto: CryptoService,
    pub herdr: HerdrClient,
    pub oauth: OAuthManager,
}

pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: msg.into(),
        }
    }

    pub fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            message: msg.into(),
        }
    }

    pub fn conflict(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            message: msg.into(),
        }
    }

    pub fn service_unavailable(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: msg.into(),
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: msg.into(),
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
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

pub fn build_router(state: AppState) -> Router {
    // I-029: best-effort rotate-capabilities snapshot refresh at service
    // startup (build_router is main.rs's only non-test call site). Any
    // failure (e.g. an unwritable data dir) must never block routing — it
    // only leaves the on-disk snapshot stale until the next profile write.
    if let Err(err) = system::write_rotate_capabilities_snapshot(&state) {
        eprintln!("rotate-capabilities snapshot refresh failed at startup: {err}");
    }
    let api_routes = Router::new()
        .route("/health", get(system::health))
        .route("/system/overview", get(system::overview))
        .route(
            "/system/rotate-capabilities",
            get(system::rotate_capabilities),
        )
        .route("/system/backups", get(system::list_backups))
        .route("/system/backups/{id}/restore", post(system::restore_backup))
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
        .route("/profiles/test-endpoint", post(profiles::test_endpoint))
        .route("/profiles/fetch-models", post(profiles::fetch_models))
        .route(
            "/profiles/{id}",
            get(profiles::get_profile)
                .put(profiles::update_profile)
                .delete(profiles::delete_profile),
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
        .route("/instances", get(instances::list_instances))
        .route("/instances/launch", post(instances::launch_instance))
        .route("/instances/resume", post(instances::resume_session))
        .route(
            "/instances/agy-quota-monitors",
            get(profiles::list_agy_quota_monitors),
        )
        .route(
            "/instances/agy-quota-monitors/{id}/restart",
            post(profiles::restart_agy_quota_monitor),
        )
        .route("/instances/{target}/ws", get(instances::ws_terminal))
        .route("/instances/{target}/screen", get(instances::read_screen))
        .route("/instances/{target}/send", post(instances::send_text))
        .route("/instances/{target}/keys", post(instances::send_keys))
        .route("/instances/{target}/interrupt", post(instances::interrupt))
        .route("/instances/{target}/kill", post(instances::kill))
        .route(
            "/instances/{target}/switch-profile",
            post(instances::switch_instance_profile),
        )
        .route(
            "/instances/{target}/restart",
            post(instances::restart_instance),
        )
        .route("/instances/{target}", delete(instances::delete_instance));

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(Any);

    Router::new()
        .nest("/api/v1", api_routes)
        .fallback(serve_spa)
        .layer(middleware::from_fn_with_state(state.clone(), auth_middleware))
        .layer(cors)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            ip_allowlist_middleware,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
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

    let expected_bytes = expected.as_bytes();

    let auth_header_ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_bytes));

    let panel_header_ok = req
        .headers()
        .get("X-Panel-Token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_bytes));

    let ws_query_token_ok = path.ends_with("/ws")
        && req.uri().query().is_some_and(|q| {
            url::form_urlencoded::parse(q.as_bytes()).any(|(k, v)| {
                k == "token" && constant_time_eq(v.as_ref().trim().as_bytes(), expected_bytes)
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

async fn serve_spa(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "API endpoint not found" })),
        )
            .into_response();
    }

    let asset = if path.is_empty() {
        WebAssets::get("index.html")
    } else {
        WebAssets::get(path).or_else(|| WebAssets::get("index.html"))
    };

    match asset {
        Some(content) => {
            let mime = if path.is_empty() || WebAssets::get(path).is_none() {
                "text/html; charset=utf-8".to_string()
            } else {
                mime_guess::from_path(path)
                    .first_or_octet_stream()
                    .to_string()
            };
            let mut resp = Response::new(axum::body::Body::from(content.data.into_owned()));
            if let Ok(val) = HeaderValue::from_str(&mime) {
                resp.headers_mut().insert(header::CONTENT_TYPE, val);
            }
            resp
        }
        None => (
            StatusCode::NOT_FOUND,
            "Frontend assets not found (web/dist/index.html missing)",
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::ProfileRow;
    use crate::models::{AgentKind, AuthKind, ProfileRuntimeSettings, ProfileSummary, SecretPayload};
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream, UnixListener};

    async fn http_req_with_headers(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body_bytes.len()
        );
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
        }
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body_bytes);

        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();

        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status_line = head.lines().next().unwrap_or("");
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp_body.to_string())
    }

    async fn http_req(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        match token {
            Some(t) => {
                let auth_val = format!("Bearer {t}");
                http_req_with_headers(addr, method, path, &[("Authorization", &auth_val)], body).await
            }
            None => http_req_with_headers(addr, method, path, &[], body).await,
        }
    }

    // 035 S2 测试隔离：临时改写进程环境变量（每键静态互斥锁 + 守卫退出恢复旧值），
    // 同 keyring_store::test_support 的模式；并行测试互不干扰。socket 环境变量
    //（AGENT_PANEL_TMUX_SOCKET / AGENT_PANEL_AGY_TMUX_SOCKET）为进程全局态，
    // 与 agy_quota_daemon 单测共享 [`socket_env_test_lock`] 互斥。
    static AGY_MODELS_BIN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct ScopedEnv {
        _lock: std::sync::MutexGuard<'static, ()>,
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl Drop for ScopedEnv {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    fn scoped_env(
        lock: &'static std::sync::Mutex<()>,
        key: &'static str,
        value: &str,
    ) -> ScopedEnv {
        let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os(key);
        std::env::set_var(key, value);
        ScopedEnv {
            _lock: guard,
            key,
            prev,
        }
    }

    #[tokio::test]
    async fn api_end_to_end_profiles_backups_instances_and_auth() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"permissions":{"allow":["Read"]},"env":{"ANTHROPIC_API_KEY":"sk-ant-old-0001"}}"#,
        )
        .unwrap();

        // Mock herdr-core Unix socket server
        let sock_path = tmp.path().join("herdr.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = mock_cwd.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "server.status" => json!({ "version": "0.2.0", "live": 1 }),
                        "terminal.run" => json!({
                            "address": "t1",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        "terminal.list" => json!({
                            "terminals": [{
                                "address": "t1",
                                "name": "claude-work",
                                "labels": { "agent_panel.managed": "true", "agent_panel.agent": "claude" },
                                "argv": ["claude"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "turn": 1
                            }]
                        }),
                        "terminal.read" => json!({
                            "text": "Claude Code ready>",
                            "complete": true,
                            "how": "screen"
                        }),
                        "terminal.get" => json!({
                            "address": "t1",
                            "name": "claude-work",
                            "labels": {},
                            "argv": ["claude"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 1
                        }),
                        "terminal.send" => json!({ "status": "working", "turn": 2 }),
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.interrupt" => json!({ "outcome": "stopped", "key": "esc" }),
                        "terminal.kill" => json!({ "address": "t1", "state": "finished" }),
                        "terminal.rm" => json!({ "removed": "t1" }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Health exempt from token
        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        assert!(body.contains("\"herdrConnected\":true"));

        // 2. Protected route rejects missing token
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 401);

        // 3. Create profile & verify secret is masked (not leaked)
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Work Relay","apiKey":"sk-ant-secret-9999","baseUrl":"https://relay.test","model":"claude-sonnet-4"}"#),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!body.contains("sk-ant-secret-9999"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 4. Activate profile (backs up old config & merges new)
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["activated"], true);
        let backup_id = act["backupId"].as_str().unwrap().to_string();
        let settings_now = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
        assert!(settings_now.contains("sk-ant-secret-9999"));
        assert!(settings_now.contains("permissions"));

        // 5. Check profile
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains("\"ok\":true"));

        // 6. Launch instance & interact
        let launch_body = json!({
            "agent": "claude",
            "profileId": pid,
            "name": "Claude Work",
            "cwd": work_dir.display().to_string(),
            "initialPrompt": "hello"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/launch",
            Some("top-secret"),
            Some(&launch_body),
        )
        .await;
        assert_eq!(code, 201);
        assert!(body.contains("\"name\":\"claude-work\""));

        let (code, body) =
            http_req(addr, "GET", "/api/v1/instances/claude-work/screen", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        assert!(body.contains("Claude Code ready>"));

        let (code, _) = http_req(
            addr,
            "DELETE",
            "/api/v1/instances/claude-work?cleanupDir=true",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);

        // 7. Restore backup
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/system/backups/{backup_id}/restore"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let restored = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
        assert!(restored.contains("sk-ant-old-0001"));

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_ip_allowlist_blocks_non_whitelisted_clients() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            vec!["192.168.10.0/24".to_string()],
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 403);
        assert!(body.contains("Forbidden: IP 127.0.0.1 is not in allowed CIDR ranges"));

        let (code, body) = http_req(addr, "GET", "/", None, None).await;
        assert_eq!(code, 403);
        assert!(body.contains("Forbidden: IP 127.0.0.1 is not in allowed CIDR ranges"));
    }

    #[tokio::test]
    async fn api_oauth_routes_and_import_oauth_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. D-015：Antigravity 伪造 OAuth 导入已被拒绝（400 + 引导合规建号）
        let import_body = json!({
            "agent": "antigravity",
            "name": "Agy OAuth",
            "rawJson": r#"{"token":{"access_token":"ya29.test","refresh_token":"1//test","expiry":"2030-01-01T00:00:00Z"},"auth_method":"consumer"}"#
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            None,
            Some(&import_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("独立账号目录"));
        assert!(!body.contains("1//test"));

        // 1b. Antigravity 浏览器 OAuth start 同样被拒（400）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"antigravity"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("独立账号目录"));

        // 2. I-094 / D-017：Claude 浏览器 OAuth start 同样被拒（400 合规引导），
        // 面板零伪造 OAuth 会话；粘贴 OAuth JSON 走 import-oauth 同样 400。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"claude","name":"Claude OAuth"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("D-017 合规独立账号目录方案"));
        assert!(body.contains("新建独立账号"));

        let claude_import_body = json!({
            "agent": "claude",
            "name": "Claude OAuth",
            "rawJson": r#"{"claudeAiOauth":{"accessToken":"sk-ant-test-fixture","refreshToken":"rt-test","expiresAt":"2030-01-01T00:00:00Z"}}"#
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            None,
            Some(&claude_import_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("D-017 合规独立账号目录方案"));
        assert!(!body.contains("rt-test"));

        // 2b. 063 S1：codex / kimi / grok 的浏览器 OAuth start 全部 400
        //（零会话入库、零监听端口、零网络），文案含 D-017 引导锚点。
        for agent in ["codex", "kimi", "grok"] {
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/oauth/start",
                None,
                Some(&format!(r#"{{"agent":"{agent}"}}"#)),
            )
            .await;
            assert_eq!(code, 400, "oauth/start {agent} must be rejected: {body}");
            assert!(body.contains("D-017"), "{agent}: {body}");
            assert!(body.contains("面板不再代发 OAuth"), "{agent}: {body}");
        }

        // 2c. codex / kimi / grok 粘贴 OAuth JSON 同样 400，响应体零 rawJson 凭据回显。
        for agent in ["codex", "kimi", "grok"] {
            let raw_json = format!(
                r#"{{"access_token":"syn-{agent}-acc-token","refresh_token":"syn-{agent}-ref-token","id_token":"syn-{agent}-id-token"}}"#
            );
            let import_body = json!({
                "agent": agent,
                "name": "S1 拒止回归",
                "rawJson": raw_json,
            })
            .to_string();
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles/import-oauth",
                None,
                Some(&import_body),
            )
            .await;
            assert_eq!(code, 400, "import-oauth {agent} must be rejected: {body}");
            assert!(body.contains("D-017 零拷贝独立账号目录方案"), "{agent}: {body}");
            assert!(
                !body.contains(&format!("syn-{agent}")),
                "响应体零凭据回显红线: {body}"
            );
        }

        // 2d. 五家零拷贝平台的 import-live 全部 400（零快照拷贝入库，改走零拷贝向导）。
        for agent in ["antigravity", "claude", "codex", "kimi", "grok"] {
            let live_body = json!({
                "agent": agent,
                "name": "S1 快照拒止回归",
            })
            .to_string();
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles/import-live",
                None,
                Some(&live_body),
            )
            .await;
            assert_eq!(code, 400, "import-live {agent} must be rejected: {body}");
            assert!(body.contains("D-017 零拷贝账号目录方案"), "{agent}: {body}");
            assert!(body.contains("绑定宿主主号"), "{agent}: {body}");
        }

        // 3. Gemini start returns 400 with clear guidance
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/oauth/start",
            None,
            Some(r#"{"agent":"gemini"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("oauth_creds.json"));
    }

    #[tokio::test]
    async fn api_zero_copy_accounts_and_manifest_routes_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("ws-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state_for_check = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. POST /profiles/accounts：Claude isolated 零拷贝卡（骨架已确保 +
        // 响应带 accountDir/loginCommand/isHostDefault）
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let claude_dir = created["accountDir"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], false);
        assert_eq!(created["accountHome"], serde_json::Value::Null);
        assert!(created["loginCommand"]
            .as_str()
            .unwrap()
            .starts_with("CLAUDE_CONFIG_DIR="));
        assert!(std::path::Path::new(&claude_dir).is_dir(), "零拷贝骨架必须已确保");
        // S3 返工项 2：isolated 零拷贝卡 check 只读检查绑定目录（目录空 →
        // 「待原生 CLI 登录」引导，而非旧的「未配置」误报）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "check claude isolated failed: {body}");
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], false);
        assert!(check["message"]
            .as_str()
            .unwrap()
            .contains("待原生 CLI 登录"));
        // 零拷贝入库红线：库内 payload 仅存目录指针（无凭据文件字段）。
        let claude_row = state_for_check
            .db
            .get_profile(&claude_pid)
            .unwrap()
            .unwrap();
        let plain = String::from_utf8(claude_row.encrypted_payload.clone()).unwrap();
        let payload_val: serde_json::Value = state_for_check.crypto.decrypt_json(&plain).unwrap();
        assert!(payload_val["files"].as_object().unwrap().is_empty());
        assert_eq!(
            payload_val["extraEnv"]["PANEL_ACCOUNT_DIR"],
            claude_dir.as_str()
        );

        // S3 返工项 2：宿主默认哨兵卡 check 沿面板 user_home 只读检查宿主
        // 目录活凭据 —— 已登录报 valid（旧实现误报「未配置」）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude 主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude host_default failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_host_pid = created["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], true);
        let panel_home = state_for_check.config.user_home.clone();
        assert_eq!(
            created["accountDir"].as_str(),
            Some(panel_home.join(".claude").to_str().unwrap())
        );
        // 未登录：待登录引导。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_host_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], false);
        assert!(check["message"]
            .as_str()
            .unwrap()
            .contains("待原生 CLI 登录"));
        // 已登录：valid + accountDir 指向面板 user_home 宿主目录。
        fs::create_dir_all(panel_home.join(".claude")).unwrap();
        fs::write(
            panel_home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"tok","refreshToken":"rt"}}"#,
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_host_pid}/check"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["ok"], true);
        assert_eq!(check["status"], "valid");
        assert_eq!(
            check["details"]["accountDir"].as_str(),
            Some(panel_home.join(".claude").to_str().unwrap())
        );

        // 2. Kimi isolated 零拷贝卡
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("ws-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create kimi zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let kimi_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let kimi_dir = created["accountDir"].as_str().unwrap().to_string();
        assert!(created["loginCommand"]
            .as_str()
            .unwrap()
            .starts_with("KIMI_CODE_HOME="));

        // 3. activate Claude 零拷贝卡：写 <data>/accounts/claude-default-dir 指针
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate claude zero-copy failed: {body}");
        let act: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(act["activated"], true);
        assert_eq!(act["defaultDir"].as_str(), Some(claude_dir.as_str()));
        let claude_pointer = data.join("accounts").join("claude-default-dir");
        assert_eq!(
            fs::read_to_string(&claude_pointer).unwrap().trim(),
            claude_dir,
            "激活零拷贝卡必须原子写默认指针"
        );

        // 4. activate Kimi 零拷贝卡：同样写指针
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{kimi_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let kimi_pointer = data.join("accounts").join("kimi-default-dir");
        assert_eq!(fs::read_to_string(&kimi_pointer).unwrap().trim(), kimi_dir);

        // 5. 切回 Claude api_key 卡：先清除 claude 残留指针（防旧 OAuth 指针
        // 劫持第三方 API 默认卡）
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude Key","apiKey":"sk-ant-test-fixture"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude api_key failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let key_pid = created["id"].as_str().unwrap().to_string();
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{key_pid}/activate"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(
            !claude_pointer.exists(),
            "切回 api_key 卡必须清除残留零拷贝指针"
        );
        assert!(kimi_pointer.exists(), "其他平台指针不受影响");

        // 6. 删除 Kimi 零拷贝副号卡：安全清理专属副号目录 + 指向它的指针
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{kimi_pid}"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete kimi zero-copy failed: {body}");
        assert!(!std::path::Path::new(&kimi_dir).exists(), "副号目录必须已删除");
        assert!(!kimi_pointer.exists(), "指向被删目录的指针必须已清除");

        // 7. GET /system/account-manifests：五家清单 + 文件路径
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "list manifests failed: {body}");
        let manifests: serde_json::Value = serde_json::from_str(&body).unwrap();
        let list = manifests["manifests"].as_array().unwrap();
        assert_eq!(list.len(), 5);
        assert!(manifests["files"]["claude"].as_str().is_some());
        let mut claude_manifest = list
            .iter()
            .find(|m| m["agent"] == "claude")
            .unwrap()
            .clone();
        assert_eq!(claude_manifest["envVar"], "CLAUDE_CONFIG_DIR");

        // 8. PUT /system/account-manifests/claude：热更落盘即刻生效
        claude_manifest["shared"]
            .as_array_mut()
            .unwrap()
            .push(json!("custom-hot-dir"));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/system/account-manifests/claude",
            Some("ws-secret"),
            Some(&claude_manifest.to_string()),
        )
        .await;
        assert_eq!(code, 200, "update manifest failed: {body}");
        let manifest_path = data
            .join("account-manifests")
            .join("claude.json");
        let disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(disk["shared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "custom-hot-dir"));
        // 再次读取回热更后的清单。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(body.contains("custom-hot-dir"));
    }

    // 061 S2 / I-098：R1 对抗路径 API 级回归。骨架软链算法支持后缀 `*` 通配符，
    // 故热更清单绝不允许通配符命中核心鉴权项（`.credentials.json` 等）。本测试
    // 走真实 HTTP 栈实测：通配符 shared 模式 PUT 一律 400 且绝不落盘；随后建
    // isolated 副号证明宿主 `.credentials.json` 绝不被软链共享；合法通配符正例
    // （conversation_summaries.db*）保持 200 正常落盘。全程临时 HOME/data_dir/
    // 监听端口，零触碰现网 socket 与真实账号。
    #[tokio::test]
    async fn api_account_manifest_rejects_wildcard_core_auth_sharing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        // 临时宿主 $HOME/.claude：合成凭据 + 普通文件（绝无真实凭据）。
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"synthetic":true}"#,
        )
        .unwrap();
        fs::write(home.join(".claude").join("notes.txt"), "synthetic notes").unwrap();

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("api-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let manifest_path = data.join("account-manifests").join("claude.json");

        // 1. GET 当前 claude 清单：内置默认（未落盘），isolated 含 .credentials.json。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/account-manifests",
            Some("api-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "list manifests failed: {body}");
        let manifests: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_manifest = manifests["manifests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["agent"] == "claude")
            .unwrap()
            .clone();
        assert!(!manifest_path.exists(), "GET 不得把内置清单落盘");
        assert!(claude_manifest["isolated"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == ".credentials.json"));

        // 2. 对抗 PUT：isolated 移除 .credentials.json、shared 依次追加通配符，
        //    全部 400，且磁盘清单始终不存在（拒绝即零落盘、零篡改）。
        let builtin_shared = claude_manifest["shared"].as_array().unwrap().clone();
        for pattern in ["*", ".credentials*", "auth*", ".claude*"] {
            let mut hostile = claude_manifest.clone();
            hostile["isolated"]
                .as_array_mut()
                .unwrap()
                .retain(|v| v != ".credentials.json");
            let mut shared = builtin_shared.clone();
            shared.push(json!(pattern));
            hostile["shared"] = json!(shared);
            let (code, body) = http_req(
                addr,
                "PUT",
                "/api/v1/system/account-manifests/claude",
                Some("api-secret"),
                Some(&hostile.to_string()),
            )
            .await;
            assert_eq!(code, 400, "wildcard {pattern} must be rejected: {body}");
            assert!(
                !manifest_path.exists(),
                "拒绝后磁盘清单不得被写入（pattern={pattern}）"
            );
        }

        // 3. 建 isolated 副号：201；宿主 .credentials.json 绝不软链进副号目录
        //    （既不是软链也不存在，绝不共享宿主凭据）。对照项 notes.txt 正常自动
        //    共享软链，证明骨架确实扫描过宿主目录（防「骨架未跑 → 凭据恰好不在」
        //    的假阳性）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("api-secret"),
            Some(r#"{"agent":"claude","name":"Claude 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated claude account failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let account_dir = std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        assert!(account_dir.is_dir(), "零拷贝骨架必须已确保");
        let cred_link = account_dir.join(".credentials.json");
        let cred_meta = fs::symlink_metadata(&cred_link).ok();
        assert!(
            cred_meta.is_none(),
            "副号目录绝不允许出现宿主 .credentials.json（软链或复制）：{cred_meta:?}"
        );
        let notes_meta = fs::symlink_metadata(account_dir.join("notes.txt")).ok();
        assert!(
            notes_meta
                .as_ref()
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false),
            "notes.txt 应被自动共享软链（对照项）：{notes_meta:?}"
        );

        // 4. 正向对照：合法通配符 conversation_summaries.db* 追加进 shared，
        //    PUT 200 且成功原子落盘。
        let mut legal = claude_manifest.clone();
        legal["shared"]
            .as_array_mut()
            .unwrap()
            .push(json!("conversation_summaries.db*"));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/system/account-manifests/claude",
            Some("api-secret"),
            Some(&legal.to_string()),
        )
        .await;
        assert_eq!(code, 200, "legal wildcard update failed: {body}");
        assert!(manifest_path.is_file(), "合法清单必须落盘");
        let disk: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        assert!(disk["shared"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "conversation_summaries.db*"));
    }

    #[tokio::test]
    async fn api_quota_and_ws_routes_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("ws-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Create an API-key Claude profile
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("ws-secret"),
            Some(r#"{"agent":"claude","name":"Claude Key","apiKey":"sk-ant-test-fixture"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 2. POST /api/v1/profiles/{id}/quota returns supported: false cleanly
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/quota"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["quota"]["supported"], false);
        assert_eq!(updated["quota"]["planTier"], "API 预设");

        // 3. POST /api/v1/profiles/refresh-quotas with empty body works
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0]["quota"]["supported"], false);

        // 4. POST /api/v1/profiles/{id}/refresh-token：I-094 合规拒止（面板零
        // 代发刷新；API 卡无 RT 可刷，同样回 400 明确引导原版 CLI 自管续期）
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/refresh-token"),
            Some("ws-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("claude CLI"));
        assert!(body.contains("不再代发刷新请求"));

        // 5. WS route requires token and accepts ?token=... query parameter
        let (code, _) = http_req(addr, "GET", "/api/v1/instances/t1/ws", None, None).await;
        assert_eq!(code, 401);

        let (code, _) = http_req(
            addr,
            "GET",
            "/api/v1/instances/t1/ws?token=ws-secret&cols=100&rows=30",
            None,
            None,
        )
        .await;
        // Auth passes; WebSocketUpgrade returns 400/426 because plain http_req lacks Upgrade: websocket headers (not 401 or 404).
        assert!(code != 401 && code != 404, "unexpected status code for WS route: {code}");
    }

    #[tokio::test]
    async fn api_provider_options_roundtrip_and_test_endpoint_with_mock_server() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        // Start a local mock upstream LLM API server
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let mock_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = mock_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let req_lower = req_str.to_ascii_lowercase();
                    let first_line = req_str.lines().next().unwrap_or("");

                    let (status_line, body) = if !first_line.starts_with("GET ") {
                        ("405 Method Not Allowed", json!({"error": "only GET allowed"}).to_string())
                    } else if req_lower.contains("x-api-key: sk-secret-profile-777")
                        || req_lower.contains("authorization: bearer sk-secret-profile-777")
                        || req_lower.contains("authorization: bearer sk-direct-ok")
                        || req_lower.contains("x-goog-api-key: aiza-gemini-ok")
                    {
                        if first_line.contains("/v1beta/models") {
                            (
                                "200 OK",
                                json!({
                                    "models": [
                                        { "name": "models/gemini-2.5-pro" },
                                        { "name": "models/gemini-2.5-flash" }
                                    ]
                                })
                                .to_string(),
                            )
                        } else {
                            (
                                "200 OK",
                                json!({
                                    "data": [
                                        { "id": "claude-sonnet-4" },
                                        { "id": "claude-opus-4" }
                                    ]
                                })
                                .to_string(),
                            )
                        }
                    } else if first_line.contains("/404-endpoint") {
                        ("404 Not Found", json!({"error": "not found"}).to_string())
                    } else {
                        ("401 Unauthorized", json!({"error": "invalid key"}).to_string())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("panel-tok".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let mock_base = format!("http://{mock_addr}");

        // 1. Create profile with providerOptions (and verify sensitive option key is stripped)
        let create_body = json!({
            "agent": "claude",
            "name": "DeepSeek Anthropic",
            "apiKey": "sk-secret-profile-777",
            "baseUrl": mock_base,
            "model": "deepseek-chat",
            "providerOptions": {
                "presetId": "deepseek-anthropic",
                "claudeAuthMode": "auth_token",
                "claudeHaikuModel": "deepseek-chat",
                "badSecret": "must-not-save"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("panel-tok"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201);
        assert!(!body.contains("sk-secret-profile-777"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // 2. GET /profiles/{id} returns providerOptions without sensitive keys
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["providerOptions"]["presetId"], "deepseek-anthropic");
        assert_eq!(detail["providerOptions"]["claudeAuthMode"], "auth_token");
        assert!(detail["providerOptions"].get("badSecret").is_none());

        // 3. PUT /profiles/{id} updates providerOptions
        let update_body = json!({
            "providerOptions": {
                "presetId": "deepseek-anthropic",
                "claudeAuthMode": "auth_token",
                "claudeTimeoutMs": "600000"
            }
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            Some(&update_body),
        )
        .await;
        assert_eq!(code, 200);
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("panel-tok"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let detail_after: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail_after["providerOptions"]["claudeTimeoutMs"], "600000");
        assert!(detail_after["providerOptions"]
            .get("claudeHaikuModel")
            .is_none());

        // 4. POST /profiles/test-endpoint with direct apiKey returns 200 & model list
        let probe_ok = json!({
            "agent": "codex",
            "baseUrl": mock_base,
            "apiKey": "sk-direct-ok"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_ok),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-direct-ok"));
        let res_ok: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_ok["ok"], true);
        assert_eq!(res_ok["statusCode"], 200);
        assert_eq!(res_ok["modelsSample"][0], "claude-sonnet-4");

        // 5. POST /profiles/test-endpoint with Gemini uses x-goog-api-key header (not URL query)
        let probe_gem = json!({
            "agent": "gemini",
            "baseUrl": mock_base,
            "apiKey": "aiza-gemini-ok"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_gem),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("aiza-gemini-ok"));
        let res_gem: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_gem["ok"], true);
        assert!(res_gem["endpointUrl"].as_str().unwrap().ends_with("/v1beta/models"));
        assert_eq!(res_gem["modelsSample"][0], "models/gemini-2.5-pro");

        // 6. POST /profiles/test-endpoint with wrong key gets 401 friendly failure
        let probe_401 = json!({
            "agent": "codex",
            "baseUrl": mock_base,
            "apiKey": "sk-wrong-key"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_401),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-wrong-key"));
        let res_401: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_401["ok"], false);
        assert_eq!(res_401["statusCode"], 401);
        assert!(res_401["message"].as_str().unwrap().contains("401/403"));

        // 7. POST /profiles/test-endpoint using profileId decrypts stored key & never leaks plaintext
        let probe_pid = json!({
            "agent": "claude",
            "profileId": pid
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_pid),
        )
        .await;
        assert_eq!(code, 200);
        assert!(!body.contains("sk-secret-profile-777"));
        let res_pid: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res_pid["ok"], true);
        assert_eq!(res_pid["statusCode"], 200);
        assert_eq!(res_pid["modelsSample"][0], "claude-sonnet-4");

        // 8. Invalid scheme rejected with 400
        let probe_bad_url = json!({
            "agent": "codex",
            "baseUrl": "ftp://invalid.local"
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/test-endpoint",
            Some("panel-tok"),
            Some(&probe_bad_url),
        )
        .await;
        assert_eq!(code, 400);

        mock_task.abort();
    }

    #[test]
    fn constant_time_eq_handles_boundaries() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"ap_abc123", b"ap_abc123"));
        assert!(!constant_time_eq(b"ap_abc123", b"ap_abc124"));
        assert!(!constant_time_eq(b"ap_abc123", b"bp_abc123"));
        assert!(!constant_time_eq(b"ap_abc123", b"ap_abc12"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(!constant_time_eq(b"a", b""));
        assert!(constant_time_eq(&[0u8, 255, 128], &[0u8, 255, 128]));
        assert!(!constant_time_eq(&[0u8, 255, 128], &[0u8, 254, 128]));
    }

    #[tokio::test]
    async fn api_default_no_auth_and_explicit_token_auth_work() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let token = "ap_explicit_test_token_12345".to_string();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some(token.clone()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();

        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. /api/v1/health is exempt from auth and reports authEnabled: true when --token is set
        let (code, body) = http_req(addr, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        let health: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["status"], "ok");
        assert_eq!(health["authEnabled"], true);

        // 2. /api/v1/profiles rejects missing or invalid token
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 401);
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", Some("ap_wrong"), None).await;
        assert_eq!(code, 401);

        // 3. Authorization: Bearer <token> succeeds
        let (code, _) = http_req(addr, "GET", "/api/v1/profiles", Some(&token), None).await;
        assert_eq!(code, 200);

        // 4. X-Panel-Token: <token> succeeds
        let (code, _) = http_req_with_headers(
            addr,
            "GET",
            "/api/v1/profiles",
            &[("X-Panel-Token", &token)],
            None,
        )
        .await;
        assert_eq!(code, 200);

        // 5. /ws rejects missing ?token= and accepts valid ?token=
        let (code, _) = http_req(addr, "GET", "/api/v1/instances/t1/ws", None, None).await;
        assert_eq!(code, 401);
        let (code, _) = http_req(
            addr,
            "GET",
            &format!("/api/v1/instances/t1/ws?token={token}"),
            None,
            None,
        )
        .await;
        assert!(code != 401 && code != 404, "unexpected status for WS route: {code}");

        // 6. Default mode (no --token) reports authEnabled: false and allows unauthenticated LAN access
        let default_cfg = AppConfig::resolve(
            Some(tmp.path().join("data-noauth")),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        assert!(default_cfg.token.is_none());
        default_cfg.ensure_dirs().unwrap();
        let crypto2 = CryptoService::load_or_create(&default_cfg.data_dir).unwrap();
        let db2 = Db::open(&default_cfg.db_path()).unwrap();
        let herdr2 = HerdrClient::with_socket(home, tmp.path().join("missing2.sock"));
        let oauth2 = OAuthManager::new(db2.clone(), crypto2.clone());
        let state2 = AppState {
            config: default_cfg,
            db: db2,
            crypto: crypto2,
            herdr: herdr2,
            oauth: oauth2,
        };
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener2,
                build_router(state2).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let (code, body) = http_req(addr2, "GET", "/api/v1/health", None, None).await;
        assert_eq!(code, 200);
        let health2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health2["authEnabled"], false);
        let (code, _) = http_req(addr2, "GET", "/api/v1/profiles", None, None).await;
        assert_eq!(code, 200);
    }

    #[tokio::test]
    async fn api_sessions_resume_and_switch_profile_work() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();

        // Populate Claude session + projects + pid session file
        let claude_proj = home.join(".claude/projects/-tmp-proj");
        fs::create_dir_all(&claude_proj).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::write(
            claude_proj.join("ses-claude-1.jsonl"),
            format!(
                "{{\"sessionId\":\"ses-claude-1\",\"cwd\":\"{}\",\"type\":\"user\",\"message\":{{\"content\":\"Refactor auth\"}}}}\n{{\"sessionId\":\"ses-claude-1\",\"type\":\"ai-title\",\"aiTitle\":\"Auth Refactor\"}}\n",
                work_dir.display()
            ),
        )
        .unwrap();
        fs::write(
            home.join(".claude/sessions/31337.json"),
            r#"{"pid":31337,"sessionId":"ses-claude-1"}"#,
        )
        .unwrap();

        // Populate Codex session
        let codex_day = home.join(".codex/sessions/2026/11/24");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-11-24-ses-codex-1.jsonl"),
            format!(
                "{{\"timestamp\":\"2026-11-24T08:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"ses-codex-1\",\"cwd\":\"{}\"}}}}\n{{\"timestamp\":\"2026-11-24T08:00:01Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"user_message\",\"message\":\"Fix tests\"}}}}\n",
                work_dir.display()
            ),
        )
        .unwrap();

        // Track herdr RPC calls
        let recorded_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let t42_interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls_ref = recorded_calls.clone();
        let t42_interrupted_srv = t42_interrupted.clone();
        let sock_path = tmp.path().join("herdr-sessions.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut next_addr = 10u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let t42_flag = t42_interrupted_srv.clone();
                let cwd_clone = mock_cwd.clone();
                next_addr += 1;
                let addr_str = format!("t{next_addr}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req["params"].clone();
                    calls.lock().unwrap().push((method.clone(), params.clone()));

                    let result = match method.as_str() {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t2",
                                    "name": "live-claude",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "claude",
                                        "herdr.space": "work-space",
                                        "ovis.workspace": "ws-bare"
                                    },
                                    "argv": ["claude"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 1,
                                    "foreground": { "pid": 31337, "argv": ["claude"] }
                                },
                                {
                                    "address": "t42",
                                    "name": null,
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 2
                                }
                            ]
                        }),
                        "terminal.get" => {
                            let target = params["terminal"].as_str().unwrap_or("");
                            if target == "unknown-term" {
                                json!({
                                    "address": "t99",
                                    "name": "unknown-term",
                                    "labels": {},
                                    "argv": ["claude"],
                                    "cwd": "/tmp/nonexistent-cwd-xyz",
                                    "state": "live",
                                    "status": { "state": "idle" }
                                })
                            } else if target == "t42" {
                                let fg = if t42_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                    json!({ "pid": 420000, "argv": ["/bin/bash"] })
                                } else {
                                    json!({ "pid": 424242, "argv": ["agy", "--conversation", "ses-agy-1"] })
                                };
                                json!({
                                    "address": "t42",
                                    "name": null,
                                    "labels": {
                                        "herdr.space": "ovis-ws",
                                        "ovis.workspace": "main-ws",
                                        "ovis.tab": "tab-1"
                                    },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": fg
                                })
                            } else {
                                json!({
                                    "address": "t2",
                                    "name": "live-claude",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "claude",
                                        "agent_panel.profile_id": "p-old",
                                        "herdr.space": "work-space",
                                        "ovis.workspace": "ws-bare"
                                    },
                                    "argv": ["claude"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 31337, "argv": ["claude"] }
                                })
                            }
                        }
                        "terminal.run" => json!({
                            "address": addr_str,
                            "name": params["name"],
                            "labels": params["labels"],
                            "argv": params["argv"],
                            "cwd": params["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        "terminal.interrupt" => {
                            if params["terminal"].as_str() == Some("t42") {
                                t42_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                            json!({ "outcome": "stopped", "key": "esc" })
                        }
                        "terminal.keys" => json!({ "status": "idle", "turn": 2 }),
                        "terminal.send" => json!({ "status": "working", "turn": 1 }),
                        "terminal.kill" => {
                            json!({ "address": params["terminal"], "state": "finished" })
                        }
                        "terminal.rm" => json!({ "removed": params["terminal"] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create two Claude profiles
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"Claude A","apiKey":"sk-ant-a-1111"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let pid_a = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            None,
            Some(r#"{"agent":"claude","name":"Claude B","apiKey":"sk-ant-b-2222"}"#),
        )
        .await;
        assert_eq!(code, 201);
        let pid_b = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. GET /api/v1/sessions annotates running live instance for Claude session
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?limit=20", None, None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 2);
        let cl_item = list.iter().find(|s| s["agent"] == "claude").unwrap();
        assert_eq!(cl_item["sessionId"], "ses-claude-1");
        assert_eq!(cl_item["title"], "Auth Refactor");
        assert_eq!(cl_item["runningInstanceName"], "live-claude");
        assert_eq!(cl_item["runningInstanceAddress"], "t2");

        // Filter by agent
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?agent=codex", None, None).await;
        assert_eq!(code, 200);
        let codex_list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(codex_list.len(), 1);
        assert_eq!(codex_list[0]["sessionId"], "ses-codex-1");

        // Invalid agent -> 400
        let (code, _) = http_req(addr, "GET", "/api/v1/sessions?agent=notanagent", None, None).await;
        assert_eq!(code, 400);

        // 2a. POST /api/v1/instances/resume blocks already-running session with 409 Conflict
        let conflict_resume_body = json!({
            "agent": "claude",
            "sessionId": "ses-claude-1",
            "profileId": pid_a,
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "initialPrompt": "continue"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&conflict_resume_body),
        )
        .await;
        assert_eq!(code, 409, "expected 409 conflict for running session: {body}");
        assert!(body.contains("live-claude"));

        // 2b. POST /api/v1/instances/resume succeeds for a non-running session
        let resume_body = json!({
            "agent": "claude",
            "sessionId": "ses-claude-2",
            "profileId": pid_a,
            "cwd": work_dir.display().to_string(),
            "fullAccess": true,
            "initialPrompt": "continue"
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_body),
        )
        .await;
        assert_eq!(code, 201, "resume failed: {body}");
        let resumed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(resumed["name"], "claude-r-ses-clau");
        assert_eq!(resumed["sessionId"], "ses-claude-2");
        assert_eq!(resumed["profileId"], pid_a);
        assert_eq!(resumed["labels"]["agent_panel.session_id"], "ses-claude-2");

        // Verify GET /api/v1/instances enriches minimal terminal.list entries (e.g. Ovis t42)
        let (code, body) = http_req(addr, "GET", "/api/v1/instances", None, None).await;
        assert_eq!(code, 200);
        let instances: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let t42_view = instances.iter().find(|i| i["address"] == "t42").unwrap();
        assert_eq!(t42_view["agent"], "antigravity");
        assert_eq!(t42_view["sessionId"], "ses-agy-1");
        assert_eq!(t42_view["labels"]["ovis.workspace"], "main-ws");

        // Verify shallow isolation, reusable bash shell wrapper, and run-session.sh
        let resume_script = cfg
            .instances_dir()
            .join("claude-r-ses-clau")
            .join("run-session.sh");
        {
            let calls = recorded_calls.lock().unwrap();
            let (_, run_params) = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "terminal.run")
                .unwrap();
            let expected_cmd = format!(
                "bash '{}'; exec /bin/bash",
                resume_script.display()
            );
            assert_eq!(
                run_params["argv"],
                json!(["/bin/bash", "-c", expected_cmd])
            );
            assert_eq!(run_params["env"]["CLAUDE_CODE_DISABLE_AGENT_VIEW"], "1");
            assert_eq!(run_params["env"]["ANTHROPIC_API_KEY"], "sk-ant-a-1111");
        }
        let resume_script_body = fs::read_to_string(&resume_script).unwrap();
        assert!(resume_script_body.contains("exec 'claude' '--dangerously-skip-permissions' '--resume' 'ses-claude-2'"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&resume_script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            let inst_dir = cfg.instances_dir().join("claude-r-ses-clau");
            assert!(fs::symlink_metadata(inst_dir.join("projects"))
                .unwrap()
                .file_type()
                .is_symlink());
        }

        // Unsupported agent resume returns 400
        let bad_resume = json!({
            "agent": "gemini",
            "sessionId": "g-1",
            "profileId": pid_a,
            "cwd": work_dir.display().to_string()
        })
        .to_string();
        let (code, _) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&bad_resume),
        )
        .await;
        assert_eq!(code, 400);

        // 3a. Switch bare non-shell terminal (live-claude) -> reusedShell == false, labels inherited, bash wrapper
        let switch_body = json!({
            "profileId": pid_b,
            "fullAccess": false
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/live-claude/switch-profile",
            None,
            Some(&switch_body),
        )
        .await;
        assert_eq!(code, 200, "switch-profile failed: {body}");
        let switched: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(switched["name"], "live-claude");
        assert_eq!(switched["profileId"], pid_b);
        assert_eq!(switched["profileName"], "Claude B");
        assert_eq!(switched["sessionId"], "ses-claude-1");
        assert_eq!(switched["reusedShell"], false);
        assert_eq!(switched["labels"]["herdr.space"], "work-space");
        assert_eq!(switched["labels"]["ovis.workspace"], "ws-bare");

        let bare_script = cfg
            .instances_dir()
            .join("live-claude")
            .join("run-session.sh");
        {
            let calls = recorded_calls.lock().unwrap();
            assert!(calls.iter().any(|(m, p)| m == "terminal.kill" && p["terminal"] == "live-claude"));
            assert!(calls.iter().any(|(m, p)| m == "terminal.rm" && p["terminal"] == "live-claude"));
            let (_, run_params) = calls
                .iter()
                .rev()
                .find(|(m, _)| m == "terminal.run")
                .unwrap();
            let expected_cmd = format!(
                "bash '{}'; exec /bin/bash",
                bare_script.display()
            );
            assert_eq!(
                run_params["argv"],
                json!(["/bin/bash", "-c", expected_cmd])
            );
            assert_eq!(run_params["env"]["ANTHROPIC_API_KEY"], "sk-ant-b-2222");
            assert_eq!(run_params["labels"]["agent_panel.profile_id"], pid_b);
            assert_eq!(run_params["labels"]["agent_panel.session_id"], "ses-claude-1");
            assert_eq!(run_params["labels"]["herdr.space"], "work-space");
            assert_eq!(run_params["labels"]["ovis.workspace"], "ws-bare");
        }

        // 3b. Switch Ovis /bin/bash shell (t42 running agy) -> reusedShell == true, no kill/rm, run-session.sh sent in-place
        // D-015：Antigravity 卡改由零拷贝账号流程直插（import-oauth 已拒 antigravity），
        // 主号哨兵绑定宿主 HOME。
        let agy_switch_payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };
        let mut agy_switch_row = s2_legacy_row(
            "agy-switch",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &agy_switch_payload,
            &state.crypto,
        );
        agy_switch_row.summary.name = "Agy Switch".to_string();
        state.db.insert_profile(&agy_switch_row).unwrap();
        let pid_agy = agy_switch_row.summary.id.clone();

        let switch_agy_body = json!({
            "profileId": pid_agy,
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t42/switch-profile",
            None,
            Some(&switch_agy_body),
        )
        .await;
        assert_eq!(code, 200, "switch-profile t42 failed: {body}");
        let switched_t42: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(switched_t42["address"], "t42");
        assert_eq!(switched_t42["agent"], "antigravity");
        assert_eq!(switched_t42["profileId"], pid_agy);
        assert_eq!(switched_t42["profileName"], "Agy Switch");
        assert_eq!(switched_t42["sessionId"], "ses-agy-1");
        assert_eq!(switched_t42["reusedShell"], true);
        assert_eq!(switched_t42["managedByPanel"], true);
        assert_eq!(switched_t42["labels"]["herdr.space"], "ovis-ws");
        assert_eq!(switched_t42["labels"]["ovis.workspace"], "main-ws");

        let t42_script = cfg
            .instances_dir()
            .join("antigravity-s-t42-ses-agy")
            .join("run-session.sh");
        {
            let calls = recorded_calls.lock().unwrap();
            assert!(!calls.iter().any(|(m, p)| m == "terminal.kill" && p["terminal"] == "t42"));
            assert!(!calls.iter().any(|(m, p)| m == "terminal.rm" && p["terminal"] == "t42"));
            assert!(calls.iter().any(|(m, p)| m == "terminal.interrupt" && p["terminal"] == "t42"));
            // I-059：原壳换号不再发 ctrl+u，改为 PTY 复位前缀（wrap_shell_reset_command）
            assert!(!calls.iter().any(|(m, p)| m == "terminal.keys" && p["terminal"] == "t42" && p["keys"] == json!(["ctrl+u"])));
            let expected_send = crate::api::instances::wrap_shell_reset_command(&format!(" bash '{}'", t42_script.display()));
            assert!(calls.iter().any(|(m, p)| m == "terminal.send" && p["terminal"] == "t42" && p["text"] == expected_send));
            assert!(calls.iter().any(|(m, p)| {
                m == "terminal.label"
                    && p["terminal"] == "t42"
                    && p["labels"]["agent_panel.profile_name"] == "Agy Switch"
                    && p["labels"]["agent_panel.session_id"] == "ses-agy-1"
            }));
        }
        let t42_script_body = fs::read_to_string(&t42_script).unwrap();
        // D-015：主号切换保留真实宿主 HOME + AGY_SHIM_BYPASS，不再有隔离目录
        // DBUS/GEMINI_CLI_HOME 条目。
        assert!(t42_script_body.contains("export AGY_SHIM_BYPASS='1'"));
        assert!(t42_script_body.contains(&format!("export HOME='{}'", home.display())));
        assert!(!t42_script_body.contains("export DBUS_SESSION_BUS_ADDRESS="));
        assert!(!t42_script_body.contains("export GEMINI_CLI_HOME="));
        assert!(t42_script_body.contains("exec 'agy' '--dangerously-skip-permissions' '--conversation' 'ses-agy-1'"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&t42_script).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 4. switch-profile returns 400 with clear Chinese message when session_id cannot be auto-detected
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/unknown-term/switch-profile",
            None,
            Some(&switch_body),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("未能自动识别"));

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_live_instance_returns_friendly_409_warning() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let sock_path = tmp.path().join("herdr-live-del.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {
                            "code": -32000,
                            "message": "t47 is still running (kill it first: hc kill t47)",
                            "data": { "kind": "live" }
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t47", None, None).await;
        assert_eq!(code, 409, "expected 409 Conflict, got {code}: {body}");
        assert!(body.contains("请先点击「终止」停止进程后再清理移除"));

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_instance_cleans_isolated_dir_by_default_without_touching_symlink_targets() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let host_conv_dir = home.join(".gemini/antigravity-cli/conversations");
        fs::create_dir_all(&host_conv_dir).unwrap();
        let host_session_file = host_conv_dir.join("1f64de13.db");
        fs::write(&host_session_file, b"host-session-data").unwrap();

        let sock_path = tmp.path().join("herdr-del-clean.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "removed": true }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();

        // Instance 1: default DELETE should remove isolated dir but preserve symlink target
        let inst1_dir = cfg.instances_dir().join("antigravity-r-1f64de13");
        let inst1_app = inst1_dir.join(".gemini/antigravity-cli");
        fs::create_dir_all(&inst1_app).unwrap();
        fs::write(inst1_app.join("antigravity-oauth-token"), b"isolated-secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&host_conv_dir, inst1_app.join("conversations")).unwrap();

        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "antigravity-r-1f64de13".into(),
            herdr_address: Some("t47".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p1".into(),
            profile_name: "acct2".into(),
            cwd: home.display().to_string(),
            profile_dir: inst1_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:00:00Z".into(),
        })
        .unwrap();

        // Instance 2: explicit cleanup_dir=false should keep isolated dir
        let inst2_dir = cfg.instances_dir().join("antigravity-r-keepdir");
        fs::create_dir_all(&inst2_dir).unwrap();
        fs::write(inst2_dir.join("marker.txt"), b"keep").unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "antigravity-r-keepdir".into(),
            herdr_address: Some("t48".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p1".into(),
            profile_name: "acct2".into(),
            cwd: home.display().to_string(),
            profile_dir: inst2_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:00:00Z".into(),
        })
        .unwrap();

        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t47", None, None).await;
        assert_eq!(code, 200, "expected 200 OK, got {code}: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["deleted"], json!(true));
        assert_eq!(parsed["cleanedDir"], json!(true));
        assert!(!inst1_dir.exists(), "isolated dir should be removed by default");
        assert!(
            host_session_file.exists(),
            "host symlink target must never be deleted"
        );
        assert_eq!(fs::read(&host_session_file).unwrap(), b"host-session-data");

        let (code2, body2) = http_req(
            addr,
            "DELETE",
            "/api/v1/instances/t48?cleanup_dir=false",
            None,
            None,
        )
        .await;
        assert_eq!(code2, 200, "expected 200 OK, got {code2}: {body2}");
        let parsed2: serde_json::Value = serde_json::from_str(&body2).unwrap();
        assert_eq!(parsed2["cleanedDir"], json!(false));
        assert!(inst2_dir.exists(), "cleanup_dir=false must preserve dir");

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_live_truth_ignores_stale_idle_shell_and_blocks_cross_terminal_conflict() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(&work_dir).unwrap();

        // Seed a real Antigravity conversation summary in home so /api/v1/sessions discovers it
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::write(
            agy_dir.join("conversations/1f64de13-c439-4620-a407-3a35c79db806.db"),
            b"sqlite-placeholder",
        )
        .unwrap();
        let summaries_db = agy_dir.join("conversation_summaries.db");
        {
            let conn = rusqlite::Connection::open(&summaries_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    step_count INTEGER,
                    last_modified_time TEXT,
                    workspace_uris TEXT
                );",
            )
            .unwrap();
            let uri = format!("[\"file://{}\"]", work_dir.display());
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    "1f64de13-c439-4620-a407-3a35c79db806",
                    "Real Active Session",
                    "preview",
                    42i64,
                    "2026-11-25 01:20:00+00:00",
                    uri
                ],
            )
            .unwrap();
        }

        let sock_path = tmp.path().join("herdr-truth.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let cwd_str = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = cwd_str.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let params = &req["params"];
                    let result = match method {
                        "terminal.list" => json!({
                            "terminals": [
                                // Stale post-reboot idle shell t42 listed BEFORE t4g and WITH labels (tests enrich_live_terminals fix!)
                                {
                                    "address": "t42",
                                    "name": null,
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "antigravity",
                                        "agent_panel.profile_name": "Stale Account",
                                        "agent_panel.session_id": "1f64de13-c439-4620-a407-3a35c79db806"
                                    },
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "turn": 10
                                },
                                // Real Ovis-revived terminal t4g listed AFTER t42
                                {
                                    "address": "t4g",
                                    "name": null,
                                    "labels": {
                                        "ovis.workspace": "agent_panel"
                                    },
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "working" },
                                    "turn": 3
                                },
                                // Another live agy terminal t4x running a different session
                                {
                                    "address": "t4x",
                                    "name": null,
                                    "labels": {},
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "idle" },
                                    "turn": 1
                                }
                            ]
                        }),
                        "terminal.get" => match params["terminal"].as_str().unwrap_or("") {
                            "t42" => json!({
                                "address": "t42",
                                "name": null,
                                "labels": {
                                    "agent_panel.managed": "true",
                                    "agent_panel.agent": "antigravity",
                                    "agent_panel.profile_name": "Stale Account",
                                    "agent_panel.session_id": "1f64de13-c439-4620-a407-3a35c79db806"
                                },
                                "argv": ["/bin/bash"],
                                "pid": 1001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "foreground": { "pid": 1001, "argv": ["/bin/bash"] }
                            }),
                            "t4g" => json!({
                                "address": "t4g",
                                "name": null,
                                "labels": {
                                    "ovis.workspace": "agent_panel"
                                },
                                "argv": ["/bin/bash"],
                                "pid": 2001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "app": "antigravity", "state": "working" },
                                "foreground": {
                                    "pid": 2002,
                                    "argv": ["agy", "--conversation", "1f64de13-c439-4620-a407-3a35c79db806"]
                                }
                            }),
                            _ => json!({
                                "address": "t4x",
                                "name": null,
                                "labels": {},
                                "argv": ["/bin/bash"],
                                "pid": 3001,
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "app": "antigravity", "state": "idle" },
                                "foreground": {
                                    "pid": 3002,
                                    "argv": ["agy", "--conversation", "other-session-id"]
                                }
                            }),
                        },
                        "terminal.rm" => json!({ "removed": params["terminal"] }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();

        // Seed stale DB record for t42 and shared isolated dir also referenced by t4g
        let shared_dir = cfg.instances_dir().join("shared-iso-dir");
        fs::create_dir_all(&shared_dir).unwrap();
        fs::write(shared_dir.join("keep.txt"), b"active").unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "t42".into(),
            herdr_address: Some("t42".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p-old".into(),
            profile_name: "Stale Account".into(),
            cwd: work_dir.display().to_string(),
            profile_dir: shared_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-24T14:29:25Z".into(),
        })
        .unwrap();
        db.upsert_instance(&crate::models::StoredInstanceRecord {
            name: "t4g".into(),
            herdr_address: Some("t4g".into()),
            agent: crate::models::AgentKind::Antigravity,
            profile_id: "p-new".into(),
            profile_name: "Real Account".into(),
            cwd: work_dir.display().to_string(),
            profile_dir: shared_dir.display().to_string(),
            extra_args: vec![],
            created_at: "2026-11-25T00:55:00Z".into(),
        })
        .unwrap();

        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create an Antigravity account card for conflict checks (D-015 零拷贝直插)
        let agy_test_payload = SecretPayload {
            extra_env: HashMap::from([(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL.to_string(),
            )]),
            ..Default::default()
        };
        let mut agy_test_row = s2_legacy_row(
            "agy-test",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &agy_test_payload,
            &state.crypto,
        );
        agy_test_row.summary.name = "Agy Test".to_string();
        state.db.insert_profile(&agy_test_row).unwrap();
        let pid_agy = agy_test_row.summary.id.clone();

        // 1. GET /api/v1/instances: t42 idle shell must NOT masquerade as Antigravity; t4g must be detected
        let (code, body) = http_req(addr, "GET", "/api/v1/instances", None, None).await;
        assert_eq!(code, 200);
        let insts: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let t42 = insts.iter().find(|i| i["address"] == "t42").unwrap();
        assert!(t42["agent"].is_null(), "idle shell t42 must have agent=null: {t42}");
        assert!(t42["sessionId"].is_null(), "idle shell t42 must have sessionId=null: {t42}");
        assert!(t42["profileName"].is_null(), "idle shell t42 must have profileName=null: {t42}");
        assert_eq!(t42["managedByPanel"], json!(false));

        let t4g = insts.iter().find(|i| i["address"] == "t4g").unwrap();
        assert_eq!(t4g["agent"], "antigravity");
        assert_eq!(t4g["sessionId"], "1f64de13-c439-4620-a407-3a35c79db806");

        // 2. GET /api/v1/sessions: runningInstanceAddress MUST point to real t4g, NOT stale t42
        let (code, body) = http_req(addr, "GET", "/api/v1/sessions?limit=20", None, None).await;
        assert_eq!(code, 200);
        let sessions: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let real = sessions
            .iter()
            .find(|s| s["sessionId"] == "1f64de13-c439-4620-a407-3a35c79db806")
            .unwrap();
        assert_eq!(real["runningInstanceAddress"], "t4g");

        // 3. Cross-terminal switch-profile onto already-running session (t4x -> t4g's session) must return 409
        let switch_conflict = json!({
            "profileId": pid_agy,
            "sessionId": "1f64de13-c439-4620-a407-3a35c79db806",
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t4x/switch-profile",
            None,
            Some(&switch_conflict),
        )
        .await;
        assert_eq!(code, 409, "expected 409 conflict for cross-terminal switch: {body}");
        assert!(body.contains("t4g"));

        // 4. Deleting stale t42 must NOT delete shared_dir while t4g DB record still references it
        let (code, body) = http_req(addr, "DELETE", "/api/v1/instances/t42", None, None).await;
        assert_eq!(code, 200, "delete t42 failed: {body}");
        let del_res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del_res["cleanedDir"], json!(false));
        assert!(shared_dir.exists(), "shared_dir referenced by t4g must not be removed");

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_delete_sessions_supports_single_batch_and_protects_running_sessions() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("workspace");
        fs::create_dir_all(&work_dir).unwrap();

        // Seed 3 Antigravity conversations: s-live (running on t4g), s-del-1, s-del-2
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/s-del-1")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/s-del-2")).unwrap();
        for sid in ["s-live", "s-del-1", "s-del-2"] {
            fs::write(agy_dir.join(format!("conversations/{sid}.db")), b"data").unwrap();
        }
        {
            let conn = rusqlite::Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER, last_modified_time TEXT, workspace_uris TEXT);",
            )
            .unwrap();
            let uri = format!("[\"file://{}\"]", work_dir.display());
            for sid in ["s-live", "s-del-1", "s-del-2"] {
                conn.execute(
                    "INSERT INTO conversation_summaries VALUES (?1, ?1, '', 1, '2026-11-25 01:00:00+00:00', ?2)",
                    rusqlite::params![sid, uri],
                )
                .unwrap();
            }
        }

        let sock_path = tmp.path().join("herdr-del-sessions.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let cwd_str = work_dir.display().to_string();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let cwd_clone = cwd_str.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("");
                    let result = match method {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t4g",
                                    "name": null,
                                    "labels": {},
                                    "argv": ["/bin/bash"],
                                    "pid": 2001,
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "app": "antigravity", "state": "working" },
                                    "foreground": { "pid": 2002, "argv": ["agy", "--conversation", "s-live"] }
                                }
                            ]
                        }),
                        _ => json!({}),
                    };
                    let resp = json!({ "jsonrpc": "2.0", "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Single delete of running session -> 409 Conflict
        let body_live = json!({ "items": [{ "agent": "antigravity", "sessionId": "s-live" }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_live)).await;
        assert_eq!(code, 409, "expected 409 for running session: {body}");
        assert!(body.contains("t4g"));
        assert!(agy_dir.join("conversations/s-live.db").exists());

        // 2. Single delete of idle session -> 200 OK
        let body_one = json!({ "items": [{ "agent": "antigravity", "sessionId": "s-del-1" }] }).to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_one)).await;
        assert_eq!(code, 200, "expected 200: {body}");
        let res1: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res1["deletedCount"], 1);
        assert!(!agy_dir.join("conversations/s-del-1.db").exists());
        assert!(!agy_dir.join("brain/s-del-1").exists());

        // 3. Batch delete mixing live + non-live -> deletes s-del-2 and skips s-live safely
        let body_batch = json!({
            "items": [
                { "agent": "antigravity", "sessionId": "s-live" },
                { "agent": "antigravity", "sessionId": "s-del-2" }
            ]
        })
        .to_string();
        let (code, body) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(&body_batch)).await;
        assert_eq!(code, 200, "expected 200: {body}");
        let res2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res2["deletedCount"], 1);
        assert_eq!(res2["skippedRunningCount"], 1);
        assert_eq!(res2["failedCount"], 0);
        assert!(agy_dir.join("conversations/s-live.db").exists());
        assert!(!agy_dir.join("conversations/s-del-2.db").exists());

        // 4. Empty list / traversal rejected with 400
        let (code, _) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(r#"{"items":[]}"#)).await;
        assert_eq!(code, 400);
        let (code, _) = http_req(addr, "POST", "/api/v1/sessions/delete", None, Some(r#"{"items":[{"agent":"antigravity","sessionId":"../bad"}]}"#)).await;
        assert_eq!(code, 400);

        mock_server.abort();
    }

    #[tokio::test]
    async fn api_restart_instance_and_host_default_resume_work() {
        use std::sync::{Arc, Mutex};

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let work_dir = tmp.path().join("proj");
        fs::create_dir_all(&work_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        let recorded_calls: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let t55_interrupted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let calls_ref = recorded_calls.clone();
        let t55_flag_srv = t55_interrupted.clone();
        let sock_path = tmp.path().join("herdr-restart.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_cwd = work_dir.display().to_string();

        let mock_server = tokio::spawn(async move {
            let mut next_addr = 70u32;
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                let calls = calls_ref.clone();
                let t55_flag = t55_flag_srv.clone();
                let cwd_clone = mock_cwd.clone();
                next_addr += 1;
                let addr_str = format!("t{next_addr}");
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let method = req["method"].as_str().unwrap_or("").to_string();
                    let params = req["params"].clone();
                    calls.lock().unwrap().push((method.clone(), params.clone()));

                    let result = match method.as_str() {
                        "terminal.list" => json!({
                            "terminals": [
                                {
                                    "address": "t55",
                                    "name": "antigravity-r-ses1",
                                    "labels": {
                                        "agent_panel.managed": "true",
                                        "agent_panel.agent": "antigravity",
                                        "agent_panel.profile_id": "prof-old",
                                        "agent_panel.profile_name": "old@example.com",
                                        "agent_panel.session_id": "ses-live-1",
                                        "agent_panel.instance_dir": "/tmp/old-dir",
                                        "herdr.space": "ovis-space-proj"
                                    },
                                    "argv": ["/bin/bash"],
                                    "cwd": cwd_clone,
                                    "state": "live",
                                    "status": { "state": "idle" },
                                    "foreground": { "pid": 55555, "argv": ["agy", "--conversation", "ses-live-1"] }
                                }
                            ]
                        }),
                        "terminal.get" => {
                            let fg = if t55_flag.load(std::sync::atomic::Ordering::SeqCst) {
                                json!({ "pid": 55000, "argv": ["/bin/bash"] })
                            } else {
                                json!({ "pid": 55555, "argv": ["agy", "--conversation", "ses-live-1"] })
                            };
                            json!({
                                "address": "t55",
                                "name": "antigravity-r-ses1",
                                "pid": 55000,
                                "labels": {
                                    "agent_panel.managed": "true",
                                    "agent_panel.agent": "antigravity",
                                    "agent_panel.profile_id": "prof-old",
                                    "agent_panel.profile_name": "old@example.com",
                                    "agent_panel.session_id": "ses-live-1",
                                    "agent_panel.instance_dir": "/tmp/old-dir",
                                    "herdr.space": "ovis-space-proj"
                                },
                                "argv": ["/bin/bash"],
                                "cwd": cwd_clone,
                                "state": "live",
                                "status": { "state": "idle" },
                                "foreground": fg
                            })
                        }
                        "terminal.interrupt" => {
                            t55_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                            json!({ "outcome": "stopped" })
                        }
                        "terminal.keys" | "terminal.send" => json!({ "ok": true }),
                        "terminal.label" => json!({
                            "address": "t55",
                            "name": "antigravity-r-ses1",
                            "labels": {
                                "agent_panel.agent": "antigravity",
                                "agent_panel.session_id": "ses-live-1",
                                "herdr.space": "ovis-space-proj"
                            },
                            "argv": ["/bin/bash"],
                            "cwd": cwd_clone,
                            "state": "live",
                            "status": { "state": "idle" }
                        }),
                        "terminal.run" => json!({
                            "address": addr_str,
                            "name": params["name"],
                            "labels": params["labels"],
                            "argv": params["argv"],
                            "cwd": params["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }),
                        _ => json!({ "ok": true }),
                    };
                    let resp = json!({ "id": req["id"], "result": result });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    let _ = w.flush().await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg.clone(),
            db,
            crypto,
            herdr,
            oauth,
        };

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // 1. Restart running shell terminal with host default auth (strips isolation env & labels)
        let restart_body = json!({ "sessionId": "ses-live-1", "fullAccess": true }).to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/t55/restart",
            None,
            Some(&restart_body),
        )
        .await;
        assert_eq!(code, 200, "expected 200 for restart: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["reusedShell"], true);
        assert_eq!(view["managedByPanel"], false);
        assert!(view["profileId"].is_null());
        assert_eq!(view["sessionId"], "ses-live-1");

        let calls = recorded_calls.lock().unwrap().clone();
        let send_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.send")
            .expect("expected terminal.send on shell reuse");
        let sent_text = send_call.1["text"].as_str().unwrap();
        assert!(sent_text.starts_with(' '), "leading space avoids bash history");
        assert!(sent_text.contains("-u DBUS_SESSION_BUS_ADDRESS"));
        assert!(sent_text.contains("-u CLAUDE_CONFIG_DIR"));
        assert!(sent_text.contains(&format!("HOME='{}'", home.display())));
        assert!(sent_text.contains("'ses-live-1'"));

        let label_call = calls
            .iter()
            .find(|(m, _)| m == "terminal.label")
            .expect("expected terminal.label cleanup");
        assert_eq!(label_call.1["labels"]["agent_panel.instance_dir"], "");
        assert_eq!(label_call.1["labels"]["agent_panel.managed"], "");
        assert_eq!(label_call.1["labels"]["agent_panel.session_id"], "ses-live-1");

        // 2. Resume non-running historical session without profileId (host default auth, zero isolated dir, inherits herdr.space)
        let resume_body = json!({
            "agent": "antigravity",
            "sessionId": "ses-hist-2",
            "cwd": work_dir.display().to_string(),
            "fullAccess": true
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/resume",
            None,
            Some(&resume_body),
        )
        .await;
        assert_eq!(code, 201, "expected 201 for host-default resume: {body}");
        let view2: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view2["managedByPanel"], false);
        assert_eq!(view2["sessionId"], "ses-hist-2");
        assert!(!cfg.instances_dir().join("antigravity-r-ses-hist").exists());

        let calls2 = recorded_calls.lock().unwrap().clone();
        let run_call = calls2
            .iter()
            .find(|(m, _)| m == "terminal.run")
            .expect("expected terminal.run for historical resume");
        assert_eq!(run_call.1["labels"]["herdr.space"], "ovis-space-proj");
        assert!(run_call.1["labels"]["agent_panel.instance_dir"].is_null());
        assert!(
            run_call.1["name"].is_null(),
            "host-default resume without explicit name should let herdr assign tXX address"
        );
        assert_eq!(run_call.1["argv"], json!(["/bin/bash"]));

        let resume_send = calls2
            .iter()
            .rev()
            .find(|(m, _)| m == "terminal.send")
            .expect("expected terminal.send for host-default resume");
        let run_cmd = resume_send.1["text"].as_str().unwrap();
        assert!(run_cmd.starts_with(' '));
        assert!(run_cmd.contains("'ses-hist-2'"));
        assert!(run_cmd.contains("-u DBUS_SESSION_BUS_ADDRESS"));

        mock_server.abort();
    }

    // Stage-026 S2 acceptance: the pure-config runtime-settings channel must
    // round-trip through `runtime_settings_json` and the agent config file
    // without ever decrypting/rewriting `encrypted_payload` or touching
    // `.credentials.json` / `.claude.json`.
    #[tokio::test]
    async fn runtime_settings_api_roundtrip_never_touches_payload_or_credentials() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"jwt-keep","refreshToken":"rt-keep"}}"#,
        )
        .unwrap();
        fs::write(home.join(".claude.json"), r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#).unwrap();
        fs::write(
            home.join(".claude").join("settings.json"),
            r#"{"permissions":{"allow":["Read"]}}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };
        let creds_before = stamp(&home.join(".claude/.credentials.json"));
        let claude_json_before = stamp(&home.join(".claude.json"));

        // Herdr socket is never dialed by the profile/runtime-settings routes.
        let sock_path = tmp.path().join("unused.sock");
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home.clone(), sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        // Keep a handle for the encrypted-payload untouched assertions below.
        let db_assert = state.db.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        // Create a third-party Claude API profile.
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"RT Relay","apiKey":"sk-ant-rt-0001","baseUrl":"https://relay.test","model":"glm-5.4"}"#),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert!(!body.contains("sk-ant-rt-0001"));

        // Activate it so the PUT path live-applies to ~/.claude/settings.json.
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");

        // Snapshot the encrypted payload for the untouched-payload assertion.
        let payload_before = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            row.encrypted_payload
        };

        // GET: capabilities + available models, no secrets anywhere.
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get failed: {body}");
        assert!(!body.contains("sk-ant-rt-0001"));
        assert!(!body.contains("jwt-keep"));
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["minCompactTokens"], 100_000);
        assert_eq!(
            got["capabilities"]["subagentThinkingLevels"][0],
            "low"
        );
        // API-key card: model options extracted from provider_options/model,
        // no OAuth list.
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"glm-5.4"));

        // PUT valid settings: persisted + live-applied to settings.json.
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","defaultThinkingLevel":"max","subagentModel":"claude-haiku-4-5","subagentThinkingLevel":"inherit","autoCompactTriggerTokens":600000,"modelCompactOverrides":{"glm-5.4":200000}}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["runtimeSettings"]["defaultModel"], "claude-sonnet-4-5");
        assert_eq!(put["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);
        assert_eq!(put["runtimeSettings"]["modelCompactOverrides"]["glm-5.4"], 200_000);

        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        // Third-party API card: model routed through env.ANTHROPIC_MODEL.
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");
        assert_eq!(settings["effortLevel"], "max");
        assert_eq!(settings["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "inherit");
        assert_eq!(settings["autoCompactWindow"], 600_000);
        assert_eq!(settings["modelSettings"]["glm-5.4"]["autoCompactWindow"], 200_000);
        // Pre-existing keys survive the merge.
        assert_eq!(settings["permissions"]["allow"][0], "Read");
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-rt-0001");

        // AT2 red line: payload bytes and credential files are untouched.
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.encrypted_payload, payload_before);
        assert_eq!(creds_before, stamp(&home.join(".claude/.credentials.json")));
        assert_eq!(claude_json_before, stamp(&home.join(".claude.json")));

        // GET after PUT reflects the persisted settings.
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "inherit");

        // Validation gate: Claude autoCompactWindow below 100000 is a 400 and
        // must not change the stored settings.
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"autoCompactTriggerTokens":50000}"#),
        )
        .await;
        assert_eq!(code, 400);
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(got["runtimeSettings"].get("autoCompactTriggerTokens").is_none()
            || got["runtimeSettings"]["autoCompactTriggerTokens"] == 600_000);

        // Unsupported agent (muse has no runtime-settings surface) is rejected
        // with 400 on PUT. I-049 交付后 Kimi 已开放独立运行配置，负例换用
        // 仍不支持运行配置的 muse（预授权更新既有单测；原拟 devin 实测在
        // 建卡即 400 —— supports_api_preset 拒绝第三方 API 注入，负例永远
        // 到不了 runtime-settings 断言，故改用同为 unsupported 臂且可建
        // apiKey 卡的 muse）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"muse","name":"NoRT","apiKey":"sk-muse-nort-000"}"#),
        )
        .await;
        assert_eq!(code, 201, "muse create failed: {body}");
        let nort: serde_json::Value = serde_json::from_str(&body).unwrap();
        let nort_pid = nort["id"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{nort_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], false);
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{nort_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"muse-gpt"}"#),
        )
        .await;
        assert_eq!(code, 400, "muse PUT must be rejected: {body}");
    }

    // I-049：Kimi 独立「运行配置」闭环 —— GET 只读回显宿主 config.toml
    // 既有值；PUT 纯写 default_model + 逐模型 default_effort 落盘
    // config.toml；credentials/kimi-code.json 字节级零触碰；非法档位 400。
    #[tokio::test]
    async fn kimi_runtime_settings_roundtrip_writes_config_only_and_keeps_credentials() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();

        // 预置真实 Kimi Code v2 布局：config.toml（含两张 [models] 表）+ OAuth 凭据。
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"kimi-049-access","refresh_token":"kimi-049-refresh"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "default_model = \"kimi-code/k3\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\", \"max\"]\ndefault_effort = \"high\"\n\n[models.\"kimi-code/fast\"]\nprovider = \"managed:kimi-code\"\nmodel = \"fast\"\ndisplay_name = \"Fast\"\n",
        )
        .unwrap();
        let creds_stamp = |dir: &std::path::Path| {
            let p = dir.join("credentials/kimi-code.json");
            let bytes = fs::read(&p).unwrap();
            let mtime = fs::metadata(&p).and_then(|m| m.modified()).unwrap();
            (bytes, mtime)
        };
        let creds_before = creds_stamp(&kimi_dir);

        // 建 Kimi API 卡并激活（激活后 PUT 才落盘宿主 live 目录）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi RT","apiKey":"sk-kimi-rt-049"}"#),
        )
        .await;
        assert_eq!(code, 201, "kimi create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi activate failed: {body}");

        // GET：capabilities.supported=true + 平台档位 + 只读回显宿主配置。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["supportsDefaultModel"], true);
        // 062 S4（I-099）：Kimi v2 真实语义 —— 误导性「逐模型 thinking」UI 关闭，
        // Subagent 副模型与思考等级开放。
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], false);
        assert_eq!(got["capabilities"]["supportsSubagentModel"], true);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], true);
        assert_eq!(got["capabilities"]["thinkingLevels"].as_array().unwrap().len(), 3);
        assert_eq!(got["runtimeSettings"]["defaultModel"], "kimi-code/k3");
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(got["runtimeSettings"]["modelThinkingLevels"]["kimi-code/k3"], "high");

        // PUT：defaultModel + defaultThinkingLevel + modelThinkingLevels 纯写落盘。
        let put_body = r#"{"defaultModel":"kimi-code/k3","defaultThinkingLevel":"max","modelThinkingLevels":{"kimi-code/fast":"low"}}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "kimi put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["runtimeSettings"]["defaultModel"], "kimi-code/k3");
        assert_eq!(put["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert_eq!(put["runtimeSettings"]["modelThinkingLevels"]["kimi-code/fast"], "low");

        // config.toml 落盘实证：default_model 不变、k3 同步 defaultThinkingLevel、
        // fast 写入逐模型覆盖；activation 写入的 [providers.*] 原样保留。
        let doc = fs::read_to_string(kimi_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(doc["default_model"].as_str(), Some("kimi-code/k3"));
        let k3 = doc["models"]["kimi-code/k3"].as_table().unwrap();
        assert_eq!(k3["default_effort"].as_str(), Some("max"));
        let fast = doc["models"]["kimi-code/fast"].as_table().unwrap();
        assert_eq!(fast["default_effort"].as_str(), Some("low"));
        assert!(doc["providers"]["agent_panel"].is_table());

        // AT2 红线：credentials/kimi-code.json 字节级零触碰（含 mtime）。
        assert_eq!(creds_stamp(&kimi_dir), creds_before);

        // GET 回读已持久化的运行配置。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get-after-put failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "max");
        assert_eq!(got["runtimeSettings"]["modelThinkingLevels"]["kimi-code/fast"], "low");

        // 校验门禁：非法档位（白名单 low/high/max 之外）400。
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultThinkingLevel":"ultra"}"#),
        )
        .await;
        assert_eq!(code, 400, "非法档位必须 400");
    }

    // 062 S4（T215）：Kimi 零拷贝副号运行配置直写闭环（顶层 [thinking] /
    // [secondary_model]，未激活也直写绑定目录、宿主 config.toml 字节零变化、
    // 清空 subagentModel 整表移除、capabilities 新开关）+ Claude 零拷贝副号
    // 原生 statusLine rate_limits 读盘额度（剩余 75%/40%，零网络）。
    #[tokio::test]
    async fn api_stage062_kimi_zero_copy_runtime_and_claude_statusline_quota() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();

        // ---- ① Kimi isolated 零拷贝副号：宿主 config.toml 先写不同内容作对照 ----
        let kimi_host_dir = home.join(".kimi-code");
        fs::create_dir_all(&kimi_host_dir).unwrap();
        let host_config_path = kimi_host_dir.join("config.toml");
        let host_config_before = "default_model = \"kimi-code/host-legacy\"\n";
        fs::write(&host_config_path, host_config_before).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Kimi 062 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create kimi zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let kimi_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let kimi_account_dir =
            std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        assert_eq!(created["isHostDefault"], false);

        // PUT（不激活，is_active_default == false）：default + [thinking] +
        // [secondary_model] 必须直写该卡绑定目录。
        let put_body = r#"{"defaultModel":"kimi-code/k3.1-pro","defaultThinkingLevel":"high","subagentModel":"kimi-code/kimi-for-coding","subagentThinkingLevel":"low"}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "kimi put failed: {body}");

        // 副号 account_dir/config.toml 写入实证：[thinking] enabled/effort 与
        // [secondary_model] default_model/default_effort。
        let doc = fs::read_to_string(kimi_account_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert_eq!(
            doc.get("thinking")
                .and_then(|t| t.get("enabled"))
                .and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            doc.get("thinking")
                .and_then(|t| t.get("effort"))
                .and_then(|v| v.as_str()),
            Some("high")
        );
        let secondary = doc.get("secondary_model").and_then(|v| v.as_table()).unwrap();
        assert_eq!(
            secondary.get("default_model").and_then(|v| v.as_str()),
            Some("kimi-code/kimi-for-coding")
        );
        assert_eq!(
            secondary.get("default_effort").and_then(|v| v.as_str()),
            Some("low")
        );

        // 宿主 config.toml 字节零变化（绝不写错到宿主）。
        assert_eq!(
            fs::read_to_string(&host_config_path).unwrap(),
            host_config_before,
            "宿主 ~/.kimi-code/config.toml 必须字节零变化"
        );

        // GET 回显字段完全一致 + capabilities 新开关。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultModel"], "kimi-code/k3.1-pro");
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["subagentModel"],
            "kimi-code/kimi-for-coding"
        );
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "low");
        assert_eq!(got["capabilities"]["supportsSubagentModel"], true);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], true);
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], false);

        // 再 PUT 清空 subagentModel → [secondary_model] 整表消失，宿主仍零变化。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{kimi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"kimi-code/k3.1-pro","defaultThinkingLevel":"high","subagentModel":""}"#),
        )
        .await;
        assert_eq!(code, 200, "kimi clear put failed: {body}");
        let doc2 = fs::read_to_string(kimi_account_dir.join("config.toml"))
            .unwrap()
            .parse::<toml_edit::DocumentMut>()
            .unwrap();
        assert!(
            doc2.get("secondary_model").is_none(),
            "[secondary_model] 必须整表移除: {doc2}"
        );
        assert_eq!(
            doc2.get("thinking")
                .and_then(|t| t.get("effort"))
                .and_then(|v| v.as_str()),
            Some("high"),
            "清空副模型不得连带清掉 [thinking].effort"
        );
        assert_eq!(
            fs::read_to_string(&host_config_path).unwrap(),
            host_config_before,
            "清空后宿主 config.toml 仍须字节零变化"
        );

        // ---- ② Claude isolated 零拷贝副号：原生 statusLine rate_limits 读盘额度 ----
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/accounts",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude 062 副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create claude zero-copy failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = created["profile"]["id"].as_str().unwrap().to_string();
        let claude_account_dir =
            std::path::PathBuf::from(created["accountDir"].as_str().unwrap());
        fs::write(
            claude_account_dir.join("codinghub-rate-limits.json"),
            json!({
                "rate_limits": {
                    "five_hour": {"used_percentage": 25.0, "resets_at": 1795520000i64},
                    "seven_day": {"used_percentage": 60.0}
                }
            })
            .to_string(),
        )
        .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/quota"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude quota failed: {body}");
        let quota: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(quota["quota"]["supported"], true, "{quota}");
        let wins = quota["quota"]["windows"].as_array().unwrap();
        assert_eq!(wins.len(), 2, "windows: {wins:?}");
        assert_eq!(wins[0]["id"], "five_hour");
        assert_eq!(wins[0]["remainingPercent"], 75);
        assert_eq!(wins[1]["id"], "seven_day");
        assert_eq!(wins[1]["remainingPercent"], 40);
    }

    // Helper shared by the 027 S2 integration tests: stand up the API app in a
    // throwaway home/data dir with a herdr socket that is never dialed by
    // profile-only routes. Returns (addr, state) — keep the state handle for
    // direct Db/crypto assertions.
    async fn s2_test_app(tmp: &tempfile::TempDir) -> (std::net::SocketAddr, AppState) {
        spawn_test_app(
            tmp.path().join("home"),
            tmp.path().join("data"),
            tmp.path().join("unused.sock"),
        )
        .await
    }

    // 033 返工：真实生产嵌套布局 —— data_dir = `<user_home>/.agent-panel`，
    // 副号账号目录天然位于 user_home 内部（防回归：上轮集成测试把 data_dir 与
    // user_home 建成平级临时目录，漏掉了嵌套守卫路径）。
    async fn agy_nested_test_app(tmp: &tempfile::TempDir) -> (std::net::SocketAddr, AppState) {
        let home = tmp.path().join("home");
        let data = home.join(".agent-panel");
        spawn_test_app(home, data, tmp.path().join("unused.sock")).await
    }

    async fn spawn_test_app(
        home: std::path::PathBuf,
        data: std::path::PathBuf,
        herdr_sock: std::path::PathBuf,
    ) -> (std::net::SocketAddr, AppState) {
        fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, herdr_sock);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(router_state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        (addr, state)
    }

    fn s2_legacy_row(
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        payload: &SecretPayload,
        crypto: &CryptoService,
    ) -> ProfileRow {
        let now = "2025-01-01T00:00:00+00:00".to_string();
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: format!("legacy-{id}"),
                auth_kind,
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
            },
            encrypted_payload: crypto.encrypt_json(payload).unwrap().into_bytes(),
        }
    }

    // ---- I-029 / I-047 rotate capabilities 集成测试（S1 → S4 契约）----

    // ① 双过滤门禁 + 零密钥 + 启动快照：仅活跃默认卡出现在
    // GET /api/v1/system/rotate-capabilities；响应与 <data_dir>/rotate-
    // capabilities.json 快照都绝不包含卡片 API Key；持久化 cached_models
    // 反映在 models 列表。
    // ---- I-064：pi-attach / pi-detach 多厂商共存集成测试 ----

    /// HTTP 集成：非 Pi 卡 400；attach 写盘 + 零写 models.json；多厂商共存
    /// 两卡同时 live；同 provider 接管清旧卡 active 标志；detach 只删本卡
    /// 生效密钥（未生效卡 detach 绝不误删同 provider 另一张生效卡的密钥）。
    #[tokio::test]
    async fn pi_attach_detach_multi_provider_coexist_and_same_provider_mutex() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");

        let mk_body = |name: &str, pid: &str, key: &str| {
            json!({
                "agent": "pi",
                "name": name,
                "apiKey": key,
                "baseUrl": "https://open.bigmodel.cn/api/coding/paas/v4",
                "providerOptions": {
                    "piProviderId": pid,
                    "piNativeBuiltin": "true",
                    "piExclusiveProvider": "false"
                }
            })
            .to_string()
        };
        let create = |body: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                "/api/v1/profiles",
                Some("top-secret"),
                Some(&body),
            )
            .await;
            assert_eq!(code, 201, "create failed: {body}");
            let val: serde_json::Value = serde_json::from_str(&body).unwrap();
            val["id"].as_str().unwrap().to_string()
        };
        let attach = |id: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{id}/pi-attach"),
                Some("top-secret"),
                None,
            )
            .await;
            (code, body)
        };
        let detach = |id: String| async move {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{id}/pi-detach"),
                Some("top-secret"),
                None,
            )
            .await;
            (code, body)
        };
        let list = || async {
            let (code, body) = http_req(
                addr,
                "GET",
                "/api/v1/profiles?agent=pi",
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200);
            let val: serde_json::Value = serde_json::from_str(&body).unwrap();
            val
        };

        // ① 非 Pi 卡（claude）attach → 400。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Claude Not Pi","apiKey":"sk-claude-1"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let claude: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_id = claude["id"].as_str().unwrap().to_string();
        let (code, _) = attach(claude_id.clone()).await;
        assert_eq!(code, 400, "非 Pi 卡 attach 必须 400");

        // ② 卡 A（zai-coding-cn）attach：写 auth.json 生效；stage-049 红线 ——
        //    共存通道绝不创建/修改 settings.json（默认模型改由全局运行配置
        //    通道承载）；原生内置默认端点 → models.json 零写入（文件保持不存在）。
        let id_a = create(mk_body("Zai A", "zai-coding-cn", "sk-zai-a-0001")).await;
        let (code, body) = attach(id_a.clone()).await;
        assert_eq!(code, 200, "attach A failed: {body}");
        let attached: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(attached["attached"], true);
        assert!(attached["backupId"].is_string());
        assert_eq!(attached["profile"]["piProviderId"], "zai-coding-cn");
        assert_eq!(attached["profile"]["piLiveEnabled"], true);
        let auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["zai-coding-cn"]["key"], "sk-zai-a-0001");
        assert!(
            !agent_dir.join("settings.json").exists(),
            "stage-049 共存通道绝不创建 settings.json"
        );
        assert!(!agent_dir.join("models.json").exists(), "零写 models.json");

        // ③ 卡 B（kimi-coding，显式 piProviderId）attach → 多厂商共存：A、B
        //    同时 piLiveEnabled=true；settings.json 仍不被创建/修改
        //    （stage-049：「不覆盖既有默认」的红线以「文件保持不存在」表达）。
        let kimi_body = json!({
            "agent": "pi",
            "name": "Kimi B",
            "apiKey": "sk-kimi-b-0002",
            "providerOptions": {
                "piProviderId": "kimi-coding",
                "piNativeBuiltin": "true",
                "piExclusiveProvider": "false"
            }
        })
        .to_string();
        let id_b = create(kimi_body).await;
        let (code, body) = attach(id_b.clone()).await;
        assert_eq!(code, 200, "attach B failed: {body}");
        let profiles = list().await;
        let live_ids: Vec<&str> = profiles
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["piLiveEnabled"] == serde_json::Value::Bool(true))
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            live_ids.len(),
            2,
            "两家不同 provider 可同时 live: {profiles}"
        );
        assert!(
            !agent_dir.join("settings.json").exists(),
            "多厂商共存后 settings.json 仍不被创建/修改"
        );
        let auth2: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth2["kimi-coding"]["key"], "sk-kimi-b-0002");

        // ④ 同 provider 接管：设 A 为默认卡；卡 C（zai-coding-cn 新密钥）
        //    attach 后 A 自动失活（piLiveEnabled=false 且 is_active_default
        //    被清除），C 唯一生效。
        state
            .db
            .set_active_default(
                crate::models::AgentKind::Pi,
                &id_a,
                "2026-01-01T00:00:00+00:00",
            )
            .unwrap();
        let id_c = create(mk_body("Zai C", "zai-coding-cn", "sk-zai-c-0003")).await;
        let (code, body) = attach(id_c.clone()).await;
        assert_eq!(code, 200, "attach C failed: {body}");
        let profiles = list().await;
        let by_id = |v: &serde_json::Value, id: &str| {
            v.as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == serde_json::Value::String(id.into()))
                .cloned()
                .unwrap()
        };
        let a_card = by_id(&profiles, &id_a);
        let c_card = by_id(&profiles, &id_c);
        assert_eq!(a_card["piLiveEnabled"], false, "同 provider 旧卡必须失活");
        assert_eq!(a_card["isActiveDefault"], false, "旧卡使用中标志被接管清除");
        assert_eq!(c_card["piLiveEnabled"], true);
        let auth3: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth3["zai-coding-cn"]["key"], "sk-zai-c-0003");

        // ⑤ detach 未生效卡 A：绝不误删同 provider 生效密钥（C 的 key 保留）。
        let (code, body) = detach(id_a.clone()).await;
        assert_eq!(code, 200, "detach A failed: {body}");
        let detached: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detached["detached"], true);
        assert!(detached["backupId"].is_null(), "未删盘则无备份 id");
        let auth4: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(
            auth4["zai-coding-cn"]["key"], "sk-zai-c-0003",
            "生效密钥不被误删"
        );
        assert!(auth4.get("kimi-coding").is_some());

        // ⑥ detach 生效卡 C：zai 键从盘上移除，kimi（他厂）原样保留。
        let (code, body) = detach(id_c.clone()).await;
        assert_eq!(code, 200, "detach C failed: {body}");
        let auth5: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert!(auth5.get("zai-coding-cn").is_none(), "生效密钥已删除");
        assert_eq!(auth5["kimi-coding"]["key"], "sk-kimi-b-0002");
        let profiles = list().await;
        let c_card = by_id(&profiles, &id_c);
        assert_eq!(c_card["piLiveEnabled"], false);

        // ⑦ 已 detach 的卡再 detach：幂等 200，盘上文件不动。
        let before = fs::read(agent_dir.join("auth.json")).unwrap();
        let (code, _) = detach(id_c.clone()).await;
        assert_eq!(code, 200);
        let after = fs::read(agent_dir.join("auth.json")).unwrap();
        assert_eq!(before, after);
    }

    #[tokio::test]
    async fn rotate_capabilities_endpoint_gates_zero_secret_and_snapshot() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        // claude 活跃默认卡（带假密钥）；kimi 只建卡不激活。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"claude","name":"Rotate Claude","apiKey":"sk-rotate-secret-999","model":"claude-sonnet-4-5"}"#),
        )
        .await;
        assert_eq!(code, 201, "claude create failed: {body}");
        let claude: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude_pid = claude["id"].as_str().unwrap().to_string();
        // 激活 claude（cfg(test) 下跳过安装门禁；备份/写盘都落在临时 home）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"kimi","name":"Rotate Kimi","apiKey":"sk-kimi-rotate-001"}"#),
        )
        .await;
        assert_eq!(code, 201, "kimi create failed: {body}");

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "rotate-capabilities failed: {body}");
        assert!(!body.contains("sk-rotate-secret-999"), "零密钥红线");
        assert!(!body.contains("sk-kimi-rotate-001"));
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(caps.get("updatedAt").and_then(|v| v.as_str()).is_some());
        let agents = caps["agents"].as_array().unwrap();
        // 仅激活过的 claude 出现；kimi（未激活）与其余平台（无卡）全部缺席。
        let agent_ids: Vec<&str> = agents
            .iter()
            .map(|a| a["agent"].as_str().unwrap())
            .collect();
        assert_eq!(agent_ids, vec!["claude"]);
        assert_eq!(agents[0]["profileId"], claude_pid);
        assert_eq!(agents[0]["supportsEffortCli"], true);
        assert!(agents[0]["models"].is_array());

        // 激活 kimi -> kimi 出现且 supportsEffortCli=false。
        let kimi_cards = state
            .db
            .list_profiles(Some(crate::models::AgentKind::Kimi))
            .unwrap();
        let kimi_pid = kimi_cards[0].id.clone();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{kimi_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "kimi activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let agent_ids: Vec<&str> = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["agent"].as_str().unwrap())
            .collect();
        assert!(agent_ids.contains(&"claude"));
        assert!(agent_ids.contains(&"kimi"));
        let kimi = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "kimi")
            .unwrap();
        assert_eq!(kimi["engine"], "kimi");
        assert_eq!(kimi["supportsEffortCli"], false);

        // 持久化 cached_models -> 端点 models 反映；启动时 build_router 已
        // 写过快照文件，此处验证文件存在且零密钥、内容与端点同构。
        db_assert
            .set_profile_cached_models(
                &claude_pid,
                Some(&[crate::models::RuntimeModelOption {
                    id: "claude-cached-7".into(),
                    name: Some("Cached 7".into()),
                    context_window: None,
                    reasoning_levels: Some(vec!["low".into()]),
                }]),
            )
            .unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "claude")
            .unwrap();
        assert_eq!(claude["models"][0]["id"], "claude-cached-7");
        assert_eq!(claude["models"][0]["label"], "Cached 7");

        let snapshot_path = state.config.data_dir.join("rotate-capabilities.json");
        let snapshot_text = fs::read_to_string(&snapshot_path).unwrap();
        assert!(!snapshot_text.contains("sk-rotate-secret-999"));
        assert!(!snapshot_text.contains("sk-kimi-rotate-001"));
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
        assert!(snapshot.get("updatedAt").and_then(|v| v.as_str()).is_some());
        assert!(snapshot["agents"].as_array().unwrap().len() >= 2);
    }

    // I-056 / V1-001 回归（R2 复验门）：走真实 import-oauth 默认命名分支。
    // C048 裁决 A（063 S1）：gemini 不在 `ROTATE_PLATFORMS` 能力清单平台表，
    // 改用唯一同时满足「非 D-017 + 仍支持 import-oauth + 位于 ROTATE_PLATFORMS」
    // 的 pi 等价承接：合成 auth.json 顶层 `email: user@example.com`（hint 直接
    // 提取自顶层 email 字段）+ 假 token，不传 name → name=`pi (user@example.com)`）
    // → activate → GET rotate-capabilities 的 pi 条目 profileName 脱敏 →
    // 读 <data_dir>/rotate-capabilities.json：HTTP 响应与快照均不含 `@` /
    // user@example.com / fake-token，Unix 下快照权限为 0600。
    #[tokio::test]
    async fn rotate_capabilities_default_oauth_import_strips_email_and_writes_0600_snapshot() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        // 1. 真实 import-oauth：pi 合成 auth.json（顶层 email=user@example.com
        //    + 假 token），不传 name —— 强制走 OAuth 默认命名分支（email hint
        //    → `{agent} ({email})`）。
        let raw_json =
            r#"{"email":"user@example.com","access_token":"fake-token","refresh_token":"fake-refresh"}"#;
        let import_body = json!({
            "agent": "pi",
            "rawJson": raw_json,
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/import-oauth",
            Some("top-secret"),
            Some(&import_body),
        )
        .await;
        assert_eq!(code, 201, "import-oauth failed: {body}");
        let imported: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 默认命名分支确实触发（R1 复现的泄露源名称）。
        assert_eq!(imported["name"], "pi (user@example.com)");
        let pid = imported["id"].as_str().unwrap().to_string();

        // 2. 激活（cfg(test) 跳过安装门禁；activate 内部刷新快照落盘）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");

        // 3. GET rotate-capabilities：响应零邮箱/零 token。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "rotate-capabilities failed: {body}");
        assert!(!body.contains('@'), "API 响应零邮箱红线（含任何 @）");
        assert!(!body.contains("user@example.com"));
        assert!(!body.contains("fake-token"), "API 响应零 token 红线");
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("pi 活跃默认卡必须出现在能力清单里");
        assert_eq!(pi["engine"], "pi");
        let profile_name = pi["profileName"].as_str().unwrap();
        assert!(!profile_name.is_empty(), "profileName 非空");
        assert!(!profile_name.contains('@'), "profileName 已脱敏");

        // 4. 快照文件：同样零邮箱/零 token，且 Unix 权限 0600。
        let snapshot_path = state.config.data_dir.join("rotate-capabilities.json");
        let snapshot_text = fs::read_to_string(&snapshot_path).unwrap();
        assert!(!snapshot_text.contains('@'), "快照零邮箱红线（含任何 @）");
        assert!(!snapshot_text.contains("user@example.com"));
        assert!(!snapshot_text.contains("fake-token"), "快照零 token 红线");
        let snapshot: serde_json::Value = serde_json::from_str(&snapshot_text).unwrap();
        let pi_snap = snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("快照含 pi 卡");
        assert!(!pi_snap["profileName"].as_str().unwrap().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&snapshot_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "快照权限必须 0600（实际 {mode:o}）");
        }
    }

    // ② 模型刷新持久化链路：POST refresh-models 拿到非空模型列表 → 写入
    // cached_models_json → GET rotate-capabilities 反映 → 快照文件同步更新。
    // 探测打回环 mock，零真实网络。
    #[tokio::test]
    async fn refresh_models_persists_cached_models_and_updates_snapshot() {
        let mock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut s, _)) = mock.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                assert!(req.contains("GET /v1/models"), "probe: {req}");
                let body = json!({
                    "object": "list",
                    "data": [{"id": "claude-loop-1"}, {"id": "claude-loop-2"}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "claude",
            "name": "Refresh Claude",
            "apiKey": "sk-refresh-secret-777",
            "baseUrl": format!("http://{mock_addr}"),
        });
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body.to_string()),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "refresh-models failed: {body}");
        let refreshed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(refreshed["source"], "upstream");
        let ids: Vec<&str> = refreshed["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"claude-loop-1"));

        // 非空列表已持久化到 cached_models_json。
        let cached = db_assert.get_profile_cached_models(&pid).unwrap().unwrap();
        assert!(cached.iter().any(|m| m.id == "claude-loop-1"));

        // 激活 + 端点反映缓存模型；快照文件同步出现新模型。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let claude = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "claude")
            .unwrap();
        let cap_ids: Vec<&str> = claude["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(cap_ids.contains(&"claude-loop-1"));

        let snapshot_text =
            fs::read_to_string(state.config.data_dir.join("rotate-capabilities.json")).unwrap();
        assert!(snapshot_text.contains("claude-loop-1"));
        assert!(!snapshot_text.contains("sk-refresh-secret-777"));
    }

    // 027 S2 ①：Codex API 卡单源双向同步——创建即提取、GET 自动带出、
    // PUT /runtime-settings 同步 profiles.model 且 payload 字节不动、
    // GET /profiles/{id} 视图投影一致、PUT /profiles/{id} 改回新值且
    // autoCompactTriggerTokens 不被冲掉。
    #[tokio::test]
    async fn codex_api_card_bidirectional_sync_across_profiles_and_runtime_settings() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "codex",
            "name": "Codex Sync",
            "apiKey": "sk-codex-sync-0001",
            "baseUrl": "https://relay.test/v1",
            "model": "gpt-5.1-codex",
            "providerOptions": {
                "codexReasoningEffort": "high",
                "codexModelConfigs": "[{\"id\":\"gpt-5.1-codex\",\"contextWindow\":400000,\"defaultReasoningLevel\":\"xhigh\"},{\"id\":\"gpt-5.1\",\"defaultReasoningLevel\":\"medium\"}]",
                "codexSubagentModel": "gpt-5.1-codex-mini",
                "codexSubagentReasoningEffort": "low"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        assert!(!body.contains("sk-codex-sync-0001"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        // 创建即提取：响应已带完整 runtimeSettings。
        assert_eq!(created["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(created["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(created["runtimeSettings"]["subagentModel"], "gpt-5.1-codex-mini");
        assert_eq!(created["runtimeSettings"]["subagentThinkingLevel"], "low");
        assert_eq!(
            created["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "xhigh"
        );
        assert_eq!(
            created["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1"],
            "medium"
        );

        // GET /profiles 列表自动带出同一份字段。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("created profile listed");
        assert_eq!(listed["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(listed["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1"], "medium");

        // GET /profiles/{id}/runtime-settings 同样带出。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get runtime settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "xhigh"
        );
        assert_eq!(got["runtimeSettings"]["subagentThinkingLevel"], "low");

        let payload_before = db_assert
            .get_profile(&pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;

        // PUT /runtime-settings：改全部 Codex 管辖字段 + Compact 窗口。
        let put_body = r#"{"defaultModel":"gpt-5.1","defaultThinkingLevel":"medium","modelThinkingLevels":{"gpt-5.1-codex":"high","gpt-5.1":"low"},"subagentModel":"gpt-5-codex","subagentThinkingLevel":"medium","autoCompactTriggerTokens":150000}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put runtime settings failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 单源：ApiKey 卡的 profiles.model 列随 defaultModel 同步。
        assert_eq!(put["model"], "gpt-5.1");
        assert_eq!(put["runtimeSettings"]["defaultModel"], "gpt-5.1");
        assert_eq!(put["runtimeSettings"]["autoCompactTriggerTokens"], 150_000);

        // AT2 红线：encrypted_payload 字节未变。
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.encrypted_payload, payload_before);
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5.1"));

        // GET /profiles/{id}：视图投影与新设置完全一致。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "gpt-5.1");
        assert_eq!(detail["providerOptions"]["codexReasoningEffort"], "medium");
        assert_eq!(detail["providerOptions"]["codexSubagentModel"], "gpt-5-codex");
        assert_eq!(
            detail["providerOptions"]["codexSubagentReasoningEffort"],
            "medium"
        );
        let configs: serde_json::Value =
            serde_json::from_str(detail["providerOptions"]["codexModelConfigs"].as_str().unwrap())
                .unwrap();
        assert_eq!(configs[0]["id"], "gpt-5.1-codex");
        assert_eq!(configs[0]["defaultReasoningLevel"], "high");
        assert_eq!(configs[1]["defaultReasoningLevel"], "low");

        // PUT /profiles/{id}：表单改回新值，runtimeSettings 同步，且先前设置的
        // autoCompactTriggerTokens 未被冲掉（Codex 表单不管辖该字段）。
        let update_body = json!({
            "model": "gpt-5-codex",
            "providerOptions": {
                "codexReasoningEffort": "low",
                "codexModelConfigs": "[{\"id\":\"gpt-5.1-codex\",\"contextWindow\":400000,\"defaultReasoningLevel\":\"medium\"}]",
                "codexSubagentModel": "gpt-5.1-codex-mini",
                "codexSubagentReasoningEffort": "high"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(&update_body),
        )
        .await;
        assert_eq!(code, 200, "put profile failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["runtimeSettings"]["defaultModel"], "gpt-5-codex");
        assert_eq!(updated["runtimeSettings"]["defaultThinkingLevel"], "low");
        assert_eq!(
            updated["runtimeSettings"]["modelThinkingLevels"]["gpt-5.1-codex"],
            "medium"
        );
        assert_eq!(updated["runtimeSettings"]["subagentModel"], "gpt-5.1-codex-mini");
        assert_eq!(updated["runtimeSettings"]["subagentThinkingLevel"], "high");
        assert_eq!(updated["runtimeSettings"]["autoCompactTriggerTokens"], 150_000);

        // PUT /profiles 属鉴权通道写入：payload 合法重加密（此处不断言字节不变），
        // 但 model 列与 runtimeSettings 必须同步到新值。
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(row.summary.model.as_deref(), Some("gpt-5-codex"));
        assert_eq!(
            row.summary.runtime_settings.as_ref().unwrap().default_model.as_deref(),
            Some("gpt-5-codex")
        );
    }

    // 027 S2 ②：老 API 卡惰性迁移——手工插入 runtime_settings_json = NULL 的
    // ApiKey 卡与 OAuth 卡；GET /profiles 时 ApiKey 卡自动带出非空 runtimeSettings
    // （一次性回填落盘），OAuth 卡保持 None；GET /profiles/{id} 视图投影且密文不动。
    #[tokio::test]
    async fn legacy_cards_lazy_seed_runtime_settings_only_for_api_key_auth() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let api_payload = SecretPayload {
            api_key: Some("sk-legacy-api-0001".into()),
            base_url: Some("https://relay.test/v1".into()),
            model: Some("gpt-5.1-codex".into()),
            provider_options: HashMap::from([
                ("codexReasoningEffort".to_string(), "high".to_string()),
                (
                    "codexSubagentModel".to_string(),
                    "gpt-5.1-codex-mini".to_string(),
                ),
            ]),
            ..Default::default()
        };
        let oauth_payload = SecretPayload {
            files: HashMap::from([(
                "auth.json".to_string(),
                r#"{"accessToken":"jwt-legacy"}"#.to_string(),
            )]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "legacy-api",
                AgentKind::Codex,
                AuthKind::ApiKey,
                &api_payload,
                &state.crypto,
            ))
            .unwrap();
        state
            .db
            .insert_profile(&s2_legacy_row(
                "legacy-oauth",
                AgentKind::Codex,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();
        // 直接落库的行 runtime_settings_json 为 NULL。
        assert!(state
            .db
            .get_profile("legacy-api")
            .unwrap()
            .unwrap()
            .summary
            .runtime_settings
            .is_none());

        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let find = |list: &serde_json::Value, id: &str| {
            list.as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .expect("row listed")
                .clone()
        };
        let api_card = find(&list, "legacy-api");
        assert_eq!(api_card["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert_eq!(api_card["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(api_card["runtimeSettings"]["subagentModel"], "gpt-5.1-codex-mini");
        let oauth_card = find(&list, "legacy-oauth");
        assert!(oauth_card.get("runtimeSettings").is_none());

        // 回填已落盘：再次列表查询依旧带出（且不再触发解密路径）。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(find(&list, "legacy-api")["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");
        assert!(find(&list, "legacy-oauth").get("runtimeSettings").is_none());

        // 详情视图投影：summary.model / providerOptions 同步，密文字节不动。
        let payload_before = state
            .db
            .get_profile("legacy-api")
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/legacy-api",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "gpt-5.1-codex");
        assert_eq!(detail["providerOptions"]["codexReasoningEffort"], "high");
        assert_eq!(
            detail["providerOptions"]["codexSubagentModel"],
            "gpt-5.1-codex-mini"
        );
        assert_eq!(
            state
                .db
                .get_profile("legacy-api")
                .unwrap()
                .unwrap()
                .encrypted_payload,
            payload_before
        );
    }

    // 027 S2 ③：Codex 官方卡 refresh-models——临时 home/.codex/models_cache.json
    // 解析出准确 id/name/contextWindow/reasoningLevels；文件缺失时回落官方内置列表。
    #[tokio::test]
    async fn codex_official_card_refresh_models_reads_models_cache() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".codex")).unwrap();
        fs::write(
            home.join(".codex/models_cache.json"),
            r#"{"models":[
                {"slug":"gpt-5.1-codex-max","display_name":"GPT-5.1 Codex Max","context_window":400000,"supported_reasoning_levels":["low","medium","high","xhigh"]},
                {"id":"gpt-5.1","display_name":"GPT-5.1","supported_reasoning_levels":[{"effort":"medium","description":"balanced"}]}
            ]}"#,
        )
        .unwrap();

        let oauth_payload = SecretPayload {
            files: HashMap::from([("auth.json".to_string(), "{}".to_string())]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "codex-official",
                AgentKind::Codex,
                AuthKind::OAuth,
                &oauth_payload,
                &state.crypto,
            ))
            .unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/codex-official/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "refresh-models failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "codex-models-cache");
        assert!(res["warning"].is_null());
        let models = res["models"].as_array().unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "gpt-5.1-codex-max");
        assert_eq!(models[0]["name"], "GPT-5.1 Codex Max");
        assert_eq!(models[0]["contextWindow"], 400_000);
        assert_eq!(
            models[0]["reasoningLevels"],
            json!(["low", "medium", "high", "xhigh"])
        );
        assert_eq!(models[1]["id"], "gpt-5.1");
        assert_eq!(models[1]["reasoningLevels"], json!(["medium"]));

        // GET /profiles/{id}/runtime-settings 的官方卡模型列表同样来自缓存。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/profiles/codex-official/runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["availableModels"][0]["id"], "gpt-5.1-codex-max");

        // 缓存文件缺失 -> 回落官方内置列表并附清晰 warning（绝不 500）。
        fs::remove_file(home.join(".codex/models_cache.json")).unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/codex-official/runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "fallback failed: {body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "builtin");
        assert!(res["warning"].is_string());
        let ids: Vec<&str> = res["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gpt-5.1-codex-max"));
    }

    // 035 C014 补轮（撤销 027 S2 ④，原 refresh_quotas_batch_skips_antigravity_
    // unless_named 改写）：refresh_quotas_batch 未点名时不再跳过 Antigravity ——
    // S1 起 `fetch_profile_quota` 在入口把 Antigravity 短路到隐藏 tmux 监控会话
    // 的 `/usage` 抓屏；legacy 卡（无 AGY_ACCOUNT_HOME）在确定性前置检查
    // `resolve_account_home` 即失败（先于任何 tmux/OAuth 触碰，零网络），得到
    // `supported=false` 的明确错误安全形态；显式点名时同样处理。
    #[tokio::test]
    async fn refresh_quotas_batch_includes_antigravity_via_tmux_monitor() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let agy_payload = SecretPayload {
            files: HashMap::from([(
                "keyring-snapshot.json".to_string(),
                "{}".to_string(),
            )]),
            ..Default::default()
        };
        state
            .db
            .insert_profile(&s2_legacy_row(
                "agy-card",
                AgentKind::Antigravity,
                AuthKind::OAuth,
                &agy_payload,
                &state.crypto,
            ))
            .unwrap();
        state
            .db
            .insert_profile(&s2_legacy_row(
                "kimi-card",
                AgentKind::Kimi,
                AuthKind::ApiKey,
                &SecretPayload::default(),
                &state.crypto,
            ))
            .unwrap();

        // 未点名批量：Antigravity 不再被跳过，走 S1 tmux 监控短路 —— legacy 卡
        // 在 resolve_account_home 即返回明确错误安全形态（supported=false、
        // planTier=null、windows 空，绝不触发 OAuth 刷新/网络）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "batch failed: {body}");
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        let agy = batch
            .iter()
            .find(|p| p["id"] == "agy-card")
            .unwrap_or_else(|| panic!("agy-card must be included: {body}"));
        assert_eq!(agy["quota"]["supported"], false);
        assert!(agy["quota"]["planTier"].is_null());
        assert!(agy["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("额度监控不可用"));
        assert!(agy["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("AGY_ACCOUNT_HOME"));
        assert!(agy["quota"]["windows"]
            .as_array()
            .unwrap()
            .is_empty());
        assert!(batch.iter().any(|p| p["id"] == "kimi-card"));

        // 显式点名：同样处理（quota 入口短路，零网络请求）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/refresh-quotas",
            Some("top-secret"),
            Some(r#"{"profileIds":["agy-card"]}"#),
        )
        .await;
        assert_eq!(code, 200, "named batch failed: {body}");
        let batch: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0]["id"], "agy-card");
        assert!(batch[0]["quota"]["planTier"].is_null());
        assert_eq!(batch[0]["quota"]["supported"], false);
        assert!(batch[0]["quota"]["error"]
            .as_str()
            .unwrap()
            .contains("额度监控不可用"));
    }

    // 035 S2：Antigravity 纯本地运行配置 —— 每账号独立 settings.json +
    // .codinghub-env 落盘与回显、保留 permissions / trustedWorkspaces、两卡互不
    // 串扰、五档能力矩阵与校验门（PUT 绝不写错到宿主或其他账号目录）。
    #[tokio::test]
    async fn antigravity_runtime_settings_roundtrip_isolated_per_account() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 宿主 settings.json 含既有键（副号骨架「复制一次」来源，也是主号卡 target）。
        let host_app = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"dark","permissions":{"allow":["Read"]},"trustedWorkspaces":["/proj/a"],"model":"seed-host-model"}"#,
        )
        .unwrap();

        // 主号卡 + 副号卡。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let host_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid = host_card["profile"]["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号A","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let sub_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_card["profile"]["id"].as_str().unwrap().to_string();
        let sub_home = std::path::PathBuf::from(sub_card["accountHome"].as_str().unwrap());
        assert!(sub_home.starts_with(state.config.antigravity_accounts_dir()));
        let sub_app = sub_home.join(".gemini").join("antigravity-cli");

        // GET ①：五档能力矩阵 + 精选兑底模型列表 + settings.json 只读回显。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supported"], true);
        assert_eq!(got["capabilities"]["supportsDefaultModel"], true);
        assert_eq!(got["capabilities"]["supportsGlobalThinking"], true);
        assert_eq!(got["capabilities"]["supportsPerModelThinking"], true);
        assert_eq!(
            got["capabilities"]["thinkingLevels"],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        assert_eq!(got["capabilities"]["supportsSubagentModel"], false);
        assert_eq!(got["capabilities"]["supportsSubagentThinking"], false);
        assert_eq!(got["capabilities"]["supportsAutoCompactToggle"], false);
        assert_eq!(got["capabilities"]["supportsAutoCompactTrigger"], true);
        assert_eq!(got["capabilities"]["supportsPerModelCompact"], false);
        assert_eq!(got["capabilities"]["supportsKeepRecentTokens"], false);
        assert!(got["capabilities"]["note"]
            .as_str()
            .unwrap()
            .contains(".codinghub-env"));
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gemini-4-neon"));
        assert!(ids.contains(&"claude-sonnet-5-5"));
        assert!(ids.contains(&"gpt-oss-120b"));
        // 只读回显：副号目录 settings.json（宿主种子复制）已有 model 键。
        assert_eq!(got["runtimeSettings"]["defaultModel"], "seed-host-model");

        // 副号 .codinghub-env 预置合法值 → 只读回显 trigger tokens。
        fs::write(
            sub_app.join(".codinghub-env"),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=15000\n",
        )
        .unwrap();
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["autoCompactTriggerTokens"], 15_000);

        // PUT：直接落盘到副号自身目录，保留 theme / permissions / trustedWorkspaces。
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","defaultThinkingLevel":"high","modelThinkingLevels":{"gemini-2.5-pro":"low"},"autoCompactTriggerTokens":20000}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["model"], "claude-sonnet-4-5");
        assert_eq!(settings["effort"], "high");
        assert_eq!(settings["effortByBase"]["gemini-2.5-pro"], "low");
        assert_eq!(settings["theme"], "dark");
        assert_eq!(settings["permissions"]["allow"][0], "Read");
        assert_eq!(settings["trustedWorkspaces"][0], "/proj/a");
        assert_eq!(
            fs::read_to_string(sub_app.join(".codinghub-env")).unwrap(),
            "AGY_CLI_AUTO_COMPACT_OVERRIDE=20000\n"
        );

        // 校验门：非法档位 / 低于下限 → 400 且文件不变。
        for bad in [
            r#"{"defaultThinkingLevel":"ultra"}"#,
            r#"{"autoCompactTriggerTokens":5000}"#,
            r#"{"modelThinkingLevels":{"m":"bogus"}}"#,
        ] {
            let (code, _) = http_req(
                addr,
                "PUT",
                &format!("/api/v1/profiles/{sub_pid}/runtime-settings"),
                Some("top-secret"),
                Some(bad),
            )
            .await;
            assert_eq!(code, 400, "bad={bad}");
        }
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["model"], "claude-sonnet-4-5");

        // 主号卡 PUT 不同值 → 落盘宿主目录；副号文件原样（两卡互不串扰）。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{host_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"gemini-2.5-pro","defaultThinkingLevel":"medium"}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let host_settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(host_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(host_settings["model"], "gemini-2.5-pro");
        assert_eq!(host_settings["effort"], "medium");
        assert!(!host_app.join(".codinghub-env").exists());
        let sub_settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(sub_app.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(sub_settings["model"], "claude-sonnet-4-5");
        assert_eq!(sub_settings["effort"], "high");
    }

    // 035 S2：监控管理路由 —— 响应字段与 AgyQuotaMonitorSession 1:1
    // （camelCase，勿增减），独立 tmux socket 隔离（绝不触碰宿主真实会话），
    // 未登录卡重启直接返回状态条目（不拉起、零网络），旧版卡 unavailable，
    // 不存在的卡 404。
    #[tokio::test]
    async fn agy_quota_monitor_routes_field_contract() {
        let tmp = tempdir().unwrap();
        let _sock = scoped_env(
            crate::agy_quota_daemon::socket_env_test_lock(),
            "AGENT_PANEL_AGY_TMUX_SOCKET",
            "codinghub-quota-route-test",
        );
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".gemini").join("antigravity-cli")).unwrap();

        // 副号卡（目录存在但未登录）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号B","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let sub_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_card["profile"]["id"].as_str().unwrap().to_string();

        // 旧版卡（无 AGY_ACCOUNT_HOME）→ unavailable。
        state
            .db
            .insert_profile(&s2_legacy_row(
                "agy-legacy",
                AgentKind::Antigravity,
                AuthKind::OAuth,
                &SecretPayload::default(),
                &state.crypto,
            ))
            .unwrap();

        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/instances/agy-quota-monitors",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 2);
        let allowed = [
            "profileId",
            "profileName",
            "accountEmail",
            "accountHome",
            "isHostDefault",
            "isActiveDefault",
            "tmuxSocket",
            "tmuxSession",
            "tmuxWindow",
            "tmuxPane",
            "loggedIn",
            "alive",
            "pid",
            "status",
            "lastError",
        ];
        let required = [
            "profileId",
            "profileName",
            "accountHome",
            "isHostDefault",
            "isActiveDefault",
            "tmuxSocket",
            "tmuxSession",
            "tmuxWindow",
            "loggedIn",
            "alive",
            "status",
        ];
        for entry in &list {
            for key in required {
                assert!(entry.get(key).is_some(), "missing {key}: {entry}");
            }
            for key in entry.as_object().unwrap().keys() {
                assert!(allowed.contains(&key.as_str()), "unexpected key {key}");
            }
            // 064 S1（D-018）：tmuxSocket 必须等于四级树共享私有 socket
            //（tmux_socket()；单测下经旧环境变量隔离）。
            assert_eq!(
                entry["tmuxSocket"],
                crate::agy_quota_daemon::tmux_socket(),
                "tmuxSocket 必须等于共享私有 socket"
            );
            // 四级坐标：session=quota、window=agy 恒定；pane 可选（未建 pane
            // 时缺省，出现时必须为字符串）。
            assert_eq!(entry["tmuxSession"], "quota");
            assert_eq!(entry["tmuxWindow"], "agy");
            assert!(
                entry.get("tmuxPane").is_none_or(|v| v.is_string()),
                "tmuxPane 出现时必须为 pane id 字符串: {entry}"
            );
        }
        let by_id = |list: &Vec<serde_json::Value>, id: &str| {
            list.iter()
                .find(|e| e["profileId"] == id)
                .cloned()
                .unwrap_or_else(|| panic!("entry {id} missing"))
        };
        let sub = by_id(&list, &sub_pid);
        assert_eq!(sub["status"], "not_logged_in");
        assert_eq!(sub["loggedIn"], false);
        assert_eq!(sub["alive"], false);
        assert_eq!(sub["isHostDefault"], false);
        assert!(std::path::Path::new(sub["accountHome"].as_str().unwrap())
            .starts_with(state.config.antigravity_accounts_dir()));
        let legacy = by_id(&list, "agy-legacy");
        // 064 S1（D-018）：两张不同 Agy 卡共用同一 CodingHub 私有 socket，且
        // 均具备 tmuxWindow/tmuxPane 契约（tmuxPane 未建 pane 时可选缺省）。
        assert_eq!(sub["tmuxSocket"], legacy["tmuxSocket"],
            "两张不同 Agy 卡必须共用同一 tmuxSocket：{} vs {}",
            sub["tmuxSocket"], legacy["tmuxSocket"]);
        assert_eq!(sub["tmuxSocket"], crate::agy_quota_daemon::tmux_socket());
        assert_eq!(sub["tmuxWindow"], "agy");
        assert_eq!(legacy["tmuxWindow"], "agy");
        assert_eq!(legacy["status"], "unavailable");
        assert!(legacy["lastError"]
            .as_str()
            .unwrap()
            .contains("AGY_ACCOUNT_HOME"));
        assert_eq!(legacy["accountHome"], "");

        // 重启未登录卡：直接返回当前状态条目（不拉起、零网络）。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/instances/agy-quota-monitors/{sub_pid}/restart"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let restarted: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(restarted["profileId"], sub_pid);
        assert_eq!(restarted["status"], "not_logged_in");
        for key in required {
            assert!(restarted.get(key).is_some(), "missing {key}: {restarted}");
        }

        // 不存在的卡 → 404。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/instances/agy-quota-monitors/no-such-card/restart",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 404, "{body}");
        assert!(body.contains("不存在"));
    }

    // 064 S1 AT2：删卡四步序集成验证 —— 删卡后 tmux-quota-roster.json 中该
    // 账号已被摘除（begin_profile_deletion 先摘名单 → 杀 pane → /proc 检查
    // → 删目录与 DB），无关条目保留。socket 经旧环境变量隔离（共享测试锁），
    // 全程零碰真实 codinghub / codinghub-quota-* tmux socket。
    #[tokio::test]
    async fn api_stage064_quota_roster_deletion_removes_before_stop() {
        use crate::agy_quota_daemon::{QuotaRosterEntry, QuotaRosterFile};
        let tmp = tempdir().unwrap();
        let _sock = scoped_env(
            crate::agy_quota_daemon::socket_env_test_lock(),
            "AGENT_PANEL_AGY_TMUX_SOCKET",
            "codinghub-quota-roster-del-test",
        );
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".gemini").join("antigravity-cli")).unwrap();

        // 副号卡（isolated）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"删卡副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = card["profile"]["id"].as_str().unwrap().to_string();
        let account_home = card["accountHome"].as_str().unwrap().to_string();

        // 预置热更新名单：含该卡 + 一条无关哨兵条目。
        let roster = QuotaRosterFile {
            version: 1,
            updated_at: "2026-11-29T00:00:00+00:00".to_string(),
            accounts: vec![
                QuotaRosterEntry {
                    agent: "antigravity".to_string(),
                    profile_id: pid.clone(),
                    id8: crate::agy_quota_daemon::profile_id8(&pid),
                    account_home,
                    is_host_default: false,
                    enabled: true,
                },
                QuotaRosterEntry {
                    agent: "antigravity".to_string(),
                    profile_id: "other-card".to_string(),
                    id8: "othercar".to_string(),
                    account_home: "/tmp/other".to_string(),
                    is_host_default: false,
                    enabled: false,
                },
            ],
        };
        crate::agy_quota_daemon::save_quota_roster(&state.config.data_dir, &roster).unwrap();

        // 删卡（四步序：摘名单 → 杀 pane → /proc 检查 → 删目录与 DB）。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");

        // 名单中该账号已被摘除，无关条目保留。
        let after = crate::agy_quota_daemon::load_quota_roster(&state.config.data_dir);
        assert!(
            after.accounts.iter().all(|e| e.profile_id != pid),
            "删卡后名单必须已摘除该账号: {:?}",
            after.accounts
        );
        assert!(
            after.accounts.iter().any(|e| e.profile_id == "other-card"),
            "无关条目必须保留: {:?}",
            after.accounts
        );
    }

    // 035 S2：`agy models` 实时拉模 —— mock 二进制（AGENT_PANEL_AGY_MODELS_BIN）
    // 保证单测绝不真实拉起原版 agy / 零外部网络；验证过滤提示行 / 去重 /
    // tab 展示名 / argv 仅 `models`（零 `-p`）/ 失败回落内置列表并附 warning。
    #[cfg(unix)]
    #[tokio::test]
    async fn agy_refresh_models_mock_never_launches_real_agy() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let mock_bin = tmp.path().join("mock-agy.sh");
        let args_path = tmp.path().join("mock-agy-args.txt");
        fs::write(
            &mock_bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf 'Fetching available models...\\ngemini-3.1-pro-high\\tGemini 3.1 Pro (High)\\ngemini-2.5-pro\\tGemini 2.5 Pro\\nclaude-sonnet-4-5\\tClaude Sonnet 4.5\\nclaude-sonnet-4-5\\tDup Should Skip\\n'\n",
                args_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();
        let mock_path = mock_bin.display().to_string();
        let _bin = scoped_env(&AGY_MODELS_BIN_LOCK, "AGENT_PANEL_AGY_MODELS_BIN", &mock_path);
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".gemini").join("antigravity-cli")).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号C","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = card["profile"]["id"].as_str().unwrap().to_string();

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "agy-cli-models");
        assert!(res["warning"].is_null());
        let models = res["models"].as_array().unwrap();
        let ids: Vec<&str> = models
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            vec!["gemini-3.1-pro", "gemini-2.5-pro", "claude-sonnet-4-5"]
        );
        assert_eq!(models[0]["name"], "Gemini 3.1 Pro");
        assert_eq!(models[0]["reasoningLevels"], json!(["high"]));
        assert!(state.config.antigravity_accounts_dir().exists());
        // argv 逐项核对：仅 `models`，零 `-p` / `--print`。
        let argv = fs::read_to_string(&args_path).unwrap();
        assert_eq!(argv, "models\n");
        assert!(!argv.contains("-p"));
        assert!(!argv.contains("--print"));

        // mock 失败（非零退出）→ 回落内置精选列表 + warning，绝不 500。
        fs::write(&mock_bin, "#!/bin/sh\nexit 3\n").unwrap();
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/runtime-settings/refresh-models"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let res: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(res["source"], "builtin");
        assert!(res["warning"].as_str().unwrap().contains("探测失败"));
        let ids: Vec<&str> = res["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"gemini-4-neon"));
        assert!(ids.contains(&"gpt-oss-120b"));
    }

    // 033 S2：D-015 合规账号目录全链路 —— 新建（零 token 入库、目录骨架）、
    // 激活（只写指针 + 零备份零写宿主）、检查（读账号目录）、删除（副号清目录
    // + 清指针，主号绝不删 user_home）。
    #[tokio::test]
    async fn antigravity_accounts_create_activate_check_delete_lifecycle() {
        let tmp = tempdir().unwrap();
        // 064 S1 隔离守卫：删卡会触发 stop_monitor_session（quota:agy 盘点），
        // 必须用隔离 socket，绝不触碰宿主机真实 -L codinghub socket。
        let _sock = scoped_env(
            crate::agy_quota_daemon::socket_env_test_lock(),
            "AGENT_PANEL_AGY_TMUX_SOCKET",
            "codinghub-quota-agy-lifecycle-test",
        );
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 宿主主号已有 settings.json（验证副号骨架「复制一次」来源）。
        let host_app = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#,
        )
        .unwrap();

        // 1. 新建主号卡：零 token 入库，哨兵绑定。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host-default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host-default failed: {body}");
        let host_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        // 契约 AT2：响应体含 profile / accountHome / loginCommand / isHostDefault。
        let host_pid = host_card["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(host_card["isHostDefault"], true);
        assert_eq!(
            host_card["accountHome"].as_str().unwrap(),
            home.display().to_string()
        );
        assert!(host_card["loginCommand"]
            .as_str()
            .unwrap()
            .ends_with("agy"));

        // 2. 新建副号卡：账号目录骨架创建于 antigravity_accounts_dir 下。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号A","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated failed: {body}");
        let sub_card: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_card["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(sub_card["isHostDefault"], false);

        // 零 token 入库：解密 payload，files 必须为空，仅记录账号目录绑定。
        let sub_row = state.db.get_profile(&sub_pid).unwrap().unwrap();
        let cipher = std::str::from_utf8(&sub_row.encrypted_payload).unwrap();
        let payload: SecretPayload = state.crypto.decrypt_json(cipher).unwrap();
        assert!(payload.files.is_empty());
        let bound_home = payload
            .extra_env
            .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
            .unwrap()
            .clone();
        let accounts_root = state.config.antigravity_accounts_dir();
        assert!(std::path::PathBuf::from(&bound_home).starts_with(&accounts_root));
        let account_app = std::path::PathBuf::from(&bound_home).join(".gemini/antigravity-cli");
        // settings.json 是实文件（从宿主复制一次，永不软链）。
        #[cfg(unix)]
        {
            let meta = fs::symlink_metadata(account_app.join("settings.json")).unwrap();
            assert!(!meta.file_type().is_symlink());
        }
        assert_eq!(
            fs::read_to_string(account_app.join("settings.json")).unwrap(),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#
        );

        // 3. 非法 mode → 400（错误文案主规范写 host_default）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"x","mode":"legacy"}"#),
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("host_default"), "got: {body}");

        // 4. 激活副号：只写指针，backupId 为 null，零写宿主。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate isolated failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["activated"], true);
        assert!(activated["backupId"].is_null());
        assert_eq!(activated["defaultHome"].as_str().unwrap(), bound_home);
        let pointer = state.config.antigravity_default_home_file();
        assert_eq!(fs::read_to_string(&pointer).unwrap().trim(), bound_home);
        assert!(!host_app.join("antigravity-oauth-token").exists());

        // 5. 检查副号（未登录）→ error + 登录引导，纯本地零网络。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error");
        assert!(check["message"].as_str().unwrap().contains("登录"));

        // 6. 删除副号：目录 + 指针清除，宿主文件原样。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{sub_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete isolated failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], true);
        assert!(!std::path::PathBuf::from(&bound_home).exists());
        assert!(!pointer.exists());
        assert!(host_app.join("settings.json").exists());

        // 7. 主号激活 → 指针指向 user_home；删主号绝不删 user_home。
        let (code, _) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            fs::read_to_string(&pointer).unwrap().trim(),
            home.display().to_string()
        );
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{host_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete host-default failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], false);
        assert!(home.exists(), "host HOME must never be deleted");
    }

    // 033 返工（C012 #1/#2/#3 回归）：真实生产嵌套布局（data_dir =
    // user_home/.agent-panel，副号目录天然位于 user_home 内部）下的契约主规范
    // mode 值 host_default 与 isolated 全链路 check → activate → delete；
    // 响应体精确含 profile.id / accountHome / loginCommand / isHostDefault。
    #[tokio::test]
    async fn antigravity_accounts_nested_layout_host_default_and_isolated_end_to_end() {
        let tmp = tempdir().unwrap();
        // 064 S1 隔离守卫：同上，删卡路径绝不触碰真实 -L codinghub socket。
        let _sock = scoped_env(
            crate::agy_quota_daemon::socket_env_test_lock(),
            "AGENT_PANEL_AGY_TMUX_SOCKET",
            "codinghub-quota-agy-nested-test",
        );
        let (addr, state) = agy_nested_test_app(&tmp).await;
        let home = tmp.path().join("home");

        // 真实嵌套布局铁证：data_dir 必须是 user_home/.agent-panel（非平级临时目录）。
        assert_eq!(state.config.data_dir, home.join(".agent-panel"));
        assert!(state.config.data_dir.starts_with(&home));
        assert_eq!(state.config.user_home, home);

        // 宿主已有 settings.json（副号骨架「复制一次」来源）。
        let host_app = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&host_app).unwrap();
        fs::write(
            host_app.join("settings.json"),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#,
        )
        .unwrap();

        // 1. 契约主规范 mode = "host_default"（下划线）：主号卡，零 token 入库。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"主号","mode":"host_default"}"#),
        )
        .await;
        assert_eq!(code, 201, "create host_default failed: {body}");
        let host_resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        let host_pid = host_resp["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(host_resp["isHostDefault"], true);
        assert_eq!(
            host_resp["accountHome"].as_str().unwrap(),
            home.display().to_string()
        );
        let host_login = host_resp["loginCommand"].as_str().unwrap();
        assert!(host_login.ends_with("agy"));
        assert!(!host_login.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
        let host_row = state.db.get_profile(&host_pid).unwrap().unwrap();
        let host_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&host_row.encrypted_payload).unwrap())
            .unwrap();
        assert!(host_payload.files.is_empty());
        assert_eq!(
            host_payload
                .extra_env
                .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
                .unwrap(),
            crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL
        );

        // 2. 契约主规范 mode = "isolated"：副号卡，目录在 <data_dir>/antigravity-accounts/ 下。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "create isolated failed: {body}");
        let sub_resp: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sub_pid = sub_resp["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(sub_resp["isHostDefault"], false);
        let accounts_root = state.config.antigravity_accounts_dir();
        assert!(accounts_root.starts_with(&state.config.data_dir));
        let account_home = sub_resp["accountHome"]
            .as_str()
            .unwrap()
            .to_string();
        let account_home_path = std::path::PathBuf::from(&account_home);
        assert!(account_home_path.starts_with(&accounts_root));
        assert!(account_home_path.starts_with(&home), "副号目录天然位于 user_home 内");
        // 目录骨架已在嵌套布局下建成（上轮误拦回归点）。
        assert!(account_home_path.join(".gemini/antigravity-cli").is_dir());
        #[cfg(unix)]
        {
            let meta = fs::symlink_metadata(
                account_home_path
                    .join(".gemini/antigravity-cli")
                    .join("settings.json"),
            )
            .unwrap();
            assert!(!meta.file_type().is_symlink());
        }
        assert_eq!(
            fs::read_to_string(
                account_home_path
                    .join(".gemini/antigravity-cli")
                    .join("settings.json")
            )
            .unwrap(),
            r#"{"theme":"light","toolPermission":"always-proceed"}"#
        );
        let sub_login = sub_resp["loginCommand"].as_str().unwrap();
        assert!(sub_login.ends_with("agy"));
        assert!(sub_login.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
        let sub_row = state.db.get_profile(&sub_pid).unwrap().unwrap();
        let sub_payload: SecretPayload = state
            .crypto
            .decrypt_json(std::str::from_utf8(&sub_row.encrypted_payload).unwrap())
            .unwrap();
        assert!(sub_payload.files.is_empty());
        assert_eq!(
            sub_payload
                .extra_env
                .get(crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV)
                .unwrap(),
            &account_home
        );

        // 3. check 副号（未登录）→ error + 登录引导，纯本地零网络。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["status"], "error");
        assert_eq!(check["details"]["homeScope"], "isolated");
        assert!(check["message"].as_str().unwrap().contains("登录"));

        // 4. activate 副号 → 只写指针，defaultHome = 副号目录。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{sub_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate isolated failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["activated"], true);
        assert!(activated["backupId"].is_null());
        assert_eq!(activated["defaultHome"], account_home);
        let pointer = state.config.antigravity_default_home_file();
        assert_eq!(fs::read_to_string(&pointer).unwrap().trim(), account_home);

        // 5. delete 副号 → 目录消失、指针清除、宿主文件原样。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{sub_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete isolated failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], true);
        assert!(!account_home_path.exists());
        assert!(!pointer.exists());
        assert!(host_app.join("settings.json").exists());

        // 6. 主号 check（读宿主 HOME，零拷贝）→ activate 主号 → 指针指向
        // user_home → delete 主号 → user_home 完好。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/check"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let check: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(check["details"]["homeScope"], "host-default");
        assert_eq!(
            check["details"]["accountHome"],
            home.display().to_string()
        );

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{host_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate host failed: {body}");
        assert_eq!(
            fs::read_to_string(&pointer).unwrap().trim(),
            home.display().to_string()
        );
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/profiles/{host_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete host failed: {body}");
        let del: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(del["removedAccountHome"], false);
        assert!(home.exists(), "host HOME must never be deleted");
        assert!(host_app.join("settings.json").exists());
    }

    // 033 S2：旧版拷贝式凭据卡（无 AGY_ACCOUNT_HOME）激活/检查被拒（400 引导重建）。
    #[tokio::test]
    async fn antigravity_legacy_copy_card_activation_is_rejected() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;

        let legacy_row = s2_legacy_row(
            "agy-legacy",
            AgentKind::Antigravity,
            AuthKind::OAuth,
            &SecretPayload::default(),
            &state.crypto,
        );
        state.db.insert_profile(&legacy_row).unwrap();

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/agy-legacy/activate",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400, "legacy activation must be rejected: {body}");
        assert!(body.contains("AGY_ACCOUNT_HOME"));

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/agy-legacy/check",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 400);
        assert!(body.contains("AGY_ACCOUNT_HOME"));
    }

    // 033 S2：登录终端 —— 以该账号 env 在 cwd=user_home 拉起交互 agy。
    #[tokio::test]
    async fn antigravity_login_terminal_launches_account_bound_agy() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();

        let sock_path = tmp.path().join("herdr-agy-login.sock");
        let unix_listener = UnixListener::bind(&sock_path).unwrap();
        let mock_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = unix_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "address": "t9",
                            "name": req["params"]["name"],
                            "labels": req["params"]["labels"],
                            "argv": req["params"]["argv"],
                            "cwd": req["params"]["cwd"],
                            "state": "live",
                            "status": { "state": "idle" },
                            "turn": 0
                        }
                    });
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                });
            }
        });

        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            Some("top-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, sock_path);
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });

        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles/antigravity/accounts",
            Some("top-secret"),
            Some(r#"{"name":"副号Login","mode":"isolated"}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["profile"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["isHostDefault"], false);
        assert!(created["accountHome"]
            .as_str()
            .unwrap()
            .starts_with(data.join("antigravity-accounts").to_string_lossy().as_ref()));

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/antigravity/login-terminal"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "login-terminal failed: {body}");
        let view: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(view["address"], "t9");
        assert_eq!(view["isHostDefault"], false);
        // 契约 AT2：`terminal` 与 `address` 同值，并回带 accountHome。
        assert_eq!(view["terminal"], "t9");
        assert_eq!(view["terminal"], view["address"]);
        let accounts_root = data.join("antigravity-accounts");
        assert!(view["defaultHome"]
            .as_str()
            .unwrap()
            .starts_with(accounts_root.to_string_lossy().as_ref()));
        assert_eq!(view["accountHome"], view["defaultHome"]);
        assert!(view["accountHome"]
            .as_str()
            .unwrap()
            .starts_with(accounts_root.to_string_lossy().as_ref()));
        let cmd = view["loginCommand"].as_str().unwrap();
        assert!(cmd.contains("agy"));
        assert!(cmd.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE='1'"));

        mock_server.abort();
    }

    // 028 S2 ①：Codex & Pi API 卡 enabledModels 双向增删同步——PUT /runtime-settings
    // 以 enabledModels 为权威（保留 1 个、删掉 1 个、新增 1 个，新模型设 "max"）：
    // DB encrypted_payload 字节不变；GET /profiles/{id} 的 codexModelConfigs /
    // piModelConfigs 精确投影（原扩展字段保留、新条目补标准对象、已删条目消失）；
    // 已激活卡宿主机 agent-panel-model-catalog.json / models.json 同步增删且
    // apiKey / auth.json 未变。
    #[tokio::test]
    async fn codex_and_pi_api_card_enabled_models_bidirectional_sync() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");

        // Codex 卡：2 个模型（m-keep 带扩展字段，m-drop-1 待删）+ 独立默认模型。
        let codex_create = json!({
            "agent": "codex",
            "name": "Codex Enabled",
            "apiKey": "sk-codex-enabled-01",
            "baseUrl": "https://codex-relay.test/v1",
            "model": "m-default",
            "providerOptions": {
                "codexModelConfigs": "[{\"id\":\"m-keep\",\"displayName\":\"Keep Model\",\"contextWindow\":400000,\"input\":[\"text\",\"image\"]},{\"id\":\"m-drop-1\",\"contextWindow\":100000}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&codex_create),
        )
        .await;
        assert_eq!(code, 201, "codex create failed: {body}");
        assert!(!body.contains("sk-codex-enabled-01"));
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let codex_pid = created["id"].as_str().unwrap().to_string();
        // 创建即提取：enabledModels = configs 顺序 + 回落默认模型。
        let enabled_ids: Vec<&str> = created["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(enabled_ids, vec!["m-keep", "m-drop-1", "m-default"]);

        // Pi 卡：同样 2 个模型（pi-keep 带 compat/maxTokens，pi-drop-1 待删）。
        let pi_create = json!({
            "agent": "pi",
            "name": "Pi Enabled",
            "apiKey": "sk-pi-enabled-0001",
            "baseUrl": "https://pi-relay.test/v1",
            "model": "pi-default",
            "providerOptions": {
                "piModelConfigs": "[{\"id\":\"pi-keep\",\"name\":\"Pi Keep\",\"compat\":{\"skipCheck\":true},\"maxTokens\":8192},{\"id\":\"pi-drop-1\",\"name\":\"Pi Drop\"}]"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&pi_create),
        )
        .await;
        assert_eq!(code, 201, "pi create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi_pid = created["id"].as_str().unwrap().to_string();
        let enabled_ids: Vec<&str> = created["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(enabled_ids, vec!["pi-keep", "pi-drop-1", "pi-default"]);

        // 激活两张卡（各自 agent 的 active default），宿主文件由鉴权通道创建。
        for pid in [&codex_pid, &pi_pid] {
            let (code, body) = http_req(
                addr,
                "POST",
                &format!("/api/v1/profiles/{pid}/activate"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200, "activate {pid} failed: {body}");
        }

        // 快照：encrypted_payload 字节 + auth.json 字节。
        let codex_payload_before = db_assert
            .get_profile(&codex_pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let pi_payload_before = db_assert
            .get_profile(&pi_pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;
        let codex_auth_before = fs::read(home.join(".codex/auth.json")).unwrap();
        let pi_auth_before = fs::read(home.join(".pi/agent/auth.json")).unwrap();

        // PUT /runtime-settings：传入 3 个模型 = 保留 m-keep（+默认 m-default）、
        // 删掉 m-drop-1、新增 m-new，并给新模型设 "max" 思考等级。
        let codex_put = json!({
            "defaultModel": "m-default",
            "enabledModels": [
                {"id": "m-default", "contextWindow": 128000},
                {"id": "m-keep"},
                {"id": "m-new", "name": "New Model", "contextWindow": 256000,
                 "reasoningLevels": ["low", "medium", "high", "xhigh", "max"]}
            ],
            "modelThinkingLevels": {"m-new": "max"}
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{codex_pid}/runtime-settings"),
            Some("top-secret"),
            Some(&codex_put),
        )
        .await;
        assert_eq!(code, 200, "codex put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let put_ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(put_ids, vec!["m-default", "m-keep", "m-new"]);

        // Pi PUT：保留 pi-keep（+默认 pi-default）、删掉 pi-drop-1、新增 pi-new。
        let pi_put = json!({
            "defaultModel": "pi-default",
            "enabledModels": [
                {"id": "pi-default"},
                {"id": "pi-keep"},
                {"id": "pi-new", "name": "Pi New", "contextWindow": 200000}
            ]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(&pi_put),
        )
        .await;
        assert_eq!(code, 200, "pi put failed: {body}");

        // ① AT2 红线：两张卡的 encrypted_payload 字节完全不变。
        assert_eq!(
            db_assert.get_profile(&codex_pid).unwrap().unwrap().encrypted_payload,
            codex_payload_before
        );
        assert_eq!(
            db_assert.get_profile(&pi_pid).unwrap().unwrap().encrypted_payload,
            pi_payload_before
        );

        // ② GET /profiles/{id}：codexModelConfigs 精确投影——保留条目原对象、
        // 新增条目补标准对象（m-new 带 max 档位）、已删条目消失。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{codex_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "codex detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        let configs: serde_json::Value = serde_json::from_str(
            detail["providerOptions"]["codexModelConfigs"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            configs,
            json!([
                {"id": "m-default", "contextWindow": 128000},
                {"id": "m-keep", "displayName": "Keep Model", "contextWindow": 400000,
                 "input": ["text", "image"]},
                {"id": "m-new", "displayName": "New Model", "contextWindow": 256000,
                 "reasoningLevels": ["low", "medium", "high", "xhigh", "max"],
                 "defaultReasoningLevel": "max"}
            ])
        );

        // Pi 视图：pi-keep 原扩展字段（compat/maxTokens）未丢，pi-drop-1 消失。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        let configs: serde_json::Value = serde_json::from_str(
            detail["providerOptions"]["piModelConfigs"].as_str().unwrap(),
        )
        .unwrap();
        assert_eq!(
            configs,
            json!([
                {"id": "pi-default", "name": "pi-default", "reasoning": true,
                 "input": ["text"]},
                {"id": "pi-keep", "name": "Pi Keep", "compat": {"skipCheck": true},
                 "maxTokens": 8192},
                {"id": "pi-new", "name": "Pi New", "reasoning": true,
                 "input": ["text"], "contextWindow": 200000}
            ])
        );

        // GET /runtime-settings：ApiKey 卡的 availableModels = 持久化快照。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{codex_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "codex runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = got["availableModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["m-default", "m-keep", "m-new"]);

        // ③ 已激活：Codex 宿主 catalog 同步增删（m-keep 原条目字段保留、m-new
        // 补 canonical 条目并带 max 档位、m-drop-1 消失），auth.json 未变。
        let catalog: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".codex/agent-panel-model-catalog.json")).unwrap(),
        )
        .unwrap();
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, vec!["m-default", "m-keep", "m-new"]);
        let keep = &catalog["models"][1];
        assert_eq!(keep["display_name"], "Keep Model");
        assert_eq!(keep["context_window"], 400_000);
        assert_eq!(keep["input_modalities"], json!(["text", "image"]));
        assert_eq!(catalog["models"][2]["default_reasoning_level"], "max");
        assert_eq!(fs::read(home.join(".codex/auth.json")).unwrap(), codex_auth_before);

        // Pi 宿主 models.json：models 数组同步增删，apiKey/baseUrl/api 未变，
        // auth.json 未变。
        let models_json: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".pi/agent/models.json")).unwrap(),
        )
        .unwrap();
        let provider = &models_json["providers"]["custom"];
        let ids: Vec<&str> = provider["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["pi-default", "pi-keep", "pi-new"]);
        let keep = &provider["models"][1];
        assert_eq!(keep["compat"]["skipCheck"], true);
        assert_eq!(keep["maxTokens"], 8192);
        assert_eq!(provider["apiKey"], "sk-pi-enabled-0001");
        assert_eq!(provider["baseUrl"], "https://pi-relay.test/v1");
        assert_eq!(fs::read(home.join(".pi/agent/auth.json")).unwrap(), pi_auth_before);
    }

    // Stage-029 S1：多平台 API 卡同步矩阵——视图投影键与前端
    // ProfileFormModal `subagentFieldFor` 逐键一致（Pi/OMP=subagentModel、
    // OpenCode=opencodeSubagentModel、Grok=grokSubagentModel、
    // Claude=claudeSubagentModel），旧别名 piSubagentModel / 通用键漂移零残留；
    // Stage-049（C033-A）：opencode 收口为官方鉴权（ApiKey 建卡 400）——
    // 其 HTTP 腿的「子代理键漂移」覆盖下沉为 extract/overlay 纯函数断言。
    // PUT /runtime-settings 零碰 encrypted_payload；GET /profiles/{id} 的
    // model 与 providerOptions 完全同步；Claude autoCompactEnabled=false 写
    // env.DISABLE_AUTO_COMPACT=1、true/缺省移除，鉴权文件全程零触碰。
    #[tokio::test]
    async fn multi_platform_api_card_subagent_and_model_sync_has_no_key_drift() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::write(
            home.join(".claude").join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"jwt-keep"}}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"keep@test"}}"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap_or_default();
            let mtime = fs::metadata(p).ok().and_then(|m| m.modified().ok());
            (bytes, mtime)
        };

        // 三张 API 卡：Pi 带旧别名 piSubagentModel，Grok / Claude 干净建卡
        // （stage-049：opencode ApiKey 建卡必须 400，见下方回归固化断言）。
        let mut pids: HashMap<&str, String> = HashMap::new();
        for (agent, name, key, base_url, model, options) in [
            (
                "pi",
                "Pi Drift",
                "sk-pi-drift-00000001",
                "https://pi.test/v1",
                "pi-default-model",
                json!({"piSubagentModel": "stale-pi-alias"}),
            ),
            (
                "grok",
                "Grok Drift",
                "sk-grok-drift-0000001",
                "https://grok.test/v1",
                "grok-default-model",
                json!({}),
            ),
            (
                "claude",
                "Claude Drift",
                "sk-ant-drift-000001",
                "https://relay.test",
                "claude-sonnet-4-5",
                json!({}),
            ),
        ] {
            let create = json!({
                "agent": agent,
                "name": name,
                "apiKey": key,
                "baseUrl": base_url,
                "model": model,
                "providerOptions": options,
            })
            .to_string();
            let (code, body) =
                http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create)).await;
            assert_eq!(code, 201, "create {agent} failed: {body}");
            assert!(!body.contains(key), "{agent} leaked apiKey");
            let created: serde_json::Value = serde_json::from_str(&body).unwrap();
            // 创建即提取：Pi 读旧别名（extract 侧双读保留）。
            if agent == "pi" {
                assert_eq!(
                    created["runtimeSettings"]["subagentModel"],
                    "stale-pi-alias"
                );
            }
            pids.insert(agent, created["id"].as_str().unwrap().to_string());
        }
        let pi_pid = pids.get("pi").unwrap().clone();
        let grok_pid = pids.get("grok").unwrap().clone();
        let claude_pid = pids.get("claude").unwrap().clone();

        let payload_before: HashMap<String, Vec<u8>> = ["pi", "grok", "claude"]
            .iter()
            .map(|a| {
                (
                    a.to_string(),
                    db_assert
                        .get_profile(pids.get(a).unwrap())
                        .unwrap()
                        .unwrap()
                        .encrypted_payload,
                )
            })
            .collect();

        // ① 建卡后首读（PUT 前）：视图已无键漂移。
        for (agent, want_key, want_val) in [("pi", "subagentModel", "stale-pi-alias")] {
            let pid = pids.get(agent).unwrap();
            let (code, body) = http_req(
                addr,
                "GET",
                &format!("/api/v1/profiles/{pid}"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 200, "{agent} detail failed: {body}");
            let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(detail["providerOptions"][want_key], want_val, "{agent}");
            assert!(
                detail["providerOptions"].get("piSubagentModel").is_none(),
                "{agent} legacy alias leaked: {detail}"
            );
        }

        // ② Pi Some 分支：写入前端读取键 subagentModel，旧别名与清位标记不残留。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"pi-default-2","subagentModel":"pi-sub-new"}"#),
        )
        .await;
        assert_eq!(code, 200, "pi put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["model"], "pi-default-2");
        assert_eq!(put["runtimeSettings"]["subagentModel"], "pi-sub-new");
        assert_eq!(
            db_assert.get_profile(&pi_pid).unwrap().unwrap().encrypted_payload,
            payload_before.get("pi").unwrap().as_slice(),
        );
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "pi-default-2");
        assert_eq!(detail["providerOptions"]["subagentModel"], "pi-sub-new");
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());
        assert!(detail["providerOptions"].get("subagentModelClear").is_none());

        // ③ Pi None 分支：清空后通用键与旧别名一并消失，主模型仍同步。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"pi-default-2"}"#),
        )
        .await;
        assert_eq!(code, 200, "pi clear put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "pi detail after clear failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "pi-default-2");
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // ④ Stage-049（C033-A）：opencode 收口为官方鉴权 —— ApiKey 建卡必须 400
        //    （回归固化，对应语义：models.rs supports_api_preset(Opencode)=false）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(
                r#"{"agent":"opencode","name":"Oc Drift","apiKey":"sk-oc-drift-00000001","baseUrl":"https://oc.test/v1","model":"oc-default-model","providerOptions":{"subagentModel":"stale-generic"}}"#,
            ),
        )
        .await;
        assert_eq!(code, 400, "opencode ApiKey 建卡必须被拒: {body}");
        assert!(body.contains("仅支持官方鉴权"), "拒绝文案: {body}");

        // ④' 原opencode HTTP 腿承载的「子代理键漂移」覆盖下沉为纯函数断言
        //    （ApiKey 卡已不可建，extract/overlay 语义零改动）：
        //    ①extract 侧：通用键 subagentModel 仍被提取（漂移零残留语义不变）；
        //    ②overlay 侧：Some 写平台键 opencodeSubagentModel，通用键/清位标记
        //    不残留，主模型单源同步。
        {
            let mut provider_options = HashMap::new();
            provider_options.insert("subagentModel".to_string(), "stale-generic".to_string());
            let payload = SecretPayload {
                api_key: Some("sk-oc-drift-00000001".into()),
                provider_options,
                ..Default::default()
            };
            let extracted = crate::api::profiles::extract_runtime_settings_from_payload(
                AgentKind::Opencode,
                &payload,
            );
            assert_eq!(extracted.subagent_model.as_deref(), Some("stale-generic"));

            let mut view_options = HashMap::new();
            view_options.insert("subagentModel".to_string(), "stale-generic".to_string());
            let mut view_model: Option<String> = Some("oc-default-model".to_string());
            let rt = ProfileRuntimeSettings {
                default_model: Some("oc-default-2".into()),
                subagent_model: Some("oc-sub-new".into()),
                ..Default::default()
            };
            crate::api::profiles::apply_runtime_settings_overlay_to_api_view(
                AgentKind::Opencode,
                &rt,
                &mut view_model,
                &mut view_options,
            );
            assert_eq!(view_model.as_deref(), Some("oc-default-2"));
            assert_eq!(
                view_options
                    .get("opencodeSubagentModel")
                    .map(String::as_str),
                Some("oc-sub-new")
            );
            assert!(!view_options.contains_key("subagentModel"));
            assert!(!view_options.contains_key("subagentModelClear"));
            assert!(!view_options.contains_key("piSubagentModel"));
        }

        // ⑤ Grok：Some 写 grokSubagentModel；None 清空后平台键与通用键都消失。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{grok_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"grok-default-2","subagentModel":"grok-sub-new"}"#),
        )
        .await;
        assert_eq!(code, 200, "grok put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{grok_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "grok detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "grok-default-2");
        assert_eq!(detail["providerOptions"]["grokSubagentModel"], "grok-sub-new");
        assert!(detail["providerOptions"].get("subagentModel").is_none());

        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{grok_pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"grok-default-2"}"#),
        )
        .await;
        assert_eq!(code, 200, "grok clear put failed: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{grok_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "grok detail after clear failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "grok-default-2");
        assert!(detail["providerOptions"].get("grokSubagentModel").is_none());
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // ⑥ Claude：激活后 autoCompactEnabled=false 写 env.DISABLE_AUTO_COMPACT=1。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{claude_pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude activate failed: {body}");
        let creds_before = stamp(&home.join(".claude/.credentials.json"));
        let claude_json_before = stamp(&home.join(".claude.json"));

        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5","autoCompactEnabled":false}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["env"]["DISABLE_AUTO_COMPACT"], "1");
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");
        assert_eq!(settings["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-4-5");
        assert_eq!(settings["env"]["ANTHROPIC_API_KEY"], "sk-ant-drift-000001");

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{claude_pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["model"], "claude-sonnet-4-5");
        assert_eq!(
            detail["providerOptions"]["claudeSubagentModel"],
            "claude-haiku-4-5"
        );
        assert!(detail["providerOptions"].get("subagentModel").is_none());
        assert!(detail["providerOptions"].get("piSubagentModel").is_none());

        // 能力门禁（契约修订 C007）：supportsAutoCompactToggle 保持 false，前端不暴露总开关。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "claude runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["capabilities"]["supportsAutoCompactToggle"], false);
        assert_eq!(got["runtimeSettings"]["autoCompactEnabled"], false);

        // Some(true) → env 标志移除，其余 env 键不动。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5","autoCompactEnabled":true}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put on failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(settings["env"].get("DISABLE_AUTO_COMPACT").is_none());
        assert_eq!(settings["env"]["ANTHROPIC_MODEL"], "claude-sonnet-4-5");

        // 缺省（None）→ 仍保持移除。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{claude_pid}/runtime-settings"),
            Some("top-secret"),
            Some(
                r#"{"defaultModel":"claude-sonnet-4-5","subagentModel":"claude-haiku-4-5"}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "claude put unset failed: {body}");
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(settings["env"].get("DISABLE_AUTO_COMPACT").is_none());

        // ⑦ 终态红线：三张卡 encrypted_payload 字节不变；鉴权文件零触碰。
        for agent in ["pi", "grok", "claude"] {
            assert_eq!(
                db_assert
                    .get_profile(pids.get(agent).unwrap())
                    .unwrap()
                    .unwrap()
                    .encrypted_payload,
                payload_before.get(agent).unwrap().as_slice(),
                "{agent} encrypted_payload drifted"
            );
        }
        assert_eq!(creds_before, stamp(&home.join(".claude/.credentials.json")));
        assert_eq!(claude_json_before, stamp(&home.join(".claude.json")));
    }

    // 028 S2 ②：Claude 逐模型 "max" 且映射槽位零触碰——API 卡 PUT 携带
    // enabledModels 也被忽略/清空（不持久化），modelSettings["glm-4.7"].effortLevel
    // 落盘，GET /profiles/{id} 的 4 个映射槽位与 settings.json 的槽位 env 完全未变。
    #[tokio::test]
    async fn claude_api_card_per_model_max_keeps_four_slots_untouched() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();
        let home = tmp.path().join("home");

        let create_body = json!({
            "agent": "claude",
            "name": "Claude Slots",
            "apiKey": "sk-claude-slots-01",
            "baseUrl": "https://claude-relay.test",
            "model": "claude-sonnet-4-5",
            "providerOptions": {
                "claudeHaikuModel": "haiku-a",
                "claudeSonnetModel": "sonnet-a",
                "claudeOpusModel": "opus-a",
                "claudeFableModel": "fable-a"
            }
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(&create_body),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        // Claude 不参与 enabledModels 同步：创建响应不带该键。
        assert!(created["runtimeSettings"].get("enabledModels").is_none());

        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/profiles/{pid}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate failed: {body}");

        let payload_before = db_assert
            .get_profile(&pid)
            .unwrap()
            .unwrap()
            .encrypted_payload;

        // PUT：额外模型 glm-4.7 设为 "max"；同时携带 enabledModels，Claude 必须
        // 忽略并清空（绝不持久化无意义的快照）。
        let put_body = r#"{"defaultModel":"claude-sonnet-4-5","modelThinkingLevels":{"glm-4.7":"max"},"enabledModels":[{"id":"glm-4.7"}]}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(put["runtimeSettings"]["modelThinkingLevels"]["glm-4.7"], "max");
        assert!(put["runtimeSettings"].get("enabledModels").is_none());

        // 宿主 settings.json：逐模型 max 落盘；4 槽位 env 与激活时完全一致。
        let settings: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["modelSettings"]["glm-4.7"]["effortLevel"], "max");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "haiku-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_SONNET_MODEL"], "sonnet-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_OPUS_MODEL"], "opus-a");
        assert_eq!(settings["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"], "fable-a");

        // AT2：密文字节不变；GET /profiles/{id}：4 个映射槽位完全未变；
        // GET /runtime-settings：存储里没有 enabledModels。
        assert_eq!(
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload,
            payload_before
        );
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(detail["providerOptions"]["claudeHaikuModel"], "haiku-a");
        assert_eq!(detail["providerOptions"]["claudeSonnetModel"], "sonnet-a");
        assert_eq!(detail["providerOptions"]["claudeOpusModel"], "opus-a");
        assert_eq!(detail["providerOptions"]["claudeFableModel"], "fable-a");

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "runtime-settings failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["modelThinkingLevels"]["glm-4.7"], "max");
        assert!(got["runtimeSettings"].get("enabledModels").is_none());
    }

    // 030 S1 R1/R2：API 卡「清空不复活」——PUT /runtime-settings 空配置与
    // PUT /profiles 表单清空都落 `{}`（而非 NULL），list/get 的
    // `runtime_settings.is_none()` 惰性回填门自然短路，旧 payload（仍携
    // gpt-5.1-codex/high）不再把清空值复活；密文字节全程不动（AT2）。
    #[tokio::test]
    async fn api_card_empty_runtime_settings_persist_curly_and_never_resurrect() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "codex",
            "name": "Empty Curly",
            "apiKey": "sk-curly-0001",
            "model": "gpt-5.1-codex",
            "providerOptions": {"codexReasoningEffort": "high"}
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["runtimeSettings"]["defaultModel"], "gpt-5.1-codex");

        let payload_before =
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload;

        // R1 ①：PUT /runtime-settings 空对象 → 落 `{}` 而非 NULL，响应仍带
        // runtimeSettings 键。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some("{}"),
        )
        .await;
        assert_eq!(code, 200, "empty put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(put["runtimeSettings"].is_object(), "empty write keeps the key: {put}");
        assert!(put["runtimeSettings"]["defaultModel"].is_null());
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(
            row.summary.runtime_settings,
            Some(ProfileRuntimeSettings::default())
        );
        assert_eq!(
            db_assert.get_profile(&pid).unwrap().unwrap().encrypted_payload,
            payload_before
        );

        // R1 ②：清空不复活——list / runtime-settings 读到的仍是 `{}`，
        // 惰性回填门不再被 payload 里的旧表单值触发。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200, "list failed: {body}");
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("created profile listed")
            .clone();
        assert!(listed["runtimeSettings"].is_object());
        assert!(listed["runtimeSettings"]["defaultModel"].is_null());
        assert!(listed["runtimeSettings"]["defaultThinkingLevel"].is_null());
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "get failed: {body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(got["runtimeSettings"]["defaultModel"].is_null());

        // R2：PUT /profiles 表单清空（model + providerOptions 全空）→
        // merged 为空也无条件写 `Some({})`，响应与落库一致。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"model":"","providerOptions":{}}"#),
        )
        .await;
        assert_eq!(code, 200, "form clear failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(
            updated["runtimeSettings"].is_object(),
            "form-cleared card keeps runtimeSettings: {updated}"
        );
        assert!(updated["runtimeSettings"]["defaultModel"].is_null());
        let row = db_assert.get_profile(&pid).unwrap().unwrap();
        assert_eq!(
            row.summary.runtime_settings,
            Some(ProfileRuntimeSettings::default())
        );
        assert!(row.summary.model.is_none());
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: serde_json::Value = serde_json::from_str(&body).unwrap();
        let listed = list
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pid.as_str())
            .expect("listed after form clear");
        assert!(listed["runtimeSettings"].is_object());
        assert!(listed["runtimeSettings"]["defaultModel"].is_null());
    }

    // 030 S1 R3：Claude Compact Clear——`claudeAutoCompactWindowClear=true`
    // 在 merge 中清空持久化窗口（与窗口值同现时清除优先），临时键在落盘前
    // 剔除（密文 payload 不含）、视图也永不回显。
    #[tokio::test]
    async fn claude_compact_clear_flag_clears_window_and_never_persists() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let db_assert = state.db.clone();

        let create_body = json!({
            "agent": "claude",
            "name": "Compact Clear",
            "apiKey": "sk-clr-0001",
            "model": "glm-5.4",
            "providerOptions": {
                "claudeAutoCompactWindow": "600000",
                "claudeSubagentModel": "claude-haiku-4-5"
            }
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["runtimeSettings"]["autoCompactTriggerTokens"], 600_000);

        // ① 仅清除标记（无窗口值键）→ 窗口被清空。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"providerOptions":{"claudeAutoCompactWindowClear":"true"}}"#),
        )
        .await;
        assert_eq!(code, 200, "clear put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(updated["runtimeSettings"]["autoCompactTriggerTokens"].is_null());

        // 临时键不落盘：解密 payload 直查 provider_options。
        let payload: SecretPayload = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            let encoded = std::str::from_utf8(&row.encrypted_payload).unwrap();
            state.crypto.decrypt_json(encoded).unwrap()
        };
        assert!(!payload
            .provider_options
            .contains_key("claudeAutoCompactWindowClear"));

        // 视图不回显窗口与清除标记。
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "detail failed: {body}");
        let detail: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(detail["providerOptions"]
            .get("claudeAutoCompactWindow")
            .is_none());
        assert!(detail["providerOptions"]
            .get("claudeAutoCompactWindowClear")
            .is_none());

        // ② 窗口值与清除标记同现 → 清除优先，仍为空。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(
                r#"{"providerOptions":{"claudeAutoCompactWindow":"600000","claudeAutoCompactWindowClear":"true"}}"#,
            ),
        )
        .await;
        assert_eq!(code, 200, "clear-beats-value put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(updated["runtimeSettings"]["autoCompactTriggerTokens"].is_null());
        let payload: SecretPayload = {
            let row = db_assert.get_profile(&pid).unwrap().unwrap();
            let encoded = std::str::from_utf8(&row.encrypted_payload).unwrap();
            state.crypto.decrypt_json(encoded).unwrap()
        };
        assert!(!payload
            .provider_options
            .contains_key("claudeAutoCompactWindowClear"));

        // ③ 无标记地携带低于下限（100000）的窗口 → 提取被丢弃、无清除语义，保持空。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}"),
            Some("top-secret"),
            Some(r#"{"providerOptions":{"claudeAutoCompactWindow":"50000"}}"#),
        )
        .await;
        assert_eq!(code, 200, "below-floor put failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert!(updated["runtimeSettings"]["autoCompactTriggerTokens"].is_null());
    }

    // 030 S1 R4/Y1：表单管辖平台的 ApiKey 卡——主模型缺席 `enabledModels`
    // 时自动补齐到列表尾部（id 不区分大小写去重）；`Some([])` 且无主模型
    // 直接 400，既有配置不被破坏；空列表 + 主模型则被自动补齐救回。
    #[tokio::test]
    async fn default_model_autojoins_enabled_models_and_empty_list_is_400() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;

        let create_body = json!({
            "agent": "codex",
            "name": "Auto Join",
            "apiKey": "sk-auto-0001",
            "model": "gpt-5.1-codex",
            "providerOptions": {
                "codexModelConfigs": "[{\"id\":\"keep-1\",\"defaultReasoningLevel\":\"low\"}]"
            }
        })
        .to_string();
        let (code, body) =
            http_req(addr, "POST", "/api/v1/profiles", Some("top-secret"), Some(&create_body)).await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pid = created["id"].as_str().unwrap().to_string();

        // R4：主模型缺席 → 自动补齐到列表尾部（最小条目：仅 id）。
        let put_body = json!({
            "defaultModel": "brand-new-model",
            "enabledModels": [{"id": "keep-1", "name": "Keep"}]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "auto-join put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1", "brand-new-model"]);
        assert_eq!(
            put["runtimeSettings"]["enabledModels"][1],
            json!({"id": "brand-new-model"})
        );

        // R4：id 不区分大小写命中 → 不重复补齐。
        let put_body = json!({
            "defaultModel": "KEEP-1",
            "enabledModels": [{"id": "keep-1"}]
        })
        .to_string();
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(&put_body),
        )
        .await;
        assert_eq!(code, 200, "case-insensitive put failed: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1"]);

        // Y1：`Some([])` 且无主模型 → 400，既有配置不被破坏。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"enabledModels":[]}"#),
        )
        .await;
        assert_eq!(code, 400, "empty list must be rejected: {body}");
        assert!(body.contains("请至少保留一个启用模型"), "400 message: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultModel"], "KEEP-1");
        let ids: Vec<&str> = got["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["keep-1"]);

        // Y1 对照：空列表 + 主模型 → 自动补齐救回，200 且列表 = [主模型]。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pid}/runtime-settings"),
            Some("top-secret"),
            Some(r#"{"defaultModel":"m-auto","enabledModels":[]}"#),
        )
        .await;
        assert_eq!(code, 200, "empty list + default must heal: {body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        let ids: Vec<&str> = put["runtimeSettings"]["enabledModels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["m-auto"]);
    }
    // ==================== Stage-049：Pi/OMP 全局运行配置 HTTP 集成 ====================

    /// 全局运行配置全链：非 pi/omp 400；提交即接入绝不创建/修改
    /// settings.json（字节+mtime）；GET 候选仅来自 activeProviders 且全限定
    /// id；refresh-models 零未生效厂商；PUT 超 10 → 400；合法 PUT 写
    /// settings.json 且 auth/models 字节+mtime 零触碰 + 备份产生；
    /// rotate-capabilities 严格消费全局配置；OMP 目录与 Pi 物理隔离空态。
    #[tokio::test]
    async fn global_runtime_settings_http_flow_create_attaches_and_never_touches_settings() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let agent_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("settings.json"),
            r#"{"defaultProvider":"zai-coding-cn","defaultModel":"glm-5.4","theme":"dark"}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("auth.json"),
            r#"{"zai-coding-cn":{"type":"api_key","key":"sk-old-zai"}}"#,
        )
        .unwrap();
        fs::write(
            agent_dir.join("models.json"),
            r#"{"providers":{"zai-coding-cn":{"baseUrl":"https://x","apiKey":"old","models":[{"id":"glm-5.4"},{"id":"glm-5.3"}]},"kimi-coding":{"baseUrl":"https://y","apiKey":"k","models":[{"id":"kimi-k3"}]}}}"#,
        )
        .unwrap();
        // I-072③ 端到端实证基座：Pi 1.6.0 真实同构 models-store.json（候选
        // 权威来源，顶层 provider map），与脏 models.json 并存 —— 自愈清掉
        // 宿主同厂商脏节点后，块②/④候选仍从 models-store.json 原样供给。
        fs::write(
            agent_dir.join("models-store.json"),
            r#"{
              "zai-coding-cn": {
                "checkedAt": 1, "etag": "e", "lastModified": 1,
                "models": [
                  {"id":"glm-5.4","name":"GLM 5.4","contextWindow":1048576},
                  {"id":"glm-5.3","name":"GLM 5.3","contextWindow":128000}
                ]
              },
              "kimi-coding": {
                "checkedAt": 2, "etag": "e2", "lastModified": 2,
                "models": [{"id":"kimi-k3","name":"Kimi K3","contextWindow":262144}]
              }
            }"#,
        )
        .unwrap();
        let stamp = |p: &std::path::Path| {
            let bytes = fs::read(p).unwrap();
            let mtime = fs::metadata(p).and_then(|m| m.modified()).ok();
            (bytes, mtime)
        };
        let settings_before = stamp(&agent_dir.join("settings.json"));

        // ① 非 pi/omp agent（含未知串）→ 400。
        for bad in ["claude", "nonsense"] {
            let (code, _) = http_req(
                addr,
                "GET",
                &format!("/api/v1/agents/{bad}/global-runtime-settings"),
                Some("top-secret"),
                None,
            )
            .await;
            assert_eq!(code, 400, "agent={bad} 必须 400");
        }

        // ② 初始 GET：auth.json 仅 zai 生效 → activeProviders=[zai]；候选仅来自
        //    生效厂商（kimi 模型被过滤）且全限定 id；capabilities 同源；回显
        //    settings.json 但 enabledModels 绝不自动灌入。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["activeProviders"], json!(["zai-coding-cn"]));
        assert_eq!(
            got["availableModels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["zai-coding-cn/glm-5.4", "zai-coding-cn/glm-5.3"],
            "候选仅来自生效厂商且全限定 id: {got}"
        );
        assert_eq!(got["maxEnabledModels"].as_u64(), Some(10));
        assert_eq!(
            got["runtimeSettings"]["defaultModel"],
            "zai-coding-cn/glm-5.4"
        );
        assert_eq!(got["capabilities"]["supported"], true);
        assert!(
            got["runtimeSettings"].get("enabledModels").is_none()
                || got["runtimeSettings"]["enabledModels"].is_null(),
            "回显绝不自动灌入 enabledModels"
        );

        // ③ 提交即接入：创建 zai 卡 → auth.json 新键生效、piLiveEnabled=true、
        //    settings.json 字节+mtime 不动（红线）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"pi","name":"Zai Global","apiKey":"sk-zai-global-1","baseUrl":"https://open.bigmodel.cn/api/coding/paas/v4","providerOptions":{"piProviderId":"zai-coding-cn","piNativeBuiltin":"true"}}"#),
        )
        .await;
        assert_eq!(code, 201, "create failed: {body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(created["piLiveEnabled"], true, "提交即接入：创建即生效");
        assert_eq!(
            stamp(&agent_dir.join("settings.json")),
            settings_before,
            "settings.json 绝不创建/修改"
        );
        let auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("auth.json")).unwrap())
                .unwrap();
        assert_eq!(auth["zai-coding-cn"]["key"], "sk-zai-global-1");
        // I-072③ 端到端实证：原生内置零写门禁自愈清掉宿主 zai-coding-cn 脏
        // 节点，其它厂商（kimi-coding）节点原样保留。
        let models_after_create: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("models.json")).unwrap())
                .unwrap();
        assert!(
            models_after_create["providers"]
                .get("zai-coding-cn")
                .is_none(),
            "I-072③：自愈必须清掉宿主 zai-coding-cn 脏节点: {models_after_create}"
        );
        assert_eq!(
            models_after_create["providers"]["kimi-coding"]["baseUrl"], "https://y",
            "I-072③：其它厂商节点必须保留"
        );

        // ④ refresh-models：仅生效厂商（测试构建跳过 CLI 探测）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/agents/pi/global-runtime-settings/refresh-models",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            got["models"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["zai-coding-cn/glm-5.4", "zai-coding-cn/glm-5.3"],
            "refresh 零未生效厂商"
        );

        // ⑤ PUT 超 10 → 400（提示先移除再添加）。
        let eleven: Vec<String> = (0..11)
            .map(|i| json!({"id": format!("zai-coding-cn/m-{i}")}).to_string())
            .collect();
        let over = format!(r#"{{"enabledModels":[{}]}}"#, eleven.join(","));
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            Some(&over),
        )
        .await;
        assert_eq!(code, 400, "超 10 必须 400: {body}");

        // ⑥ 合法 PUT：settings.json 落盘（qualified 拆分 + 用户键保留），
        //    auth.json / models.json 字节+mtime 零触碰，备份产生。
        let auth_before = stamp(&agent_dir.join("auth.json"));
        let models_before = stamp(&agent_dir.join("models.json"));
        let put_body = r#"{"defaultModel":"zai-coding-cn/glm-5.4","defaultThinkingLevel":"high","modelThinkingLevels":{"zai-coding-cn/glm-5.4":"low"},"enabledModels":[{"id":"zai-coding-cn/glm-5.4","contextWindow":1048576}]}"#;
        let (code, body) = http_req(
            addr,
            "PUT",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            Some(put_body),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let put: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            put["runtimeSettings"]["defaultModel"],
            "zai-coding-cn/glm-5.4"
        );
        assert_eq!(put["activeProviders"], json!(["zai-coding-cn"]));
        let settings_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(agent_dir.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(settings_after["defaultProvider"], "zai-coding-cn");
        assert_eq!(settings_after["defaultModel"], "glm-5.4");
        assert_eq!(settings_after["defaultThinkingLevel"], "high");
        assert_eq!(
            settings_after["modelThinkingLevels"]["zai-coding-cn/glm-5.4"],
            "low"
        );
        assert_eq!(settings_after["theme"], "dark", "用户自有键保留");
        assert_eq!(
            stamp(&agent_dir.join("auth.json")),
            auth_before,
            "PUT 绝不触碰 auth.json"
        );
        assert_eq!(
            stamp(&agent_dir.join("models.json")),
            models_before,
            "PUT 绝不触碰 models.json"
        );
        assert!(
            state
                .db
                .list_backups()
                .unwrap()
                .iter()
                .any(|b| b.reason == "global-runtime-settings"),
            "PUT 沿 activate 范式产生备份"
        );

        // ⑦ GET 回读已保存全局配置（含 enabledModels）。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/pi/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["runtimeSettings"]["defaultThinkingLevel"], "high");
        assert_eq!(
            got["runtimeSettings"]["enabledModels"][0]["id"],
            "zai-coding-cn/glm-5.4"
        );

        // ⑧ rotate-capabilities 严格消费全局配置（HTTP 端到端）。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let caps: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi = caps["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["agent"] == "pi")
            .expect("生效卡在 → Pi 在响应中");
        assert_eq!(pi["models"][0]["id"], "zai-coding-cn/glm-5.4");
        assert_eq!(pi["defaultModel"], "zai-coding-cn/glm-5.4");
        assert_eq!(pi["defaultEffort"], "high");
        assert_eq!(pi["models"][0]["defaultEffort"], "low");

        // ⑨ OMP 独立目录空态：与 Pi 配置物理隔离，绝不读 .pi。
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/agents/omp/global-runtime-settings",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let got: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(got["activeProviders"], json!([]));
        assert_eq!(got["availableModels"], json!([]));
        assert!(
            got["runtimeSettings"].get("enabledModels").is_none()
                || got["runtimeSettings"]["enabledModels"].is_null()
        );
    }

    /// OMP 独立目录共存 + 换 Key 同步：omp 卡创建即写入 `.omp/agent/auth.json`
    /// （`.pi` 零串写）；update_profile 换新 Key 刷新 auth.json（settings.json
    /// 绝不出现）；未换 Key 的更新不重写 auth.json；Pi 卡同样受益且两目录
    /// 互不影响。
    #[tokio::test]
    async fn pi_family_omp_isolated_dir_and_update_key_sync() {
        let tmp = tempdir().unwrap();
        let (addr, _state) = s2_test_app(&tmp).await;
        let home = tmp.path().join("home");
        let omp_dir = home.join(".omp").join("agent");
        let pi_dir = home.join(".pi").join("agent");

        // ① OMP 卡提交即接入。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"omp","name":"OMP Kimi","apiKey":"sk-omp-kimi-1","providerOptions":{"piProviderId":"kimi-coding"}}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let omp_pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["piLiveEnabled"], true, "OMP 卡创建即生效");
        let omp_auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(omp_auth["kimi-coding"]["key"], "sk-omp-kimi-1");
        assert!(!pi_dir.join("auth.json").exists(), "OMP 写入绝不串写 .pi");
        assert!(
            !omp_dir.join("settings.json").exists(),
            "settings.json 红线：接入绝不创建"
        );

        // ② 换 Key：update_profile 提供新 apiKey → auth.json 刷新。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{omp_pid}"),
            Some("top-secret"),
            Some(r#"{"apiKey":"sk-omp-kimi-2"}"#),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["piLiveEnabled"], true);
        let omp_auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(
            omp_auth["kimi-coding"]["key"], "sk-omp-kimi-2",
            "换 Key 同步 auth.json"
        );
        assert!(
            !omp_dir.join("settings.json").exists(),
            "换 Key 同步绝不动 settings.json"
        );

        // ③ 未换 Key 的更新（仅改 notes）→ auth.json 字节不动。
        let before = fs::read(omp_dir.join("auth.json")).unwrap();
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{omp_pid}"),
            Some("top-secret"),
            Some(r#"{"notes":"just-notes"}"#),
        )
        .await;
        assert_eq!(code, 200);
        assert_eq!(
            fs::read(omp_dir.join("auth.json")).unwrap(),
            before,
            "未换 Key 不重写 auth.json"
        );

        // ④ Pi 卡同样受益：创建即生效 + 换 Key 同步，且与 OMP 目录互不影响。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/profiles",
            Some("top-secret"),
            Some(r#"{"agent":"pi","name":"Pi Deepseek","apiKey":"sk-pi-ds-1","baseUrl":"https://api.deepseek.com","providerOptions":{"piProviderId":"deepseek"}}"#),
        )
        .await;
        assert_eq!(code, 201, "{body}");
        let created: serde_json::Value = serde_json::from_str(&body).unwrap();
        let pi_pid = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["piLiveEnabled"], true);
        let (code, _) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/profiles/{pi_pid}"),
            Some("top-secret"),
            Some(r#"{"apiKey":"sk-pi-ds-2"}"#),
        )
        .await;
        assert_eq!(code, 200);
        let pi_auth: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(pi_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(pi_auth["deepseek"]["key"], "sk-pi-ds-2", "Pi 换 Key 同步");
        let omp_auth_after: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(omp_dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(omp_auth_after["kimi-coding"]["key"], "sk-omp-kimi-2");
        assert!(
            omp_auth_after.get("deepseek").is_none(),
            "Pi 卡写入绝不串写 OMP 目录"
        );
        assert!(!pi_dir.join("settings.json").exists());
    }

    // ---- I-048 / 065 S2：独立非 Agent GitHub 鉴权端到端（mock loopback，全离线）----

    const GITHUB_TOKEN_A: &str = "ghp_Abcd1234Efgh5678";
    const GITHUB_TOKEN_B: &str = "gho_B@bcd/ef~";
    const GITHUB_TOKEN_BAD: &str = "ghp_INVALID_TOKEN_0000";
    const GITHUB_TOKEN_DEVICE: &str = "ghp_DeviceFLOW_9999";

    static GITHUB_API_BASE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static GITHUB_OAUTH_BASE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn github_mock_find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    /// 读取一条完整 HTTP 请求（headers + Content-Length 指定的 body）。
    async fn github_mock_read_request(
        stream: &mut TcpStream,
    ) -> Option<(String, String, std::collections::HashMap<String, String>, String)> {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(head_end) = github_mock_find_header_end(&buf) {
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.split("\r\n");
                let first = lines.next().unwrap_or("").to_string();
                let mut headers = std::collections::HashMap::new();
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let content_len: usize = headers
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let total = head_end + 4 + content_len;
                if buf.len() >= total {
                    let body = String::from_utf8_lossy(&buf[head_end + 4..total]).to_string();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    return Some((method, path, headers, body));
                }
            }
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn github_mock_handle_conn(
        mut stream: TcpStream,
        attempts: std::sync::Arc<std::sync::Mutex<HashMap<String, u32>>>,
    ) {
        let Some((method, path, headers, body)) = github_mock_read_request(&mut stream).await else {
            return;
        };
        let _ = method;
        let auth = headers.get("authorization").cloned().unwrap_or_default();
        let mut extra_headers: Vec<(&str, &str)> = Vec::new();

        let (status, payload) = if path.starts_with("/user") {
            let login = if auth == format!("Bearer {GITHUB_TOKEN_A}") {
                "octo-a"
            } else if auth == format!("Bearer {GITHUB_TOKEN_B}") {
                "octo-b"
            } else if auth == format!("Bearer {GITHUB_TOKEN_DEVICE}") {
                "octo-c"
            } else {
                ""
            };
            if login.is_empty() {
                (401u16, json!({ "message": "Bad credentials" }))
            } else {
                extra_headers.push(("x-oauth-scopes", "repo, read:user, workflow"));
                (
                    200u16,
                    json!({
                        "login": login,
                        "name": format!("Mock {login}"),
                        "email": format!("{login}@example.com"),
                    }),
                )
            }
        } else if path.starts_with("/login/device/code") {
            (
                200u16,
                json!({
                    "device_code": "mock-device-code-065",
                    "user_code": "MOCK-CODE",
                    "verification_uri": "http://127.0.0.1/mock-device",
                    "expires_in": 900,
                    "interval": 1,
                }),
            )
        } else if path.starts_with("/login/oauth/access_token") {
            let device_code = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("device_code").and_then(|d| d.as_str()).map(String::from))
                .unwrap_or_default();
            let attempt = {
                let mut map = attempts.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = map.entry(device_code).or_insert(0);
                let current = *entry;
                *entry += 1;
                current
            };
            if attempt == 0 {
                (
                    200u16,
                    json!({
                        "error": "authorization_pending",
                        "error_description": "authorization is pending",
                    }),
                )
            } else {
                (
                    200u16,
                    json!({
                        "access_token": GITHUB_TOKEN_DEVICE,
                        "token_type": "bearer",
                        "scope": "repo,read:user,workflow",
                    }),
                )
            }
        } else {
            (404u16, json!({ "message": "Not Found" }))
        };

        let body_str = payload.to_string();
        let mut resp = format!(
            "HTTP/1.1 {status} MOCK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body_str.len()
        );
        for (k, v) in extra_headers {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(&body_str);
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.flush().await;
    }

    /// 起 mock loopback GitHub API（/user + /login/device/code + access_token）。
    async fn spawn_github_mock() -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts: std::sync::Arc<std::sync::Mutex<HashMap<String, u32>>> =
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let attempts = attempts.clone();
                tokio::spawn(async move {
                    github_mock_handle_conn(stream, attempts).await;
                });
            }
        });
        addr
    }

    fn github_test_git_config_get(config_file: &std::path::Path, key: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("config")
            .arg("--file")
            .arg(config_file)
            .arg("--get")
            .arg(key)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            None
        }
    }

    fn github_test_file_mode(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode()
    }

    // 全生命周期 + 物理隔离：PAT 创建（mock /user 验活）、列表脱敏零明文
    // token、激活落盘 0600 git-credentials 与隔离 .gitconfig（仅配
    // credential.https://github.com.helper + user.name/user.email，全局
    // credential.helper 零变化）、特殊字符 URL-encoding、切号覆盖、按需验活、
    // Device Flow start→pending→completed 换票入库、会话取消、删激活号自动清
    // git-credentials 与面板同步 hosts.yml，以及 /profiles 与
    // /system/rotate-capabilities 零 GitHub 泄露。
    #[tokio::test]
    async fn api_stage065_github_accounts_full_lifecycle_and_isolation() {
        let tmp = tempdir().unwrap();
        let (addr, state) = s2_test_app(&tmp).await;
        let home = state.config.user_home.clone();
        let data_dir = state.config.data_dir.clone();

        let mock_addr = spawn_github_mock().await;
        let mock_base = format!("http://{mock_addr}");
        let _api_env = scoped_env(
            &GITHUB_API_BASE_ENV_LOCK,
            "AGENT_PANEL_GITHUB_API_BASE",
            &mock_base,
        );
        let _oauth_env = scoped_env(
            &GITHUB_OAUTH_BASE_ENV_LOCK,
            "AGENT_PANEL_GITHUB_OAUTH_BASE",
            &mock_base,
        );

        // 预置隔离宿主环境：gh 配置目录 + 自管 .gitconfig（全局 helper 与其他
        // 配置必须在全程零变化）。
        fs::create_dir_all(home.join(".config").join("gh")).unwrap();
        fs::write(
            home.join(".gitconfig"),
            "[user]\n\tname = LegacyName\n[credential]\n\thelper = cache\n[init]\n\tdefaultBranch = main\n",
        )
        .unwrap();
        let gitconfig = home.join(".gitconfig");
        let cred_file = data_dir.join("git-credentials");
        let hosts_yml = home.join(".config").join("gh").join("hosts.yml");

        // 1. 无效 PAT 创建 → 400 且错误体零 token 回显。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(&json!({ "token": GITHUB_TOKEN_BAD }).to_string()),
        )
        .await;
        assert_eq!(code, 400, "bad token should 400: {body}");
        assert!(body.contains("401"), "error should carry status: {body}");
        assert!(!body.contains(GITHUB_TOKEN_BAD), "zero token leak: {body}");

        // 2. PAT 创建（A：完整 Git 署名）→ 201 + 验活身份 + 脱敏 hint。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(
                &json!({
                    "token": GITHUB_TOKEN_A,
                    "label": "work",
                    "gitUserName": "Alice A",
                    "gitUserEmail": "alice@example.com",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "create A failed: {body}");
        assert!(!body.contains(GITHUB_TOKEN_A), "zero token leak: {body}");
        let account_a: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id_a = account_a["id"].as_str().unwrap().to_string();
        assert_eq!(account_a["login"], "octo-a");
        assert_eq!(account_a["displayName"], "Mock octo-a");
        assert_eq!(account_a["email"], "octo-a@example.com");
        assert_eq!(account_a["authKind"], "pat");
        assert_eq!(account_a["tokenHint"], "ghp_...5678");
        assert_eq!(account_a["isActive"], false);
        assert_eq!(
            account_a["scopes"],
            serde_json::json!(["repo", "read:user", "workflow"])
        );

        // 3. 列表：脱敏、零明文 token。
        let (code, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 1);
        assert!(!body.contains(GITHUB_TOKEN_A));

        // 4. 激活 A：0600 git-credentials + 精准 .gitconfig 绑定 + gh hosts.yml。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate A failed: {body}");
        let activated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(activated["isActive"], true);
        assert!(cred_file.exists(), "git-credentials must exist");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_file_mode(&cred_file) & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-a\n    oauth_token: {GITHUB_TOKEN_A}\n    git_protocol: https\n")
        );
        assert_eq!(github_test_file_mode(&hosts_yml) & 0o777, 0o600);
        assert_eq!(
            github_test_git_config_get(&gitconfig, "credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred_file.display())
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "credential.helper").unwrap(), "cache");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice A");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.email").unwrap(), "alice@example.com");
        assert_eq!(github_test_git_config_get(&gitconfig, "init.defaultBranch").unwrap(), "main");

        // 5. PAT 创建（B：特殊字符 token，无 Git 署名字段）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/accounts",
            Some("top-secret"),
            Some(&json!({ "token": GITHUB_TOKEN_B, "label": "home" }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "create B failed: {body}");
        assert!(!body.contains(GITHUB_TOKEN_B));
        let account_b: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id_b = account_b["id"].as_str().unwrap().to_string();
        assert_eq!(account_b["login"], "octo-b");

        // 6. 切号激活 B：凭据文件被 URL-encoded 覆盖；未填署名字段则 .gitconfig
        //    的 user.name/email 原样保留。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_b}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "activate B failed: {body}");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            "https://octo-b:gho_B%40bcd%2Fef~@github.com\n"
        );
        assert!(!fs::read_to_string(&cred_file).unwrap().contains(GITHUB_TOKEN_B));
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-b\n    oauth_token: {GITHUB_TOKEN_B}\n    git_protocol: https\n")
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice A");
        assert_eq!(github_test_git_config_get(&gitconfig, "user.email").unwrap(), "alice@example.com");
        let (_, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 2);
        let a_still = list.iter().find(|a| a["id"] == account_a["id"]).unwrap();
        assert_eq!(a_still["isActive"], false, "切号后 A 必须自动失活");

        // 7. PUT 更新 A：label + Git 署名（不换 token）。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            Some(
                &json!({ "label": "work-renamed", "gitUserName": "Alice Updated" }).to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200, "update A failed: {body}");
        let updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(updated["label"], "work-renamed");
        assert_eq!(updated["gitUserName"], "Alice Updated");
        assert_eq!(updated["tokenHint"], "ghp_...5678", "不换 token 则 hint 不变");

        // 8. 按需验活 A：刷新 lastVerifiedAt，login 保持。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/verify"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "verify A failed: {body}");
        let verified: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(verified["login"], "octo-a");
        assert!(verified["lastVerifiedAt"].is_string());
        assert!(verified["lastError"].is_null());

        // 9. Device Flow：start → pending → completed（换票 + 验活 + 入库）。
        let (code, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/oauth/start",
            Some("top-secret"),
            Some(&json!({ "label": "df-account" }).to_string()),
        )
        .await;
        assert_eq!(code, 201, "device flow start failed: {body}");
        let started: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sid = started["sessionId"].as_str().unwrap().to_string();
        assert_eq!(started["userCode"], "MOCK-CODE");
        assert_eq!(started["verificationUri"], "http://127.0.0.1/mock-device");
        assert!(!body.contains(GITHUB_TOKEN_DEVICE));

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let pending: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(pending["status"], "pending");
        assert!(pending["account"].is_null());

        let (code, body) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "device flow poll failed: {body}");
        let completed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(completed["status"], "completed");
        let df_account = completed["account"].as_object().expect("completed account");
        assert_eq!(df_account["login"], "octo-c");
        assert_eq!(df_account["authKind"], "device_flow");
        assert_eq!(df_account["tokenHint"], "ghp_...9999");
        assert_eq!(df_account["isActive"], false);
        assert!(!body.contains(GITHUB_TOKEN_DEVICE), "换票响应零明文 token");

        let (_, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 3, "device flow 账号已入库");
        assert!(!body.contains(GITHUB_TOKEN_DEVICE));

        // 10. 设备码会话取消：DELETE 后 status 404。
        let (_, body) = http_req(
            addr,
            "POST",
            "/api/v1/github/oauth/start",
            Some("top-secret"),
            Some(&json!({}).to_string()),
        )
        .await;
        let sid2: serde_json::Value = serde_json::from_str(&body).unwrap();
        let sid2 = sid2["sessionId"].as_str().unwrap().to_string();
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/oauth/{sid2}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "cancel failed: {body}");
        let (code, _) = http_req(
            addr,
            "GET",
            &format!("/api/v1/github/oauth/{sid2}/status"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 404, "取消后 status 必须 404");

        // 11. 物理隔离：/profiles 与 /system/rotate-capabilities 零 GitHub 泄露。
        let (code, body) = http_req(addr, "GET", "/api/v1/profiles", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        assert!(!body.to_lowercase().contains("github"), "/profiles 泄露 github: {body}");
        assert!(!body.contains("octo-"), "/profiles 泄露 GitHub 登录名: {body}");
        let (code, body) = http_req(
            addr,
            "GET",
            "/api/v1/system/rotate-capabilities",
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(
            !body.to_lowercase().contains("github"),
            "/rotate-capabilities 泄露 github: {body}"
        );
        assert!(!body.contains("octo-"));

        // 12. 删除当前激活号 B → 自动清 git-credentials 与面板同步 hosts.yml；
        //     .gitconfig 原样保留。
        let (code, body) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{id_b}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "delete B failed: {body}");
        assert!(!cred_file.exists(), "删激活号必须清 git-credentials");
        assert!(!hosts_yml.exists(), "面板同步的 hosts.yml 必须一并清理");
        assert_eq!(
            github_test_git_config_get(&gitconfig, "credential.https://github.com.helper").unwrap(),
            format!("store --file {}", cred_file.display()),
            "clear 绝不触碰 .gitconfig"
        );

        // 13. 重新激活 A：凭据恢复且署名来自 PUT 后的 gitUserName。
        let (code, body) = http_req(
            addr,
            "POST",
            &format!("/api/v1/github/accounts/{id_a}/activate"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200, "reactivate A failed: {body}");
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_git_config_get(&gitconfig, "user.name").unwrap(), "Alice Updated");

        // 13.5 C051-3：对当前激活账号 PUT 改署名 → 宿主机即刻同步（无需再激活）：
        //     隔离 .gitconfig 的 user.name/user.email 立即更新，git-credentials 与
        //     gh hosts.yml 保持一致且 0600。
        let (code, body) = http_req(
            addr,
            "PUT",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            Some(
                &json!({
                    "gitUserName": "Alice Live",
                    "gitUserEmail": "alice-live@example.com",
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 200, "C051-3 active-account PUT failed: {body}");
        let live_updated: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(live_updated["isActive"], true);
        assert_eq!(live_updated["gitUserName"], "Alice Live");
        assert_eq!(live_updated["gitUserEmail"], "alice-live@example.com");
        assert_eq!(
            github_test_git_config_get(&gitconfig, "user.name").unwrap(),
            "Alice Live",
            "激活号改署名必须即刻同步 .gitconfig"
        );
        assert_eq!(
            github_test_git_config_get(&gitconfig, "user.email").unwrap(),
            "alice-live@example.com",
            "激活号改署名邮箱必须即刻同步 .gitconfig"
        );
        assert_eq!(
            fs::read_to_string(&cred_file).unwrap(),
            format!("https://octo-a:{GITHUB_TOKEN_A}@github.com\n")
        );
        assert_eq!(github_test_file_mode(&cred_file) & 0o777, 0o600);
        assert_eq!(
            fs::read_to_string(&hosts_yml).unwrap(),
            format!("github.com:\n    user: octo-a\n    oauth_token: {GITHUB_TOKEN_A}\n    git_protocol: https\n")
        );

        // 14. 删激活号 A → 再次清凭据；再删非激活号 octo-c → 列表清空。
        let (code, _) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{id_a}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        assert!(!cred_file.exists());
        let df_id = df_account["id"].as_str().unwrap().to_string();
        let (code, _) = http_req(
            addr,
            "DELETE",
            &format!("/api/v1/github/accounts/{df_id}"),
            Some("top-secret"),
            None,
        )
        .await;
        assert_eq!(code, 200);
        let (code, body) = http_req(addr, "GET", "/api/v1/github/accounts", Some("top-secret"), None).await;
        assert_eq!(code, 200);
        let list: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
        assert_eq!(list.len(), 0, "全删后列表清空: {body}");

        // 15. DB 直读最终一致。
        assert!(state.db.list_github_accounts().unwrap().is_empty());
    }
}
