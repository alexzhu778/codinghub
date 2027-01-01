use super::*;
use crate::db::Db;
use crate::oauth::OAuthManager;
use axum::{http::{header, StatusCode}, routing::get, Router};
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

const FAKE_KEY: &str = "user_Fake+Key/99";
const LEAK_BODY: &str = r#"{"error":"user_Fake%2BKey%2F99 user_Fake+Key\/99 user_Fake+Key/99 user_Fake fake-user@example.test","account_id":"acct_fake_999"}"#;
const FORBIDDEN_SUBSTRS: &[&str] = &[
    "user_Fake",
    "%2B",
    "\\/",
    "fake-user@example.test",
    "acct_fake_999",
    "127.0.0.1",
];

fn assert_no_leak(err: &str) {
    for bad in FORBIDDEN_SUBSTRS {
        assert!(!err.contains(bad), "leaked `{bad}` in error: {err}");
    }
}

#[tokio::test]
async fn stage215b_vendor_and_parser_errors_never_store_raw_vendor_text() {
    let app = Router::new()
        .route("/s401", get(|| async { (StatusCode::UNAUTHORIZED, LEAK_BODY) }))
        .route("/s403", get(|| async { (StatusCode::FORBIDDEN, LEAK_BODY) }))
        .route("/s500", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, LEAK_BODY) }))
        .route("/bad", get(|| async { (StatusCode::OK, format!("not-json {LEAK_BODY}")) }))
        .route("/cc/v1/billing/credits", get(|| async { (StatusCode::UNAUTHORIZED, LEAK_BODY) }))
        .route("/cc/v1/billing/subscriptions", get(|| async { (StatusCode::INTERNAL_SERVER_ERROR, LEAK_BODY) }))
        .route("/ccbad/v1/billing/credits", get(|| async { (StatusCode::OK, format!("bad {LEAK_BODY}")) }))
        .route("/ccbad/v1/billing/subscriptions", get(|| async { (StatusCode::OK, format!("bad {LEAK_BODY}")) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    // OpenCode Go & Kimi Coding: 401 / 403 / 500 / garbled JSON
    for (path, want, expect_forbidden) in [
        ("/s401", "查额度失败（HTTP 401）", false),
        ("/s403", "查额度失败（HTTP 403）", true),
        ("/s500", "查额度失败（HTTP 500）", false),
        ("/bad", "查额度失败（返回看不懂）", false),
    ] {
        let u = format!("http://{addr}{path}");
        for snap in [
            fetch_opencode_go_vendor_quota_at(&http, &u, FAKE_KEY, "t".into()).await.unwrap(),
            fetch_kimi_coding_vendor_quota_at(&http, &u, FAKE_KEY, "t".into()).await.unwrap(),
        ] {
            let err = snap.error.as_deref().unwrap_or("");
            assert_eq!(err, want, "path={path}");
            assert_eq!(snap.is_forbidden, expect_forbidden, "path={path}");
            assert_no_leak(err);
        }
    }

    // Command Code: HTTP error & garbled JSON
    let cc_err = fetch_commandcode_vendor_quota(&http, FAKE_KEY, Some(&format!("http://{addr}/cc")), "t".into()).await.unwrap();
    assert!(cc_err.error.as_deref().unwrap().contains("HTTP 401"));
    assert_no_leak(cc_err.error.as_deref().unwrap());

    let cc_bad = fetch_commandcode_vendor_quota(&http, FAKE_KEY, Some(&format!("http://{addr}/ccbad")), "t".into()).await.unwrap();
    assert!(cc_bad.error.as_deref().unwrap().contains("返回看不懂"));
    assert_no_leak(cc_bad.error.as_deref().unwrap());

    // Closed port (connect failure)
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let closed_url = format!("http://{closed_addr}/q");
    for snap in [
        fetch_opencode_go_vendor_quota_at(&http, &closed_url, FAKE_KEY, "t".into()).await.unwrap(),
        fetch_kimi_coding_vendor_quota_at(&http, &closed_url, FAKE_KEY, "t".into()).await.unwrap(),
    ] {
        let err = snap.error.as_deref().unwrap();
        assert_eq!(err, "查额度失败（连不上）");
        assert_no_leak(err);
    }
    let cc_conn = fetch_commandcode_vendor_quota(&http, FAKE_KEY, Some(&format!("http://{closed_addr}")), "t".into()).await.unwrap();
    assert!(cc_conn.error.as_deref().unwrap().contains("连不上"));
    assert_no_leak(cc_conn.error.as_deref().unwrap());

    // HTTP 200 logical-error payloads (BigModel & ZCode)
    let bm = parse_bigmodel_coding_plan_quota(&json!({"success": false, "msg": LEAK_BODY}), "bigmodel", None, "t".into());
    assert_eq!(bm.error.as_deref(), Some("查额度失败（返回看不懂）"));
    assert_no_leak(bm.error.as_deref().unwrap());

    let zc = parse_zcode_quota_response(&json!({"code": 401, "msg": LEAK_BODY}), None, "t".into());
    assert_eq!(zc.error.as_deref(), Some("查额度失败（返回看不懂）"));
    assert_no_leak(zc.error.as_deref().unwrap());

    // merge_quota_result_preserving_old strips Err(anyhow) raw text and preserves old windows
    let prev = QuotaSnapshot {
        supported: true,
        plan_tier: Some("Pro".into()),
        account_email: None,
        windows: vec![QuotaWindow {
            id: "five_hour".into(),
            label: "5h".into(),
            group: None,
            remaining_percent: 60,
            reset_at: None,
            detail: None,
            balance_text: None,
        }],
        is_forbidden: false,
        error: None,
        updated_at: "2026-12-28T10:00:00Z".into(),
    };
    let merged = merge_quota_result_preserving_old(
        Some(&prev),
        Err(anyhow::anyhow!("upstream failed at http://127.0.0.1 {LEAK_BODY}")),
    );
    assert_eq!(merged.windows.len(), 1);
    assert_eq!(merged.updated_at, "2026-12-28T10:00:00Z");
    assert_eq!(merged.error.as_deref(), Some("查额度失败（连不上）"));
    assert_no_leak(merged.error.as_deref().unwrap());

    srv.abort();
}

#[tokio::test]
async fn stage215b_quota_http_client_never_follows_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    let crypto = crate::crypto::CryptoService::load_or_create(&dir.path().join("master.key")).unwrap();
    let oauth = OAuthManager::new(db, crypto);

    let second_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&second_hits);
    let second_app = Router::new().fallback(axum::routing::any(move || {
        let h = Arc::clone(&hits_c);
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, r#"{"usage":{"rolling":{"percent":10}}}"#)
        }
    }));
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = l2.local_addr().unwrap();
    let srv2 = tokio::spawn(async move { let _ = axum::serve(l2, second_app).await; });

    let loc = format!("http://{addr2}/steal");
    let loc_302 = loc.clone();
    let loc_307 = loc.clone();
    let first_app = Router::new()
        .route("/r302", get(move || {
            let l = loc_302.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, l)], LEAK_BODY) }
        }))
        .route("/r307", get(move || {
            let l = loc_307.clone();
            async move { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, l)], LEAK_BODY) }
        }))
        .route("/cc/v1/billing/credits", get(move || {
            let l = loc.clone();
            async move { (StatusCode::FOUND, [(header::LOCATION, l)], LEAK_BODY) }
        }))
        .route("/cc/v1/billing/subscriptions", get(|| async { (StatusCode::FOUND, LEAK_BODY) }));
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = l1.local_addr().unwrap();
    let srv1 = tokio::spawn(async move { let _ = axum::serve(l1, first_app).await; });

    let qhttp = oauth.quota_http_client();
    let k302 = fetch_kimi_coding_vendor_quota_at(qhttp, &format!("http://{addr1}/r302"), FAKE_KEY, "t".into()).await.unwrap();
    assert_eq!(k302.error.as_deref(), Some("查额度失败（HTTP 302）"));
    assert_no_leak(k302.error.as_deref().unwrap());

    let o307 = fetch_opencode_go_vendor_quota_at(qhttp, &format!("http://{addr1}/r307"), FAKE_KEY, "t".into()).await.unwrap();
    assert_eq!(o307.error.as_deref(), Some("查额度失败（HTTP 307）"));
    assert_no_leak(o307.error.as_deref().unwrap());

    let c302 = fetch_commandcode_vendor_quota(qhttp, FAKE_KEY, Some(&format!("http://{addr1}/cc")), "t".into()).await.unwrap();
    assert!(c302.error.as_deref().unwrap().contains("HTTP 302"));
    assert_no_leak(c302.error.as_deref().unwrap());

    assert_eq!(second_hits.load(Ordering::SeqCst), 0, "second-hop server must receive 0 requests");
    srv1.abort();
    srv2.abort();
}

