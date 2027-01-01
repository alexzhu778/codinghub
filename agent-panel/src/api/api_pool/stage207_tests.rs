use super::*;
use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::HerdrClient;
use crate::oauth::OAuthManager;
use axum::{body::to_bytes, extract::Path, http::StatusCode, routing::get, Json as AxumJson, Router};
use tempfile::tempdir;

fn make_state() -> (tempfile::TempDir, AppState) {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&home).unwrap();
    let cfg = AppConfig::resolve(Some(data), Some(home.clone()), "127.0.0.1".into(), 0, None, Vec::new()).unwrap();
    cfg.ensure_dirs().unwrap();
    let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
    let db = Db::open(&cfg.db_path()).unwrap();
    let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
    let oauth = OAuthManager::new(db.clone(), crypto.clone());
    (tmp, AppState { config: cfg, db, crypto, herdr, oauth })
}

#[test]
fn i640_pi_disconnected_from_pool_support() {
    assert!(is_agent_supported_for_pool(AgentKind::Claude));
    assert!(is_agent_supported_for_pool(AgentKind::Codex));
    assert!(!is_agent_supported_for_pool(AgentKind::Pi));
    assert!(!is_agent_supported_for_pool(AgentKind::Omp));
}

#[test]
fn i642_commandcode_excluded_models_and_unified_filter() {
    assert!(is_commandcode_excluded_model("commandcode", "claude-sonnet-4-5"));
    assert!(is_commandcode_excluded_model("commandcode", "anthropic/claude-opus-4"));
    assert!(is_commandcode_excluded_model("CommandCode", "ANTHROPIC/CLAUDE-haiku-4-5"));
    assert!(!is_commandcode_excluded_model("commandcode", "deepseek/deepseek-v4.1-flash"));
    assert!(!is_commandcode_excluded_model("custom", "anthropic/claude-sonnet-4-5"));

    let details = vec![
        ModelDetailView { id: "anthropic/claude-sonnet-4-5".into(), reasoning_levels: None, supported_endpoints: vec!["/v1/messages".into()] },
        ModelDetailView { id: "z-ai/glm-5.3-flash".into(), reasoning_levels: None, supported_endpoints: vec!["/v1/messages".into()] },
        ModelDetailView { id: "gpt-5.4".into(), reasoning_levels: None, supported_endpoints: vec!["/v1/responses".into()] },
    ];
    let claude_ids: Vec<_> = filter_models_for_agent("commandcode", AgentKind::Claude, &details, Some("deepseek/deepseek-v4.1-flash")).into_iter().map(|d| d.id).collect();
    assert_eq!(claude_ids, vec!["z-ai/glm-5.3-flash"]);

    let codex_ids: Vec<_> = filter_models_for_agent("commandcode", AgentKind::Codex, &details, Some("deepseek/deepseek-v4.1-flash")).into_iter().map(|d| d.id).collect();
    assert_eq!(codex_ids, vec!["gpt-5.4"]);

    let fallback: Vec<_> = filter_models_for_agent("commandcode", AgentKind::Codex, &details[..2], Some("deepseek/deepseek-v4.1-flash")).into_iter().map(|d| d.id).collect();
    assert_eq!(fallback, vec!["deepseek/deepseek-v4.1-flash"]);
}

#[test]
fn i638_commandcode_toml_placeholder_is_user_prefix() {
    let presets = load_builtin_vendor_presets();
    let cc = find_vendor(&presets, "commandcode").expect("commandcode preset");
    assert_eq!(cc.api_key_placeholder.as_str(), "user_...");
}