#[test]
fn stage215b_classify_vendor_quota_target_all_presets_and_rejects_relays() {
    use ApiVendorQuotaTarget as T;
    // Every preset URL from vendorRegistry.ts + config/vendors/*.toml + legacy hosts
    let positives: &[(&str, ApiVendorQuotaTarget)] = &[
        ("https://open.bigmodel.cn/api/anthropic", T::BigmodelCn),
        ("https://open.bigmodel.cn/api/v1", T::BigmodelCn),
        ("https://open.bigmodel.cn/api/coding/paas/v4", T::BigmodelCn),
        ("https://open.bigmodel.cn/api/paas/v4", T::BigmodelCn),
        ("https://bigmodel.cn/api/paas/v4", T::BigmodelCn),
        ("https://api.z.ai/api/anthropic", T::ZaiGlobal),
        ("https://api.z.ai/api/v1", T::ZaiGlobal),
        ("https://api.z.ai/api/coding/paas/v4", T::ZaiGlobal),
        ("https://api.z.ai/api/paas/v4", T::ZaiGlobal),
        ("https://api.deepseek.com/anthropic", T::DeepSeek),
        ("https://api.deepseek.com", T::DeepSeek),
        ("https://api.deepseek.com/v1", T::DeepSeek),
        ("https://api.deepseek.com:443/v1", T::DeepSeek),
        ("https://api.moonshot.cn/v1", T::MoonshotCn),
        ("https://api.moonshot.ai/v1", T::MoonshotAi),
        ("https://api.kimi.com/coding", T::KimiCodingCn),
        ("https://api.kimi.com/coding/", T::KimiCodingCn),
        ("https://api.kimi.com/coding/v1", T::KimiCodingCn),
        ("https://api.kimi.ai/coding/", T::KimiCodingGlobal),
        ("https://api.kimi.ai/coding/v1", T::KimiCodingGlobal),
        ("https://opencode.ai/zen/go", T::OpenCodeGo),
        ("https://opencode.ai/zen/go/v1", T::OpenCodeGo),
        ("https://opencode.ai/inference/go", T::OpenCodeGo),
        ("https://opencode.ai/inference/go/v1", T::OpenCodeGo),
        ("https://api.commandcode.ai/provider", T::CommandCode),
        ("https://api.commandcode.ai/provider/v1", T::CommandCode),
    ];
    for (url, expected) in positives {
        assert_eq!(classify_api_vendor_quota_target(Some(url)), Some(*expected), "preset must match: {url}");
    }

    // Non-quota presets + spoof/relay/http/port/credential URLs must all return None
    let negatives: &[&str] = &[
        "https://ark.cn-beijing.volces.com/api/plan",
        "https://ark.cn-beijing.volces.com/api/coding/v3",
        "https://ark.cn-beijing.volces.com/api/v3",
        "https://opencode.ai/zen",
        "https://opencode.ai/zen/v1",
        "https://api.kimi.com/v1",
        "https://api.kimi.com/coding2",
        "https://evil.example/api.deepseek.com",
        "https://api.deepseek.com.evil.example/v1",
        "https://relay.example/?target=open.bigmodel.cn",
        "https://evil.example/open.bigmodel.cn/api/v1",
        "https://open.bigmodel.cn.evil.example/api/v1",
        "https://api.z.ai.evil.example/api/v1",
        "https://api.moonshot.cn.evil.example/v1",
        "https://api.moonshot.ai.evil.example/v1",
        "https://api.kimi.com.evil.example/coding/v1",
        "https://evil.example/api.kimi.com/coding/v1",
        "https://api.commandcode.ai.evil.example/provider",
        "http://api.deepseek.com/v1",
        "http://open.bigmodel.cn/api/v1",
        "http://opencode.ai/zen/go",
        "https://api.deepseek.com:8443/v1",
        "https://opencode.ai:8443/zen/go",
        "https://user:pass@api.deepseek.com/v1",
        "https://user@api.kimi.com/coding/v1",
        "https://user:pass@opencode.ai/zen/go",
    ];
    for url in negatives {
        assert_eq!(classify_api_vendor_quota_target(Some(url)), None, "must reject: {url}");
    }
}

fn make_relay_test_card(
    base_url: Option<&str>,
    pi_provider_id: Option<&str>,
    preset_id: Option<&str>,
) -> (ProfileRow, SecretPayload) {
    let mut provider_options = HashMap::new();
    if let Some(pid) = pi_provider_id {
        provider_options.insert("piProviderId".to_string(), pid.to_string());
    }
    if let Some(preset) = preset_id {
        provider_options.insert("presetId".to_string(), preset.to_string());
    }
    let row = ProfileRow {
        summary: crate::models::ProfileSummary {
            id: "relay-test-card".to_string(),
            agent: AgentKind::Pi,
            name: "Relay Test Card".to_string(),
            auth_kind: AuthKind::ApiKey,
            base_url: base_url.map(str::to_string),
            model: None,
            credential_hint: None,
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: "2026-12-29T00:00:00Z".to_string(),
            updated_at: "2026-12-29T00:00:00Z".to_string(),
            last_checked_at: None,
            last_check_status: None,
            last_check_message: None,
            quota: None,
            runtime_settings: None,
            cached_models: None,
            pi_provider_id: pi_provider_id.map(str::to_string),
            pi_live_enabled: None,
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload: Vec::new(),
    };
    let payload = SecretPayload {
        api_key: Some(FAKE_KEY.to_string()),
        base_url: base_url.map(str::to_string),
        model: None,
        extra_env: HashMap::new(),
        files: HashMap::new(),
        provider_options,
    };
    (row, payload)
}

#[tokio::test]
async fn stage215b_non_official_base_url_never_falls_back_to_provider_and_sends_zero_requests() {
    use ApiVendorQuotaTarget as T;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let mock_app = Router::new().fallback(axum::routing::any(move || {
        let h = Arc::clone(&hits_c);
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, r#"{"usage":{"rolling":{"percent":10}}}"#)
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move { let _ = axum::serve(listener, mock_app).await; });
    let mock_override = format!("http://{addr}/override");
    let mock_relay_url = format!("http://{addr}/v1");

    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let providers: &[(&str, ApiVendorQuotaTarget)] = &[
        ("deepseek", T::DeepSeek),
        ("zai", T::ZaiGlobal),
        ("kimi-coding", T::KimiCodingCn),
        ("opencode-go", T::OpenCodeGo),
        ("moonshotai", T::MoonshotAi),
        ("commandcode", T::CommandCode),
    ];
    let bad_urls: Vec<String> = vec![
        "https://relay.example.com/v1".to_string(),
        "http://api.deepseek.com/v1".to_string(),
        "https://user:pass@api.deepseek.com/v1".to_string(),
        "https://api.deepseek.com:8443/v1".to_string(),
        "https://api.deepseek.com./v1".to_string(),
        mock_relay_url.clone(),
    ];

    for (pid, expected) in providers {
        // 1. Empty / whitespace base_url still resolves by provider_id.
        for empty in [None, Some(""), Some("   ")] {
            let (row, payload) = make_relay_test_card(empty, Some(pid), None);
            assert_eq!(
                resolve_api_vendor_quota_target(&row, &payload),
                Some(*expected),
                "empty base_url must still resolve provider={pid}"
            );
        }

        // 2. Any non-official base_url must resolve to None in both entry points
        //    and send 0 requests to the local mock server.
        for url in &bad_urls {
            let preset = (*pid == "opencode-go").then_some("opencode-go");
            let (row, payload) = make_relay_test_card(Some(url), Some(pid), preset);
            assert_eq!(
                resolve_api_vendor_quota_target(&row, &payload),
                None,
                "resolve must return None for url={url} pid={pid}"
            );

            let card_snap = fetch_api_vendor_quota_inner(
                &http,
                &row,
                &payload,
                "2026-12-29T00:00:00Z".to_string(),
                Some(&mock_override),
            )
            .await
            .unwrap();
            assert!(
                !card_snap.supported,
                "card quota must be unsupported for url={url} pid={pid}"
            );

            let pool_snap = fetch_api_pool_entry_quota(
                &http,
                FAKE_KEY,
                Some(url),
                Some(pid),
                Some(&mock_override),
                "2026-12-29T00:00:00Z".to_string(),
            )
            .await
            .unwrap();
            assert!(
                !pool_snap.supported,
                "pool quota must be unsupported for url={url} pid={pid}"
            );
        }
    }

    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "relay/non-official quota checks must send 0 HTTP requests"
    );
    srv.abort();
}

#[tokio::test]
async fn stage217_s2a_oauth_http_client_never_follows_redirects() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("t.db")).unwrap();
    let crypto = crate::crypto::CryptoService::load_or_create(&dir.path().join("master.key")).unwrap();
    let oauth = OAuthManager::new(db, crypto);

    let second_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&second_hits);
    let second_app = Router::new().fallback(axum::routing::any(move || {
        let h = Arc::clone(&hits_c);
        async move {
            h.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, r#"{"access_token":"stolen"}"#)
        }
    }));
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = l2.local_addr().unwrap();
    let srv2 = tokio::spawn(async move { let _ = axum::serve(l2, second_app).await; });

    let loc = format!("http://{addr2}/steal");
    let first_app = Router::new()
        .route("/r301", axum::routing::post({
            let l = loc.clone();
            move || { let l = l.clone(); async move { (StatusCode::MOVED_PERMANENTLY, [(header::LOCATION, l)], LEAK_BODY) } }
        }))
        .route("/r302", axum::routing::post({
            let l = loc.clone();
            move || { let l = l.clone(); async move { (StatusCode::FOUND, [(header::LOCATION, l)], LEAK_BODY) } }
        }))
        .route("/r307", axum::routing::post({
            let l = loc.clone();
            move || { let l = l.clone(); async move { (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, l)], LEAK_BODY) } }
        }))
        .route("/r308", axum::routing::post({
            let l = loc.clone();
            move || { let l = l.clone(); async move { (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, l)], LEAK_BODY) } }
        }));
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr1 = l1.local_addr().unwrap();
    let srv1 = tokio::spawn(async move { let _ = axum::serve(l1, first_app).await; });

    for (path, code) in [("/r301", "301"), ("/r302", "302"), ("/r307", "307"), ("/r308", "308")] {
        let endpoint = format!("http://{addr1}{path}");
        for err in [
            crate::oauth::refresh_codex_token_with_client(oauth.http_client(), &endpoint, "rt-codex").await.unwrap_err(),
            crate::oauth::refresh_grok_token_with_client(oauth.http_client(), &endpoint, "rt-grok").await.unwrap_err(),
            refresh_kimi_token_with_client(oauth.http_client(), &endpoint, "rt-kimi", None).await.unwrap_err(),
        ] {
            assert!(err.to_string().contains(code), "path={path} err={err}");
        }
    }

    assert_eq!(second_hits.load(Ordering::SeqCst), 0, "oauth refresh must never follow redirects");
    srv1.abort();
    srv2.abort();
}