#[tokio::test]
async fn i640_bind_and_agent_entry_reject_pi_with_400_and_leave_pi_files_untouched() {
    let (_tmp, state) = make_state();
    let pi_dir = state.config.user_home.join(".pi").join("agent");
    std::fs::create_dir_all(&pi_dir).unwrap();
    for f in ["auth.json", "models.json", "settings.json"] {
        std::fs::write(pi_dir.join(f), format!("{{\"sentinel\":\"{f}\"}}")).unwrap();
    }
    let before: Vec<Vec<u8>> = ["auth.json", "models.json", "settings.json"].iter().map(|f| std::fs::read(pi_dir.join(f)).unwrap()).collect();

    let create_req: entries::CreateApiPoolEntryRequest = serde_json::from_value(json!({
        "name": "CC", "vendorId": "commandcode", "endpointId": "goat", "apiKey": "user_test_123"
    })).unwrap();
    let resp = create_api_pool_entry(State(state.clone()), AxumJson(create_req)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let created: Value = serde_json::from_slice(&body).unwrap();
    let pool_id = created["id"].as_str().unwrap().to_string();

    let ae_req: managed::CreateAgentEntryRequest = serde_json::from_value(json!({ "agent": "pi", "poolId": pool_id })).unwrap();
    assert_eq!(create_agent_entry(State(state.clone()), AxumJson(ae_req)).await.unwrap_err().status, StatusCode::BAD_REQUEST);

    let bind_req: managed::BindApiPoolRequest = serde_json::from_value(json!({ "agent": "pi", "poolIds": [pool_id] })).unwrap();
    assert_eq!(bind_api_pool(State(state.clone()), AxumJson(bind_req)).await.unwrap_err().status, StatusCode::BAD_REQUEST);

    let after: Vec<Vec<u8>> = ["auth.json", "models.json", "settings.json"].iter().map(|f| std::fs::read(pi_dir.join(f)).unwrap()).collect();
    assert_eq!(before, after, "pi host files must stay untouched byte-for-byte");
}

#[tokio::test]
async fn erratum7_refresh_preserves_saved_models_and_updates_full_model_details() {
    let mock = Router::new().route("/provider/v1/models", get(|| async {
        AxumJson(json!({
            "data": [
                { "id": "deepseek/deepseek-v4.1-flash", "supported_endpoints": ["/v1/messages", "/v1/responses"] },
                { "id": "z-ai/glm-5.3-flash", "supported_endpoints": ["/v1/messages"] },
                { "id": "anthropic/claude-sonnet-4-5", "supported_endpoints": ["/v1/messages"] }
            ]
        }))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let _srv = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap(); });

    let (_tmp, state) = make_state();
    let create_req: entries::CreateApiPoolEntryRequest = serde_json::from_value(json!({
        "name": "CC Pool", "vendorId": "commandcode", "endpointId": "goat",
        "apiKey": "user_secret_123", "models": ["deepseek/deepseek-v4.1-flash"]
    })).unwrap();
    let resp = create_api_pool_entry(State(state.clone()), AxumJson(create_req)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let created: Value = serde_json::from_slice(&body).unwrap();
    let pool_id = created["id"].as_str().unwrap().to_string();

    let probe_req: probe::PoolProbeRequest = serde_json::from_value(json!({
        "baseUrl": format!("http://{addr}/provider/v1"),
        "modelsUrlOverride": format!("http://{addr}/provider/v1/models")
    })).unwrap();
    let AxumJson(refreshed) = refresh_pool_entry_models(State(state.clone()), Path(pool_id.clone()), Some(AxumJson(probe_req))).await.unwrap();
    assert_eq!(refreshed["models"], json!(["deepseek/deepseek-v4.1-flash"]), "saved checked models must be preserved");
    let detail_ids: Vec<&str> = refreshed["modelDetails"].as_array().unwrap().iter().map(|d| d["id"].as_str().unwrap()).collect();
    assert!(detail_ids.contains(&"z-ai/glm-5.3-flash"), "newly probed non-responses model must appear in modelDetails");
    assert!(!detail_ids.contains(&"anthropic/claude-sonnet-4-5"), "commandcode must exclude anthropic/claude-*");

    let row = state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    assert_eq!(entry_models(&row), vec!["deepseek/deepseek-v4.1-flash"]);
}