#[test]
fn stage217_s2a_refresh_error_classification_and_no_leak() {
    let cases: &[(&str, &str)] = &[
        ("Kimi refresh_token 刷新失败 (401 Unauthorized): secret", "查额度失败（登录过期）"),
        ("Codex refresh_token 刷新失败 (403 Forbidden): user_Fake", "查额度失败（登录过期）"),
        ("Grok refresh_token 刷新失败 (400 Bad Request): {\"error\":\"invalid_grant\"}", "查额度失败（登录过期）"),
        ("Kimi refresh_token 刷新失败 (400 Bad Request): {\"error\":\"invalid_request\"}", "查额度失败（HTTP 400）"),
        ("Kimi refresh_token 刷新失败 (500 Internal Server Error): user_Fake", "查额度失败（HTTP 500）"),
        ("Codex refresh_token 刷新失败 (502 Bad Gateway): fake-user@example.test", "查额度失败（HTTP 502）"),
        ("Grok refresh_token 刷新失败 (302 Found): http://127.0.0.1/steal", "查额度失败（HTTP 302）"),
        ("Kimi refresh_token 刷新请求失败: dns error", "查额度失败（连不上）"),
        ("该账号未存储长期 Refresh Token，无法自动续期", "查额度失败（登录过期）"),
        ("refresh_token 不能为空", "查额度失败（登录过期）"),
        ("Kimi 凭据解析失败", "查额度失败（登录过期）"),
        ("failed to decrypt profile payload", "查额度失败（登录过期）"),
        ("Kimi 刷新响应解析失败: expected value", "查额度失败（返回看不懂）"),
        ("Codex 刷新响应缺少 access_token", "查额度失败（返回看不懂）"),
    ];
    for (raw, want) in cases {
        let got = classify_refresh_failure_error("kimi", &anyhow::anyhow!("{raw}"));
        assert_eq!(got, *want, "raw={raw}");
        assert_no_leak(&got);
    }

    // merge_quota_result_preserving_old preserves old windows on auth_expired and HTTP 400
    let prev = QuotaSnapshot {
        supported: true,
        plan_tier: Some("Pro".into()),
        account_email: None,
        windows: vec![QuotaWindow {
            id: "five_hour".into(),
            label: "5h".into(),
            group: None,
            remaining_percent: 55,
            reset_at: None,
            detail: None,
            balance_text: None,
        }],
        is_forbidden: false,
        error: None,
        updated_at: "2026-12-28T10:00:00Z".into(),
    };
    let merged = merge_quota_result_preserving_old(
        Some(&prev),
        Err(anyhow::anyhow!("Kimi refresh_token 刷新失败 (400 Bad Request): {LEAK_BODY}")),
    );
    assert_eq!(merged.windows.len(), 1);
    assert_eq!(merged.error.as_deref(), Some("查额度失败（HTTP 400）"));
    assert_no_leak(merged.error.as_deref().unwrap());
}

#[test]
fn stage217_s2a_zcode_coding_plan_auth_strict_base_url() {
    let make = |base_url: Option<&str>| SecretPayload {
        api_key: Some("zk-test-key".to_string()),
        base_url: base_url.map(str::to_string),
        ..Default::default()
    };
    // Empty base_url defaults to bigmodel
    assert_eq!(zcode_coding_plan_auth(None, &make(None)).map(|(p, _, _)| p), Some("bigmodel".to_string()));
    assert_eq!(zcode_coding_plan_auth(None, &make(Some("   "))).map(|(p, _, _)| p), Some("bigmodel".to_string()));
    // Official ZaiGlobal / BigmodelCn map accurately
    assert_eq!(
        zcode_coding_plan_auth(None, &make(Some("https://api.z.ai/api/coding/paas/v4"))).map(|(p, _, _)| p),
        Some("zai".to_string())
    );
    assert_eq!(
        zcode_coding_plan_auth(None, &make(Some("https://open.bigmodel.cn/api/paas/v4"))).map(|(p, _, _)| p),
        Some("bigmodel".to_string())
    );
    // Proxy / http:// / non-443 / userinfo / other vendor -> None (0 requests sent)
    for bad in [
        "https://relay.example/open.bigmodel.cn/api/paas/v4",
        "https://open.bigmodel.cn.evil.example/api/paas/v4",
        "http://open.bigmodel.cn/api/paas/v4",
        "https://open.bigmodel.cn:8443/api/paas/v4",
        "https://user:pass@open.bigmodel.cn/api/paas/v4",
        "https://api.deepseek.com/v1",
    ] {
        assert!(zcode_coding_plan_auth(None, &make(Some(bad))).is_none(), "must reject {bad}");
    }
}

#[test]
fn stage217_c2110_bigmodel_no_coding_plan_detection_and_no_leak() {
    let raw_msg = format!("当前账号 Coding Plan 套餐不存在 {LEAK_BODY}");
    for payload in [
        json!({"success": false, "code": 500, "msg": raw_msg}),
        json!({"success": false, "code": 500, "data": null, "msg": "no CODING PLAN: 不存在 user_Fake"}),
    ] {
        let snap = parse_bigmodel_coding_plan_quota(&payload, "bigmodel", None, "t".into());
        let err = snap.error.as_deref().unwrap();
        assert_eq!(err, "没有可查的套餐", "payload={payload}");
        assert!(!err.contains("Coding Plan") && !err.contains("CODING PLAN"));
        assert_no_leak(err);
    }

    let missing_one_cases = [
        ("success_missing", json!({"code": 500, "msg": raw_msg})),
        ("code=400", json!({"success": false, "code": 400, "msg": raw_msg})),
        ("code_missing", json!({"success": false, "msg": raw_msg})),
        ("has_data_object", json!({"success": false, "code": 500, "data": {}, "msg": raw_msg})),
        ("msg_missing_coding_plan", json!({"success": false, "code": 500, "msg": format!("套餐不存在 {LEAK_BODY}")})),
        ("msg_missing_not_exist", json!({"success": false, "code": 500, "msg": format!("Coding Plan 异常 {LEAK_BODY}")})),
    ];
    for (label, payload) in missing_one_cases {
        let snap = parse_bigmodel_coding_plan_quota(&payload, "bigmodel", None, "t".into());
        let err = snap.error.as_deref().unwrap_or("");
        assert_eq!(err, "查额度失败（返回看不懂）", "case={label}");
        assert_no_leak(err);
    }

    // success=true keeps original success branch semantics (never misclassified as 没有可查的套餐)
    let ok_with_500 = parse_bigmodel_coding_plan_quota(
        &json!({"success": true, "code": 500, "msg": raw_msg}),
        "bigmodel",
        None,
        "t".into(),
    );
    assert!(ok_with_500.error.is_none());
    assert!(ok_with_500.windows.is_empty());

    let ok_with_201 = parse_bigmodel_coding_plan_quota(
        &json!({
            "success": true,
            "code": 201,
            "data": {
                "level": "Pro",
                "limits": [{"type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 30}]
            }
        }),
        "bigmodel",
        None,
        "t".into(),
    );
    assert!(ok_with_201.error.is_none());
    assert_eq!(ok_with_201.windows.len(), 1);
    assert_eq!(ok_with_201.windows[0].remaining_percent, 70);
}


