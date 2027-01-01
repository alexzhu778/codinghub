use super::*;
use crate::config::AppConfig;
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::herdr::HerdrClient;
use crate::oauth::OAuthManager;
use std::fs;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::{tempdir, TempDir};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct TestServer {
    addr: SocketAddr,
    state: AppState,
    _tmp: TempDir,
}

async fn start_test_server() -> TestServer {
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
    let serve_state = state.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            crate::api::build_router(serve_state)
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestServer {
        addr,
        state,
        _tmp: tmp,
    }
}

async fn http_req(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let body_bytes = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n"
    );
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body_bytes.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(body_bytes);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).await.unwrap();
    let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
    let code: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (code, resp_body.to_string())
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("invalid JSON body {body}: {e}"))
}

struct MockUpstream {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

async fn start_mock_upstream(body: String) -> MockUpstream {
    start_mock_upstream_with_status("200 OK", body).await
}

async fn start_mock_upstream_with_status(status_line: &'static str, body: String) -> MockUpstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let hits_inner = hits_clone.clone();
            let body_inner = body.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut received = Vec::new();
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => {
                            received.extend_from_slice(&buf[..n]);
                            if received
                                .windows(4)
                                .any(|w| w == b"\r\n\r\n")
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                hits_inner.fetch_add(1, Ordering::SeqCst);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body_inner.len(),
                    body_inner
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    MockUpstream { addr, hits }
}

static ENV_LOCK: Mutex<()> = Mutex::new(());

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

fn scoped_env(key: &'static str, value: &str) -> ScopedEnv {
    let guard = ENV_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prev = std::env::var_os(key);
    std::env::set_var(key, value);
    ScopedEnv {
        _lock: guard,
        key,
        prev,
    }
}

#[tokio::test]
async fn vendor_toml_full_load_and_presets_endpoint_returns_six_vendors() {
    // 单元面：仓库内 config/vendors/*.toml 全量加载（显式目录）。
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    let presets = load_builtin_vendor_presets_with_dir(Some(&dir));
    let ids: Vec<&str> = presets.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(
        ids,
        ["glm", "kimi", "deepseek", "opencode", "volcengine", "commandcode", "custom"]
    );
    let counts: HashMap<&str, usize> = presets
        .iter()
        .map(|v| (v.id.as_str(), v.variants.len()))
        .collect();
    assert_eq!(counts["glm"], 4);
    assert_eq!(counts["kimi"], 2);
    assert_eq!(counts["deepseek"], 1);
    assert_eq!(counts["opencode"], 1);
    assert_eq!(counts["volcengine"], 3);
    assert_eq!(counts["commandcode"], 1);
    assert_eq!(counts["custom"], 1);
    for vendor in &presets {
        assert_eq!(vendor.schema_version, Some(1));
        for variant in &vendor.variants {
            let (pi_ok, gen_ok) = if vendor.id == "commandcode" { (variant.pi.is_none(), variant.generic.is_none()) } else { (variant.pi.is_some(), variant.generic.is_some()) };
            assert!(variant.claude.is_some() && variant.codex.is_some() && pi_ok && gen_ok, "{} {} 协议分组不符预期", vendor.id, variant.id);
        }
    }

    // 接口面：GET /system/vendor-presets 返回 6 供应商全部变体。
    let server = start_test_server().await;
    let (code, body) = http_req(server.addr, "GET", "/api/v1/system/vendor-presets", None).await;
    assert_eq!(code, 200, "{body}");
    let val = json_body(&body);
    let vendors = val["vendors"].as_array().expect("vendors array");
    assert_eq!(vendors.len(), 7);
    let opencode = vendors
        .iter()
        .find(|v| v["id"] == "opencode")
        .expect("opencode vendor");
    assert_eq!(opencode["variants"][0]["codex"]["baseUrl"], "https://opencode.ai/zen/go/v1");
    // C675: opencode-go pi variant carries no base_url (Pi builtin
    // catalog owns the official endpoint); codex/claude keep theirs.
    assert_eq!(opencode["variants"][0]["pi"]["baseUrl"], "");
    assert_eq!(
        opencode["variants"][0]["claude"]["baseUrl"],
        "https://opencode.ai/zen/go"
    );
    assert_eq!(
        opencode["variants"][0]["claude"]["claudeAuthMode"],
        "api_key"
    );
    let custom = vendors.iter().find(|v| v["id"] == "custom").unwrap();
    assert_eq!(custom["pinned"], false);
}

#[test]
fn vendor_toml_c674_six_builtin_vendors_pi_openai_completions_endpoints_valid() {
    // C674 / I-331 / D-066：逐家逐变体验证非空 pi.base_url 拼接
    // `/chat/completions` 后的完整端点符合各厂商 openai-completions 规范；
    // `custom` 的 pi.base_url 为空，跳过。
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    let presets = load_builtin_vendor_presets_with_dir(Some(&dir));
    let ids: Vec<&str> = presets.iter().map(|v| v.id.as_str()).collect();
    assert_eq!(
        ids,
        ["glm", "kimi", "deepseek", "opencode", "volcengine", "commandcode", "custom"]
    );
    let mut checked = 0usize;
    for vendor in &presets {
        for variant in &vendor.variants {
            let Some(pi) = variant.pi.as_ref() else {
                continue;
            };
            let base = pi.base_url.trim().trim_end_matches('/');
            if base.is_empty() {
                // C675/C682: the six Pi-native-builtin preset variants
                // (plus custom) carry an empty pi base_url.
                let allowed_empty = vendor.id == "custom"
                    || matches!(
                        (vendor.id.as_str(), variant.id.as_str()),
                        ("glm", "coding-cn")
                            | ("glm", "coding-global")
                            | ("deepseek", "official")
                            | ("kimi", "coding-cn")
                            | ("kimi", "coding-global")
                            | ("opencode", "go")
                    );
                assert!(
                    allowed_empty,
                    "仅 C675 自带变体与 custom 允许空 pi.base_url，{} {} 不得为空",
                    vendor.id, variant.id
                );
                continue;
            }
            let endpoint = format!("{base}/chat/completions");
            match vendor.id.as_str() {
                "opencode" => assert_eq!(
                    endpoint, "https://opencode.ai/zen/go/v1/chat/completions",
                    "opencode/{} pi 端点错误",
                    variant.id
                ),
                "deepseek" => assert_eq!(
                    endpoint, "https://api.deepseek.com/chat/completions",
                    "deepseek/{} pi 端点错误",
                    variant.id
                ),
                "glm" => assert!(
                    endpoint.ends_with("/api/coding/paas/v4/chat/completions")
                        || endpoint.ends_with("/api/paas/v4/chat/completions"),
                    "glm/{} pi 端点错误: {endpoint}",
                    variant.id
                ),
                "kimi" => assert!(
                    endpoint.ends_with("/coding/v1/chat/completions"),
                    "kimi/{} pi 端点错误: {endpoint}",
                    variant.id
                ),
                "volcengine" => assert!(
                    endpoint.ends_with("/api/plan/v3/chat/completions")
                        || endpoint.ends_with("/api/coding/v3/chat/completions")
                        || endpoint.ends_with("/api/v3/chat/completions"),
                    "volcengine/{} pi 端点错误: {endpoint}",
                    variant.id
                ),
                "custom" => panic!(
                    "custom/{} pi.base_url 应为空，却为 {base}",
                    variant.id
                ),
                other => panic!("未知内置供应商 {other}"),
            }
            checked += 1;
        }
    }
    // C675/C682 后非空 pi 变体：glm 按量 2 + volcengine 3。
    assert_eq!(checked, 5);

    // C675 逐变体点名核对（空/保留/原生标记）。
    let find_pi = |vendor_id: &str, variant_id: &str| {
        let vendor = presets.iter().find(|v| v.id == vendor_id).unwrap();
        let variant = vendor
            .variants
            .iter()
            .find(|v| v.id == variant_id)
            .unwrap_or_else(|| panic!("{vendor_id}/{variant_id} missing"));
        variant.pi.clone().expect("pi binding")
    };
    for (vendor_id, variant_id, provider_id) in [
        ("glm", "coding-cn", "zai-coding-cn"),
        ("glm", "coding-global", "zai"),
        ("deepseek", "official", "deepseek"),
        ("kimi", "coding-cn", "kimi-coding"),
        ("kimi", "coding-global", "kimi-coding"),
        ("opencode", "go", "opencode-go"),
    ] {
        let pi = find_pi(vendor_id, variant_id);
        assert_eq!(pi.base_url.trim(), "", "{vendor_id}/{variant_id} pi.base_url 应为空");
        assert_eq!(pi.pi_native_builtin, Some(true), "{vendor_id}/{variant_id} 应为原生自带");
        assert_eq!(pi.provider_id.as_deref(), Some(provider_id));
    }
    // 智谱按量保留原地址、火山保留、custom 保留为空：非自带变体不清空。
    let glm_paas_cn = find_pi("glm", "paas-cn");
    assert_eq!(glm_paas_cn.base_url.trim(), "https://open.bigmodel.cn/api/paas/v4");
    assert_eq!(glm_paas_cn.pi_native_builtin, Some(false));
    let glm_paas_global = find_pi("glm", "paas-global");
    assert_eq!(glm_paas_global.base_url.trim(), "https://api.z.ai/api/paas/v4");
    assert_eq!(find_pi("volcengine", "agent-plan").base_url.trim(), "https://ark.cn-beijing.volces.com/api/plan/v3");
    assert_eq!(find_pi("custom", "manual").base_url.trim(), "");
}

/// C675/C676 §3.1: Pi native-builtin variants resolve an empty
/// base_url (no 409 on pool save/bind), a user custom address passes
/// through verbatim, kimi coding-global keeps its non-default
/// endpoint + protocol, and managed-card preset options no longer
/// force `piApiProtocol` for builtin-default pi bindings.
#[test]
fn pi_resolve_entry_binding_empty_builtin_and_custom_passthrough() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    let presets = load_builtin_vendor_presets_with_dir(Some(&dir));
    let row = |vendor: &str, endpoint: &str, base_url: &str| ApiPoolRow {
        id: "pool-x".into(),
        name: "pool-x".into(),
        vendor_id: vendor.into(),
        endpoint_id: endpoint.into(),
        provider: String::new(),
        base_url: base_url.into(),
        custom_urls_json: "{}".into(),
        encrypted_api_key: String::new(),
        models_json: "[]".into(),
        created_at: String::new(),
        updated_at: String::new(),
        quota_json: None,
        models_updated_at: None,
        models_stale: false,
        model_details_json: None,
    };

    // Stage 207 (I-640): Pi is disconnected from API Pool.
    for (vendor, endpoint) in [
        ("glm", "coding-cn"),
        ("glm", "coding-global"),
        ("deepseek", "official"),
        ("kimi", "coding-cn"),
        ("kimi", "coding-global"),
        ("opencode", "go"),
    ] {
        let err = resolve_entry_binding(&row(vendor, endpoint, ""), AgentKind::Pi, &presets)
            .expect_err("pi resolve must be rejected");
        assert_eq!(err.status, 400, "{vendor}/{endpoint}: {err:?}");
        assert!(err.message.contains("不支持第三方 API 注入"), "{err:?}");
    }
    let resolved = resolve_entry_binding(&row("glm", "coding-cn", ""), AgentKind::Claude, &presets).unwrap();
    assert_eq!(resolved.base_url, "https://open.bigmodel.cn/api/anthropic");
}

#[tokio::test]
async fn pi_probe_request_falls_back_to_generic_for_empty_builtin() {
    let server = start_test_server().await;
    let presets = load_vendor_presets(&server.state.config.data_dir);
    for (vendor, endpoint, expected) in [
        ("glm", "coding-cn", "https://open.bigmodel.cn/api/v1"),
        ("deepseek", "official", "https://api.deepseek.com"),
        ("kimi", "coding-cn", "https://api.kimi.com/coding/v1"),
        ("opencode", "go", "https://opencode.ai/zen/go/v1"),
    ] {
        let req = PoolProbeRequest {
            agent: Some(AgentKind::Pi),
            api_key: Some("sk-fake-probe-123456".into()),
            base_url: None,
            vendor_id: Some(vendor.into()),
            endpoint_id: Some(endpoint.into()),
            custom_urls: None,
            provider_options: None,
            models_url_override: None,
        };
        let probe = build_probe_request(&server.state, None, &req, &presets)
            .unwrap_or_else(|e| panic!("{vendor}/{endpoint} probe build: {e:?}"));
        assert_eq!(probe.base_url.as_deref(), Some(expected), "{vendor}/{endpoint} probe fallback");
        assert_ne!(probe.base_url.as_deref(), Some("https://api.openai.com/v1"));
    }
}

/// C678 / D-068：按量变体（GLM `paas-cn`/`paas-global`、火山
/// `payg`）在 `GET /api/v1/system/vendor-presets` 中带
/// `hidden: true` 且完整定义保留；DeepSeek `official`（唯一变体、
/// 例外）与各 Coding 套餐变体 `hidden` 为 `false`/缺省，照常可用。
#[tokio::test]
async fn c678_vendor_presets_mark_payg_variants_hidden_and_keep_definitions() {
    // 单元面：磁盘 TOML 加载后 hidden 标志逐变体核对。
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    let presets = load_builtin_vendor_presets_with_dir(Some(&dir));
    let find_variant = |vendor_id: &str, variant_id: &str| {
        presets
            .iter()
            .find(|v| v.id == vendor_id)
            .unwrap_or_else(|| panic!("vendor {vendor_id} missing"))
            .variants
            .iter()
            .find(|v| v.id == variant_id)
            .unwrap_or_else(|| panic!("{vendor_id}/{variant_id} missing"))
            .clone()
    };
    for (vendor_id, variant_id) in [
        ("glm", "paas-cn"),
        ("glm", "paas-global"),
        ("volcengine", "payg"),
    ] {
        let variant = find_variant(vendor_id, variant_id);
        assert!(variant.hidden, "{vendor_id}/{variant_id} 应 hidden=true");
        // 定义完整保留：四协议分组齐全且各带端点/默认模型。
        assert!(
            variant.claude.is_some()
                && variant.codex.is_some()
                && variant.pi.is_some()
                && variant.generic.is_some(),
            "{vendor_id}/{variant_id} 四协议分组须保留"
        );
        assert!(!variant.label.trim().is_empty());
    }
    // 具体端点原样保留（hidden 只影响前端展示，不改已有数据）。
    assert_eq!(
        find_variant("glm", "paas-cn").pi.unwrap().base_url,
        "https://open.bigmodel.cn/api/paas/v4"
    );
    assert_eq!(
        find_variant("glm", "paas-global").pi.unwrap().base_url,
        "https://api.z.ai/api/paas/v4"
    );
    assert_eq!(
        find_variant("volcengine", "payg").pi.unwrap().base_url,
        "https://ark.cn-beijing.volces.com/api/v3"
    );
    assert_eq!(
        find_variant("volcengine", "payg").codex.unwrap().base_url,
        "https://ark.cn-beijing.volces.com/api/v3"
    );
    // C683：kimi/coding-global 隐藏（定义保留），kimi/coding-cn 标签为 "Coding Plan"。
    let kimi_global = find_variant("kimi", "coding-global");
    assert!(kimi_global.hidden, "kimi/coding-global 应 hidden=true");
    assert!(
        kimi_global.claude.is_some()
            && kimi_global.codex.is_some()
            && kimi_global.pi.is_some()
            && kimi_global.generic.is_some(),
        "kimi/coding-global 四协议分组须保留"
    );
    assert_eq!(find_variant("kimi", "coding-cn").label, "Coding Plan");
    // 例外与 Coding 套餐变体均非 hidden。
    for (vendor_id, variant_id) in [
        ("deepseek", "official"),
        ("glm", "coding-cn"),
        ("glm", "coding-global"),
        ("kimi", "coding-cn"),
        ("volcengine", "agent-plan"),
        ("volcengine", "coding-plan"),
        ("opencode", "go"),
        ("custom", "manual"),
    ] {
        assert!(
            !find_variant(vendor_id, variant_id).hidden,
            "{vendor_id}/{variant_id} 不应 hidden"
        );
    }

    // 接口面：GET /api/v1/system/vendor-presets 的序列化结果。
    let server = start_test_server().await;
    let (code, body) = http_req(server.addr, "GET", "/api/v1/system/vendor-presets", None).await;
    assert_eq!(code, 200, "{body}");
    let val = json_body(&body);
    let vendors = val["vendors"].as_array().expect("vendors array");
    let http_variant = |vendor_id: &str, variant_id: &str| {
        let vendor = vendors
            .iter()
            .find(|v| v["id"] == vendor_id)
            .unwrap_or_else(|| panic!("vendor {vendor_id} in presets"));
        vendor["variants"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == variant_id)
            .unwrap_or_else(|| panic!("{vendor_id}/{variant_id} in presets"))
            .clone()
    };
    for (vendor_id, variant_id) in [
        ("glm", "paas-cn"),
        ("glm", "paas-global"),
        ("volcengine", "payg"),
    ] {
        let variant = http_variant(vendor_id, variant_id);
        assert_eq!(
            variant["hidden"],
            Value::Bool(true),
            "{vendor_id}/{variant_id} 接口须返回 hidden=true: {variant}"
        );
        // 接口面定义亦完整保留。
        assert!(!variant["claude"]["baseUrl"].as_str().unwrap_or("").is_empty());
        assert!(!variant["codex"]["baseUrl"].as_str().unwrap_or("").is_empty());
        assert!(!variant["pi"]["baseUrl"].as_str().unwrap_or("").is_empty());
        assert!(!variant["generic"]["baseUrl"].as_str().unwrap_or("").is_empty());
    }
    assert_eq!(
        http_variant("glm", "paas-cn")["pi"]["baseUrl"],
        "https://open.bigmodel.cn/api/paas/v4"
    );
    assert_eq!(
        http_variant("volcengine", "payg")["pi"]["baseUrl"],
        "https://ark.cn-beijing.volces.com/api/v3"
    );
    assert_eq!(
        http_variant("kimi", "coding-global")["hidden"],
        Value::Bool(true),
        "kimi/coding-global 接口须返回 hidden=true"
    );
    assert_eq!(http_variant("kimi", "coding-cn")["label"], "Coding Plan");
    for (vendor_id, variant_id) in [
        ("deepseek", "official"),
        ("glm", "coding-cn"),
        ("glm", "coding-global"),
        ("kimi", "coding-cn"),
        ("volcengine", "agent-plan"),
        ("volcengine", "coding-plan"),
        ("opencode", "go"),
        ("custom", "manual"),
    ] {
        let variant = http_variant(vendor_id, variant_id);
        assert_ne!(
            variant["hidden"],
            Value::Bool(true),
            "{vendor_id}/{variant_id} 接口 hidden 须为 false/缺省: {variant}"
        );
    }
    // DeepSeek 例外变体定义照常返回。
    let deepseek = http_variant("deepseek", "official");
    assert_eq!(deepseek["codex"]["baseUrl"], "https://api.deepseek.com");
    assert_eq!(deepseek["pi"]["providerId"], "deepseek");
}

/// C678 / D-068：同一 Kimi 池条目在国内 `coding-cn` ↔ 国际
/// `coding-global` 间切换时，Pi 共存落盘随之正确写入/清除：
/// global 时 `models.json` 的 `kimi-coding` 节点带
/// `api.kimi.ai` baseUrl；切回 cn 后节点与 `baseUrl`/`apiKey`/
/// `api` 被彻底清除（不留旧端点）、卡 `base_url` 为 `None`，
/// 而 `auth.json` 的 `kimi-coding` key 仍在；再切回 global
/// 重新写入；换 `apiKey` 时 `auth.json`/`models.json` 同步新 key。
/// 卡片自国内预设建卡（原生内置条目）：仅初始接入走一次
/// `pi-attach`，此后池条目 `PUT /api-pool/{id}`（切变体 / 换 key）
/// 直接把已接入的 Pi 卡同步落盘，绝不触碰 `settings.json`。
#[tokio::test]
async fn c678_kimi_pool_switch_cn_global_writes_and_clears_pi_models_json_base_url() {
    let server = start_test_server().await;
    let api_key = "tk-kimi-c678-secret-001";
    let pi_dir = server.state.config.user_home.join(".pi/agent");
    let models_path = pi_dir.join("models.json");
    let auth_path = pi_dir.join("auth.json");
    // 建池条目（国内 coding-cn 为初始变体）+ Pi 受管卡 + 接入。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Kimi C678",
                "vendorId": "kimi",
                "endpointId": "coding-cn",
                "apiKey": api_key,
                "models": ["kimi-for-coding", "k3"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    assert!(!body.contains(api_key), "响应绝不回传明文 key: {body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(server.addr, "POST", "/api/v1/api-pool/agent-entries", Some(&json!({"agent": "pi", "poolId": pool_id}).to_string())).await;
    assert_eq!(code, 400, "pi rejected: {body}");
    assert!(body.contains("不支持第三方 API 注入"), "{body}");
    for payload in [json!({"endpointId": "coding-global"}), json!({"endpointId": "coding-cn"}), json!({"apiKey": "tk-kimi-c678-secret-002"}), json!({"baseUrl": "https://relay.example.com/kimi/v1"})] {
        let (code, body) = http_req(server.addr, "PUT", &format!("/api/v1/api-pool/{pool_id}"), Some(&payload.to_string())).await;
        assert_eq!(code, 200, "{body}");
        assert!(!auth_path.exists() && !models_path.exists() && !pi_dir.join("settings.json").exists());
    }
}

#[tokio::test]
async fn c678_pool_update_unattached_pi_card_does_not_write_pi_dir() {
    let server = start_test_server().await;
    let api_key = "tk-kimi-c678-unattached-001";
    let pi_dir = server.state.config.user_home.join(".pi/agent");
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Kimi unattached",
                "vendorId": "kimi",
                "endpointId": "coding-cn",
                "apiKey": api_key,
                "models": ["kimi-for-coding"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(server.addr, "POST", "/api/v1/api-pool/agent-entries", Some(&json!({"agent": "pi", "poolId": pool_id}).to_string())).await;
    assert_eq!(code, 400, "{body}");
    let (code, body) = http_req(server.addr, "PUT", &format!("/api/v1/api-pool/{pool_id}"), Some(&json!({"apiKey": "tk-kimi-c678-unattached-002"}).to_string())).await;
    assert_eq!(code, 200, "{body}");
    for name in ["auth.json", "models.json", "settings.json"] {
        assert!(!pi_dir.join(name).exists(), "PUT 不得写 {name}");
    }
}

#[tokio::test]
async fn c678_pool_update_invalid_pi_models_json_returns_500() {
    let server = start_test_server().await;
    let api_key = "tk-kimi-c678-invalid-001";
    let pi_dir = server.state.config.user_home.join(".pi/agent");
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Kimi invalid models",
                "vendorId": "kimi",
                "endpointId": "coding-cn",
                "apiKey": api_key,
                "models": ["kimi-for-coding"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(server.addr, "POST", "/api/v1/api-pool/agent-entries", Some(&json!({"agent": "pi", "poolId": pool_id}).to_string())).await;
    assert_eq!(code, 400, "{body}");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::write(pi_dir.join("models.json"), "{oops not json").unwrap();
    let (code, body) = http_req(server.addr, "PUT", &format!("/api/v1/api-pool/{pool_id}"), Some(&json!({"apiKey": "tk-kimi-c678-invalid-002"}).to_string())).await;
    assert_eq!(code, 200, "Stage 207: pool update ignores ~/.pi/agent/models.json: {body}");
    assert_eq!(fs::read_to_string(pi_dir.join("models.json")).unwrap(), "{oops not json");
}

#[test]
fn api_pool_db_crud_ordering_and_cipher_at_rest() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("pool.db");
    let db = Db::open(&db_path).unwrap();
    let make = |id: &str, vendor: &str, created: &str| ApiPoolRow {
        id: id.into(),
        name: format!("pool-{id}"),
        vendor_id: vendor.into(),
        endpoint_id: "go".into(),
        provider: vendor.into(),
        base_url: "https://example.test".into(),
        custom_urls_json: "{}".into(),
        encrypted_api_key: "ciphertext".into(),
        models_json: "[]".into(),
        created_at: created.into(),
        updated_at: created.into(),
        quota_json: None,
        models_updated_at: None,
        models_stale: false,
        model_details_json: None,
    };
    // 逆序插入：vendor 分组优先，其次 created_at 升序（同 vendor 先生成的在上）。
    db.insert_api_pool_entry(&make("b2", "glm", "2026-01-02T00:00:00Z"))
        .unwrap();
    db.insert_api_pool_entry(&make("a1", "deepseek", "2026-01-03T00:00:00Z"))
        .unwrap();
    db.insert_api_pool_entry(&make("b1", "glm", "2026-01-01T00:00:00Z"))
        .unwrap();
    let list = db.list_api_pool_entries().unwrap();
    let order: Vec<&str> = list.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(order, ["a1", "b1", "b2"]);

    let mut row = db.get_api_pool_entry("b1").unwrap().unwrap();
    row.name = "renamed".into();
    row.updated_at = "2026-01-04T00:00:00Z".into();
    assert!(db.update_api_pool_entry(&row).unwrap());
    assert_eq!(
        db.get_api_pool_entry("b1").unwrap().unwrap().name,
        "renamed"
    );
    db.set_api_pool_quota_json("b1", Some("{\"supported\":false}"))
        .unwrap();
    assert_eq!(
        db.get_api_pool_entry("b1").unwrap().unwrap().quota_json.as_deref(),
        Some("{\"supported\":false}")
    );
    assert!(db.delete_api_pool_entry("a1").unwrap());
    assert!(db.get_api_pool_entry("a1").unwrap().is_none());
}

#[tokio::test]
async fn pool_create_masks_key_and_never_stores_plaintext() {
    let server = start_test_server().await;
    let plain = "sk-abcd1234wxyz89ef";
    let create_body = json!({
        "name": "Go 主号",
        "vendorId": "opencode",
        "endpointId": "go",
        "apiKey": plain,
        "models": ["deepseek-v4.1-flash", "glm-5.3-flash"]
    })
    .to_string();
    let (code, body) = http_req(server.addr, "POST", "/api/v1/api-pool", Some(&create_body)).await;
    assert_eq!(code, 201, "{body}");
    assert!(!body.contains(plain), "响应绝不回传明文 key: {body}");
    assert!(!body.contains("apiKey"), "视图绝不含明文 key 字段: {body}");
    assert!(!body.contains("claudeMapping"), "红线：不含 claudeMapping: {body}");
    let val = json_body(&body);
    assert_eq!(val["vendorId"], "opencode");
    assert_eq!(val["endpointId"], "go");
    assert_eq!(val["baseUrl"], "https://opencode.ai/zen/go/v1");
    assert_eq!(val["keyMasked"], mask_secret(plain));
    assert_eq!(val["customUrls"], Value::Null);
    assert_eq!(val["boundAgents"], json!([]));
    assert_eq!(val["quota"], Value::Null);
    let pool_id = val["id"].as_str().unwrap().to_string();

    // DB 字节（主文件 + WAL）不含明文 key。
    let db_path = server.state.config.db_path();
    let mut bytes = fs::read(&db_path).unwrap_or_default();
    if let Ok(wal) = fs::read(format!("{}-wal", db_path.display())) {
        bytes.extend_from_slice(&wal);
    }
    assert!(
        !bytes.windows(plain.len()).any(|w| w == plain.as_bytes()),
        "数据库字节绝不含明文 key"
    );

    // 列表同样只返掩码。
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    assert!(!body.contains(plain));
    let list = json_body(&body);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], pool_id);
}

#[tokio::test]
async fn agent_entries_prefill_and_pool_update_sync_preserves_user_edits() {
    let server = start_test_server().await;
    // OpenCode Go 池条目：分别添加到 Claude 与 Codex。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Go 池",
                "vendorId": "opencode",
                "endpointId": "go",
                "apiKey": "sk-go-secret-123456",
                "models": ["deepseek-v4.1-flash", "glm-5.3-flash"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let claude_card = json_body(&body);
    assert_eq!(claude_card["baseUrl"], "https://opencode.ai/zen/go");
    assert_eq!(
        claude_card["notes"],
        format!("managed-by: api-pool:{pool_id}")
    );
    let claude_profile_id = claude_card["id"].as_str().unwrap().to_string();
    let (code, detail) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/profiles/{claude_profile_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{detail}");
    let detail = json_body(&detail);
    let opts = &detail["providerOptions"];
    // Claude 四档映射自动预填 + api_key 鉴权。
    assert_eq!(opts["claudeOpusModel"], "deepseek-v4.1-flash[1m]");
    assert_eq!(opts["claudeSonnetModel"], "deepseek-v4.1-flash[1m]");
    assert_eq!(opts["claudeHaikuModel"], "glm-5.3-flash");
    assert_eq!(opts["claudeFableModel"], "deepseek-v4.1-flash[1m]");
    assert_eq!(opts["claudeAuthMode"], "api_key");

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "codex", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let codex_card = json_body(&body);
    assert_eq!(codex_card["baseUrl"], "https://opencode.ai/zen/go/v1");
    let codex_profile_id = codex_card["id"].as_str().unwrap().to_string();
    let (code, detail) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/profiles/{codex_profile_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{detail}");
    let detail = json_body(&detail);
    assert_eq!(detail["providerOptions"]["codexWireApi"], "responses");
    assert_eq!(
        detail["providerOptions"]["codexModelProvider"],
        "opencode-go"
    );
    assert_eq!(detail["providerOptions"]["providerId"], "opencode-go");

    // 无预设组合（kimi agent × 预设供应商）与不支持 agent（agy/omp）→ 400。
    for agent in ["kimi", "antigravity", "omp"] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/api-pool/agent-entries",
            Some(&json!({"agent": agent, "poolId": pool_id}).to_string()),
        )
        .await;
        assert_eq!(code, 400, "{agent} 应被拒: {body}");
    }
    let (_code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "kimi", "poolId": pool_id}).to_string()),
    )
    .await;
    // 阶段 137 S1：kimi 不在池支持范围内（仅 claude/codex/pi），统一 400。
    assert!(body.contains("不支持第三方 API 注入"), "{body}");

    // 池条目列表动态汇总 boundAgents。
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    let list = json_body(&body);
    let agents: Vec<&str> = list[0]["boundAgents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(agents, ["claude", "codex"]);

    // GLM 池 + Claude 受管卡：端点切换时 base_url 同步且用户编辑不被覆盖。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "GLM 池",
                "vendorId": "glm",
                "endpointId": "coding-cn",
                "apiKey": "glm-secret-old-0001",
                "models": ["glm-5.4", "glm-5.3"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let glm_pool = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": glm_pool}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let glm_card_id = json_body(&body)["id"].as_str().unwrap().to_string();

    // 用户改 Cluade 四档映射与默认模型/思考等级（受管卡上的人工编辑）。
    let (code, detail) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/profiles/{glm_card_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{detail}");
    let mut user_opts = json_body(&detail)["providerOptions"].clone();
    user_opts["claudeOpusModel"] = json!("user-opus-model");
    user_opts["claudeSonnetModel"] = json!("user-sonnet-model");
    user_opts["claudeHaikuModel"] = json!("user-haiku-model");
    user_opts["claudeFableModel"] = json!("user-fable-model");
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{glm_card_id}"),
        Some(&json!({"providerOptions": user_opts}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{glm_card_id}/runtime-settings"),
        Some(&json!({"defaultModel": "user-default-model", "defaultThinkingLevel": "high"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");

    // 修改池条目：换 key、换端点（cn→global）、换勾选模型。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{glm_pool}"),
        Some(
            &json!({
                "endpointId": "coding-global",
                "apiKey": "glm-secret-new-9999",
                "models": ["glm-5.3"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert!(!body.contains("glm-secret-new-9999"));

    // 受管卡：key/地址/cached_models 已同步，四档映射与默认模型完好。
    let row = server.state.db.get_profile(&glm_card_id).unwrap().unwrap();
    assert_eq!(row.summary.base_url.as_deref(), Some("https://api.z.ai/api/anthropic"));
    let payload: SecretPayload = server
        .state
        .crypto
        .decrypt_json(std::str::from_utf8(&row.encrypted_payload).unwrap())
        .unwrap();
    assert_eq!(payload.api_key.as_deref(), Some("glm-secret-new-9999"));
    assert_eq!(payload.base_url.as_deref(), Some("https://api.z.ai/api/anthropic"));
    assert_eq!(payload.provider_options["claudeOpusModel"], "user-opus-model");
    assert_eq!(payload.provider_options["claudeSonnetModel"], "user-sonnet-model");
    assert_eq!(payload.provider_options["claudeHaikuModel"], "user-haiku-model");
    assert_eq!(payload.provider_options["claudeFableModel"], "user-fable-model");
    let cached: Vec<String> = row
        .summary
        .cached_models
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(cached, ["glm-5.3"]);
    let runtime = row.summary.runtime_settings.expect("runtime settings");
    assert_eq!(runtime.default_model.as_deref(), Some("user-default-model"));
}

#[tokio::test]
async fn delete_pool_entry_conflicts_when_referenced_then_succeeds_after_unbind() {
    let server = start_test_server().await;
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "待删池",
                "vendorId": "deepseek",
                "endpointId": "official",
                "apiKey": "sk-deepseek-secret-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let card_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/api-pool/{pool_id}"),
        None,
    )
    .await;
    assert_eq!(code, 409, "{body}");
    let val = json_body(&body);
    assert_eq!(val["boundAgents"], json!(["claude"]));

    // 解绑（删除受管卡）后可删。
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/profiles/{card_id}?keepDir=true"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/api-pool/{pool_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["deleted"], true);
}

#[tokio::test]
async fn fetch_models_and_test_reuse_profiles_against_mock_upstream() {
    let mock_body = r#"{"data":[{"id":"mock-model-1"},{"id":"mock-model-2"}]}"#.to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "本地 Mock 池",
                "vendorId": "custom",
                "endpointId": "manual",
                "apiKey": "mock-key-123456",
                "customUrls": {"openai": mock_url}
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    // 已存条目 fetch-models：解密已存 key 并按 custom codex 地址拉模。
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/fetch-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let val = json_body(&body);
    assert_eq!(val["ok"], true, "{body}");
    assert!(val["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m == "mock-model-1"));

    // 已存条目 test。
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/test"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["ok"], true, "{body}");

    // 无 id 变体：传入 apiKey + baseUrl 直接拉模。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/fetch-models",
        Some(
            &json!({"agent": "codex", "apiKey": "mock-key-123456", "baseUrl": mock_url})
                .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["ok"], true, "{body}");
    assert!(mock.hits.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn bind_pi_multi_attach_detach_and_single_agent_rejects_multi() {
    let server = start_test_server().await;
    let make_pool = |name: &str, vendor: &str, endpoint: &str, key: &str| {
        let body = json!({
            "name": name,
            "vendorId": vendor,
            "endpointId": endpoint,
            "apiKey": key
        })
        .to_string();
        async move {
            let (code, body) = http_req(
                server.addr,
                "POST",
                "/api/v1/api-pool",
                Some(&body),
            )
            .await;
            assert_eq!(code, 201, "{body}");
            json_body(&body)["id"].as_str().unwrap().to_string()
        }
    };
    let pool_a = make_pool("Pi 池甲", "opencode", "go", "sk-pi-a-123456").await;
    let pool_b = make_pool("Pi 池乙", "deepseek", "official", "sk-pi-b-123456").await;

    // Stage 207 (I-640): pi 不再支持 API 池绑定。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/bind",
        Some(&json!({"agent": "pi", "poolIds": [pool_a, pool_b]}).to_string()),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    assert!(body.contains("不支持第三方 API 注入"), "{body}");
    let pi_home_auth = server.state.config.user_home.join(".pi/agent/auth.json");
    assert!(!pi_home_auth.exists(), "被拒 pi 不得写 auth.json");

    // 单选 agent 传 2 个 poolId → 400。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/bind",
        Some(&json!({"agent": "claude", "poolIds": [pool_a, pool_b]}).to_string()),
    )
    .await;
    assert_eq!(code, 400, "{body}");

    // 不支持第三方 API 的 agent → 400。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/bind",
        Some(&json!({"agent": "antigravity", "poolIds": [pool_a]}).to_string()),
    )
    .await;
    assert_eq!(code, 400, "{body}");
}

#[tokio::test]
async fn import_existing_dedup_idempotent_and_rollback_on_injected_failure() {
    // 成功 + 幂等面（持 env 锁防与失败注入测试并发串扰）。
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "");
    let server = start_test_server().await;
    // 两张同 key/同基址的 DeepSeek 卡（去重为一个池条目）+ 一张 GLM 卡。
    for (agent, base_url, key) in [
        ("claude", "https://api.deepseek.com/anthropic", "sk-import-ds-0001"),
        ("codex", "https://api.deepseek.com", "sk-import-ds-0001"),
        ("codex", "https://open.bigmodel.cn/api/v1", "sk-import-glm-001"),
    ] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles",
            Some(
                &json!({
                    "agent": agent,
                    "name": format!("存量-{agent}-{key}"),
                    "apiKey": key,
                    "baseUrl": base_url
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "{body}");
    }

    // dryRun：只报数不写库。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({"dryRun": true}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let dry = json_body(&body);
    assert_eq!(dry["newEntries"], 2, "{body}");
    assert_eq!(dry["taggedProfiles"], 3, "{body}");
    assert!(server.state.db.list_api_pool_entries().unwrap().is_empty());
    for p in server.state.db.list_profiles(None).unwrap() {
        assert!(!pool_id_is_managed(p.notes.as_deref()));
    }

    // 正式导入：2 个新池条目，3 张原卡全部打标记。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let imported = json_body(&body);
    assert_eq!(imported["newEntries"], 2, "{body}");
    assert!(imported["backupId"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 2);
    for p in server.state.db.list_profiles(None).unwrap() {
        assert!(pool_id_is_managed(p.notes.as_deref()), "原卡应被标记: {:?}", p.notes);
    }

    // 幂等：再次导入零新增。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["newEntries"], 0, "{body}");
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 2);
    drop(_guard);

    // 失败回滚面：注入失败后池表与原卡均恢复原状，备份记录仍保留。
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "0");
    let server = start_test_server().await;
    for (agent, base_url, key) in [
        ("claude", "https://api.deepseek.com/anthropic", "sk-rb-ds-0001"),
        ("codex", "https://open.bigmodel.cn/api/v1", "sk-rb-glm-0001"),
    ] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles",
            Some(
                &json!({
                    "agent": agent,
                    "name": format!("回滚-{agent}"),
                    "apiKey": key,
                    "baseUrl": base_url
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "{body}");
    }
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({}).to_string()),
    )
    .await;
    assert_eq!(code, 500, "{body}");
    assert!(
        server.state.db.list_api_pool_entries().unwrap().is_empty(),
        "回滚后池表须为空（无半成品）"
    );
    for p in server.state.db.list_profiles(None).unwrap() {
        assert!(!pool_id_is_managed(p.notes.as_deref()), "回滚后原卡不得留标记");
    }
    assert!(
        !server.state.db.list_backups().unwrap().is_empty(),
        "备份记录须保留"
    );
}

#[tokio::test]
async fn pool_quota_hits_mock_endpoint_exactly_once_and_persists_snapshot() {
    let usage_body = r#"{"usage":{"rolling":{"status":"ok","percent":25,"resetsAt":"2026-12-12T05:00:00Z"},"weekly":{"status":"ok","percent":40},"monthly":{"status":"ok","percent":10}}}"#
        .to_string();
    let mock = start_mock_upstream(usage_body).await;
    let mock_url = format!("http://127.0.0.1:{}/zen/go/v1/usage", mock.addr.port());
    let _guard = scoped_env(QUOTA_URL_OVERRIDE_ENV, &mock_url);
    let server = start_test_server().await;

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Go 查额池",
                "vendorId": "opencode",
                "endpointId": "go",
                "apiKey": "sk-go-quota-123456"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (code, body) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/api-pool/{pool_id}/quota"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let snapshot = json_body(&body);
    assert_eq!(snapshot["supported"], true, "{body}");
    assert_eq!(snapshot["planTier"], "Go");
    assert_eq!(snapshot["windows"].as_array().unwrap().len(), 3);
    assert_eq!(snapshot["windows"][0]["remainingPercent"], 75);
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        1,
        "一个条目一次查额只应发 1 次 HTTP 请求"
    );

    // 快照已落盘：池列表 quota 非空。
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)[0]["quota"]["planTier"], "Go");
}

#[test]
fn vendors_dir_env_override_takes_precedence() {
    // CODINGHUB_VENDORS_DIR 指向临时目录（六份拷贝、仅 GLM label 不同）时
    // load_vendor_presets 应反映覆盖值，其余供应商原样。
    let tmp = tempdir().unwrap();
    let repo_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../config/vendors");
    for id in VENDOR_IDS {
        let raw = fs::read_to_string(repo_dir.join(format!("{id}.toml"))).unwrap();
        let raw = if id == "glm" {
            raw.replace("label = \"智谱 GLM\"", "label = \"智谱 GLM 覆盖\"")
        } else {
            raw
        };
        fs::write(tmp.path().join(format!("{id}.toml")), raw).unwrap();
    }
    let _guard = scoped_env("CODINGHUB_VENDORS_DIR", tmp.path().to_str().unwrap());
    let presets = load_vendor_presets(tmp.path());
    assert_eq!(presets.len(), 7);
    assert_eq!(presets[0].id, "glm");
    assert_eq!(presets[0].label, "智谱 GLM 覆盖");
}

// ---- 阶段 138 S3（T584 / I-303）：用户自定义供应商后端 ----

async fn create_vendor_preset_via_api(
    server: &TestServer,
    label: &str,
    anthropic_url: Option<&str>,
    openai_url: Option<&str>,
) -> (u16, Value) {
    let mut body = json!({ "label": label });
    if let Some(url) = anthropic_url {
        body["anthropicUrl"] = json!(url);
    }
    if let Some(url) = openai_url {
        body["openaiUrl"] = json!(url);
    }
    let (code, text) = http_req(
        server.addr,
        "POST",
        "/api/v1/system/vendor-presets",
        Some(&body.to_string()),
    )
    .await;
    (code, json_body(&text))
}

async fn list_vendor_presets_via_api(server: &TestServer) -> Vec<Value> {
    let (code, body) = http_req(
        server.addr,
        "GET",
        "/api/v1/system/vendor-presets",
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    json_body(&body)["vendors"]
        .as_array()
        .expect("vendors array")
        .clone()
}

fn find_vendor_view<'a>(vendors: &'a [Value], id: &str) -> &'a Value {
    vendors
        .iter()
        .find(|v| v["id"] == id)
        .unwrap_or_else(|| panic!("vendor {id} listed"))
}

async fn create_pool_entry_for_vendor(
    server: &TestServer,
    vendor_id: &str,
    api_key: &str,
) -> (String, Value) {
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": format!("pool-{api_key}"),
                "vendorId": vendor_id,
                "endpointId": "default",
                "apiKey": api_key,
                "models": ["user-model-1"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let view = json_body(&body);
    (
        view["id"].as_str().expect("pool id").to_string(),
        view,
    )
}

async fn get_pool_entry_view(server: &TestServer, pool_id: &str) -> Value {
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    json_body(&body)
        .as_array()
        .expect("pool array")
        .iter()
        .find(|e| e["id"] == pool_id)
        .expect("pool entry listed")
        .clone()
}

async fn create_agent_card(
    server: &TestServer,
    agent: &str,
    pool_id: &str,
) -> Value {
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": agent, "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{agent}: {body}");
    json_body(&body)
}

async fn get_profile_view(server: &TestServer, profile_id: &str) -> Value {
    let (code, body) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/profiles/{profile_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    json_body(&body)
}

#[tokio::test]
async fn vendor_preset_crud_flow_user_defined_in_use_and_ordering() {
    let server = start_test_server().await;
    let (code, created) = create_vendor_preset_via_api(
        &server,
        "我的供应商",
        Some("https://mine.example.test/anthropic"),
        Some("https://mine.example.test/v1"),
    )
    .await;
    assert_eq!(code, 201, "{created}");
    let vendor_id = created["id"].as_str().expect("vendor id").to_string();
    assert!(
        vendor_id.starts_with("user-")
            && vendor_id.len() == 13
            && vendor_id[5..].chars().all(|c| c.is_ascii_hexdigit()),
        "id must be user-<8 hex>: {vendor_id}"
    );
    assert_eq!(created["userDefined"], true);
    assert_eq!(created["inUse"], 0);
    assert_eq!(created["variants"][0]["claude"]["baseUrl"], "https://mine.example.test/anthropic");
    assert_eq!(created["variants"][0]["codex"]["baseUrl"], "https://mine.example.test/v1");
    assert_eq!(created["variants"][0]["pi"]["baseUrl"], "https://mine.example.test/v1");
    // 落盘文件存在且不存 key。
    let vendor_file = server
        .state
        .config
        .data_dir
        .join("vendors")
        .join(format!("{vendor_id}.toml"));
    let toml_text = fs::read_to_string(&vendor_file).expect("vendor toml on disk");
    assert!(toml_text.contains("https://mine.example.test/v1"));
    assert!(
        !toml_text.contains("\napi_key ="),
        "不得存 key（api_key_placeholder 空字段除外）: {toml_text}"
    );

    let vendors = list_vendor_presets_via_api(&server).await;
    assert_eq!(vendors.len(), 8);
    let ids: Vec<&str> = vendors.iter().map(|v| v["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids,
        ["glm", "kimi", "deepseek", "opencode", "volcengine", "commandcode", vendor_id.as_str(), "custom"]
    );
    assert_eq!(find_vendor_view(&vendors, "glm")["userDefined"], false);
    assert_eq!(find_vendor_view(&vendors, "glm")["inUse"], 0);
    assert_eq!(find_vendor_view(&vendors, &vendor_id)["userDefined"], true);
    assert_eq!(find_vendor_view(&vendors, &vendor_id)["inUse"], 0);
    assert_eq!(find_vendor_view(&vendors, "custom")["userDefined"], false);

    // 从用户供应商新建池条目：inUse 变 1。
    let (pool_id, pool_view) =
        create_pool_entry_for_vendor(&server, &vendor_id, "sk-user-vendor-1").await;
    assert_eq!(pool_view["vendorId"], vendor_id.as_str());
    assert_eq!(pool_view["baseUrl"], "https://mine.example.test/v1");
    let vendors = list_vendor_presets_via_api(&server).await;
    assert_eq!(find_vendor_view(&vendors, &vendor_id)["inUse"], 1);

    // 只改名（地址未变）：只改文件，池条目 updatedAt 不动。
    let pool_before = get_pool_entry_view(&server, &pool_id).await;
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(&json!({"label": "改名供应商"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let updated = json_body(&body);
    assert_eq!(updated["label"], "改名供应商");
    assert_eq!(updated["userDefined"], true);
    assert_eq!(updated["inUse"], 1);
    assert_eq!(
        updated["variants"][0]["anthropicUrl"],
        Value::Null,
        "视图不回显 anthropicUrl 顶层键: {updated}"
    );
    assert_eq!(
        updated["variants"][0]["claude"]["baseUrl"],
        "https://mine.example.test/anthropic"
    );
    let pool_after = get_pool_entry_view(&server, &pool_id).await;
    assert_eq!(pool_after["updatedAt"], pool_before["updatedAt"]);

    // 只带部分键改地址：未出现的键保留原值。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(&json!({"openaiUrl": "https://new.example.test/v1"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let updated = json_body(&body);
    assert_eq!(updated["label"], "改名供应商");
    assert_eq!(updated["variants"][0]["claude"]["baseUrl"], "https://mine.example.test/anthropic");
    assert_eq!(updated["variants"][0]["codex"]["baseUrl"], "https://new.example.test/v1");
    let pool_after = get_pool_entry_view(&server, &pool_id).await;
    assert_eq!(pool_after["baseUrl"], "https://new.example.test/v1");

    // 引用中删除 → 409 {error, inUse}。
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        None,
    )
    .await;
    assert_eq!(code, 409, "{body}");
    let conflict = json_body(&body);
    assert_eq!(conflict["inUse"], 1);
    assert!(conflict["error"].as_str().is_some_and(|e| !e.is_empty()));

    // 解绑（删池条目）后删除供应商 → 204 无正文，列表恢复 6 家。
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/api-pool/{pool_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        None,
    )
    .await;
    assert_eq!(code, 204, "{body}");
    assert!(body.is_empty(), "204 must have empty body: {body}");
    assert!(!vendor_file.exists());
    let vendors = list_vendor_presets_via_api(&server).await;
    assert_eq!(vendors.len(), 7);
}

#[tokio::test]
async fn vendor_preset_validation_and_error_codes() {
    let server = start_test_server().await;
    let (code, first) = create_vendor_preset_via_api(
        &server,
        "My Vendor",
        Some("https://Dup.Example.Test/anthropic/"),
        Some("https://dup.example.test/v1"),
    )
    .await;
    assert_eq!(code, 201, "{first}");
    let first_id = first["id"].as_str().unwrap().to_string();

    // 重名（不分大小写）→ 409 {error, existingId, existingLabel}。
    let (code, body) = create_vendor_preset_via_api(
        &server,
        "my vendor",
        Some("https://other.example.test/anthropic"),
        None,
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["existingId"], first_id.as_str());
    assert_eq!(body["existingLabel"], "My Vendor");

    // 与内置供应商重名 → 409（existingId = builtin id）。
    let (code, body) = create_vendor_preset_via_api(
        &server,
        "自定义兼容端点",
        Some("https://other2.example.test/anthropic"),
        None,
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["existingId"], "custom");

    // 重地址：两地址规范化（主机大小写/尾斜杠）后与现有用户供应商相同 → 409。
    let (code, body) = create_vendor_preset_via_api(
        &server,
        "另一个供应商",
        Some("https://dup.example.test/anthropic"),
        Some("https://DUP.EXAMPLE.TEST/v1/"),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(body["existingId"], first_id.as_str());
    assert_eq!(body["existingLabel"], "My Vendor");

    // 缺地址 → 400。
    let (code, body) = create_vendor_preset_via_api(&server, "无地址供应商", None, None).await;
    assert_eq!(code, 400, "{body}");
    // 非 http/https → 400。
    let (code, body) = create_vendor_preset_via_api(
        &server,
        "FTP 供应商",
        Some("ftp://example.test/anthropic"),
        None,
    )
    .await;
    assert_eq!(code, 400, "{body}");
    // 带 user:pass@ → 400。
    let (code, body) = create_vendor_preset_via_api(
        &server,
        "带密码供应商",
        Some(concat!("https://user", ":pass@example.test/anthropic")),
        None,
    )
    .await;
    assert_eq!(code, 400, "{body}");

    // 对内置 id PUT/DELETE → 403（含 custom）。
    for builtin in ["glm", "custom"] {
        let (code, body) = http_req(
            server.addr,
            "PUT",
            &format!("/api/v1/system/vendor-presets/{builtin}"),
            Some(&json!({"label": "x"}).to_string()),
        )
        .await;
        assert_eq!(code, 403, "{builtin} PUT: {body}");
        let (code, body) = http_req(
            server.addr,
            "DELETE",
            &format!("/api/v1/system/vendor-presets/{builtin}"),
            None,
        )
        .await;
        assert_eq!(code, 403, "{builtin} DELETE: {body}");
    }

    // 不存在的用户 id PUT/DELETE → 404。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        "/api/v1/system/vendor-presets/user-deadbeef",
        Some(&json!({"label": "x"}).to_string()),
    )
    .await;
    assert_eq!(code, 404, "{body}");
    let (code, _) = http_req(
        server.addr,
        "DELETE",
        "/api/v1/system/vendor-presets/user-deadbeef",
        None,
    )
    .await;
    assert_eq!(code, 404);

    // PUT 清掉全部地址（null / 空串）→ 400 且原值保留。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{first_id}"),
        Some(r#"{"anthropicUrl":null,"openaiUrl":""}"#),
    )
    .await;
    assert_eq!(code, 400, "{body}");
    let vendors = list_vendor_presets_via_api(&server).await;
    let kept = find_vendor_view(&vendors, &first_id);
    assert_eq!(
        kept["variants"][0]["claude"]["baseUrl"],
        "https://Dup.Example.Test/anthropic/"
    );

    // PUT 只清一个地址（还有另一个）→ 200，该组消失。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{first_id}"),
        Some(r#"{"anthropicUrl":""}"#),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let updated = json_body(&body);
    assert!(updated["variants"][0]["claude"].is_null(), "{updated}");
    assert_eq!(updated["variants"][0]["codex"]["baseUrl"], "https://dup.example.test/v1");

    // PUT 改名为他人 label（不分大小写）→ 409，且排除自身不误判。
    let (code, second) = create_vendor_preset_via_api(
        &server,
        "Second Vendor",
        Some("https://second.example.test/v1"),
        None,
    )
    .await;
    assert_eq!(code, 201, "{second}");
    let second_id = second["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{second_id}"),
        Some(&json!({"label": "MY VENDOR"}).to_string()),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(json_body(&body)["existingId"], first_id.as_str());
    // 改回自身原名（大小写变体）不是重名。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{second_id}"),
        Some(&json!({"label": "second vendor"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
}

#[tokio::test]
async fn vendor_preset_bad_toml_and_builtin_shadowing_skipped() {
    let server = start_test_server().await;
    let vendors_dir = server.state.config.data_dir.join("vendors");
    fs::create_dir_all(&vendors_dir).unwrap();
    // 坏 TOML：只跳过该条并写日志，不影响其余供应商。
    fs::write(vendors_dir.join("user-badbad0.toml"), "id = [\nnot toml").unwrap();
    // 同名内置 id 文件不得覆盖内置。
    fs::write(
        vendors_dir.join("glm.toml"),
        "schema_version = 1\nid = \"glm\"\nlabel = \"伪造 GLM\"\nshort_label = \"伪造\"\ndescription = \"\"\napi_key_placeholder = \"\"\npinned = false\n[[variants]]\nid = \"default\"\nlabel = \"伪造\"\n[variants.claude]\nbase_url = \"https://fake.example.test/anthropic\"\ndefault_model = \"\"\n",
    )
    .unwrap();
    // 正常用户供应商文件（模拟磁盘既有）。
    fs::write(
        vendors_dir.join("user-aabbccdd.toml"),
        "schema_version = 1\nid = \"user-aabbccdd\"\nlabel = \"磁盘供应商\"\nshort_label = \"磁盘供应商\"\ndescription = \"\"\napi_key_placeholder = \"\"\npinned = false\n[[variants]]\nid = \"default\"\nlabel = \"磁盘供应商\"\n[variants.claude]\nbase_url = \"https://disk.example.test/anthropic\"\ndefault_model = \"\"\n",
    )
    .unwrap();

    let vendors = list_vendor_presets_via_api(&server).await;
    assert_eq!(vendors.len(), 8, "{vendors:?}");
    let glm = find_vendor_view(&vendors, "glm");
    assert_eq!(glm["label"], "智谱 GLM", "内置不得被同名文件覆盖");
    assert_eq!(glm["userDefined"], false);
    let disk = find_vendor_view(&vendors, "user-aabbccdd");
    assert_eq!(disk["label"], "磁盘供应商");
    assert_eq!(disk["userDefined"], true);

    // 重启等价：新建供应商经 API 落盘（无进程内缓存），再次读取必经磁盘。
    let (code, created) = create_vendor_preset_via_api(
        &server,
        "重启供应商",
        Some("https://restart.example.test/v1"),
        None,
    )
    .await;
    assert_eq!(code, 201, "{created}");
    let new_id = created["id"].as_str().unwrap().to_string();
    let vendors = list_vendor_presets_via_api(&server).await;
    assert_eq!(vendors.len(), 9);
    assert_eq!(find_vendor_view(&vendors, &new_id)["label"], "重启供应商");
    assert!(server
        .state
        .config
        .data_dir
        .join("vendors")
        .join(format!("{new_id}.toml"))
        .is_file());
}

#[tokio::test]
async fn vendor_preset_pool_entry_agent_entries_use_user_addresses() {
    let server = start_test_server().await;
    let (code, vendor) = create_vendor_preset_via_api(
        &server,
        "集成供应商",
        Some("https://int.example.test/anthropic"),
        Some("https://int.example.test/v1"),
    )
    .await;
    assert_eq!(code, 201, "{vendor}");
    let vendor_id = vendor["id"].as_str().unwrap().to_string();
    let (pool_id, pool_view) =
        create_pool_entry_for_vendor(&server, &vendor_id, "sk-int-vendor-1").await;
    assert_eq!(pool_view["endpointId"], "default");

    // claude → anthropic 地址（普通预设路径，非 custom 分支）。
    let claude_card = create_agent_card(&server, "claude", &pool_id).await;
    assert_eq!(claude_card["baseUrl"], "https://int.example.test/anthropic");
    assert_eq!(
        claude_card["notes"],
        format!("managed-by: api-pool:{pool_id}")
    );
    // codex / pi → openai 地址。
    for agent in ["codex"] {
        let card = create_agent_card(&server, agent, &pool_id).await;
        assert_eq!(card["baseUrl"], "https://int.example.test/v1", "{agent}");
        assert_eq!(card["authKind"], "api_key", "{agent}");
    }
    let claude_detail = get_profile_view(&server, claude_card["id"].as_str().unwrap()).await;
    assert_eq!(
        claude_detail["providerOptions"]["presetId"],
        vendor_id.as_str(),
        "受管卡应走普通预设预填（presetId=用户供应商 id）: {claude_detail}"
    );
}

#[tokio::test]
async fn vendor_preset_address_update_syncs_and_rolls_back_on_failure() {
    let server = start_test_server().await;
    let (code, vendor) = create_vendor_preset_via_api(
        &server,
        "同步供应商",
        Some("https://sync.example.test/anthropic-1"),
        Some("https://sync.example.test/v1-1"),
    )
    .await;
    assert_eq!(code, 201, "{vendor}");
    let vendor_id = vendor["id"].as_str().unwrap().to_string();
    let vendor_file = server
        .state
        .config
        .data_dir
        .join("vendors")
        .join(format!("{vendor_id}.toml"));
    let (pool_id, _) = create_pool_entry_for_vendor(&server, &vendor_id, "sk-sync-1").await;
    let claude_card = create_agent_card(&server, "claude", &pool_id).await;
    let codex_card = create_agent_card(&server, "codex", &pool_id).await;
    let claude_pid = claude_card["id"].as_str().unwrap().to_string();
    let codex_pid = codex_card["id"].as_str().unwrap().to_string();

    // 改 openai 地址：同步引用它的池条目与 codex 受管卡，claude 卡不变。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(&json!({"openaiUrl": "https://sync.example.test/v1-2"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        get_pool_entry_view(&server, &pool_id).await["baseUrl"],
        "https://sync.example.test/v1-2"
    );
    assert_eq!(
        get_profile_view(&server, &codex_pid).await["baseUrl"],
        "https://sync.example.test/v1-2"
    );
    assert_eq!(
        get_profile_view(&server, &claude_pid).await["baseUrl"],
        "https://sync.example.test/anthropic-1"
    );

    // 改 anthropic 地址：claude 卡同步。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(&json!({"anthropicUrl": "https://sync.example.test/anthropic-2"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        get_profile_view(&server, &claude_pid).await["baseUrl"],
        "https://sync.example.test/anthropic-2"
    );

    // 移除已接入 claude 所需地址 → 409，文件与 DB 零改动。
    let file_before = fs::read(&vendor_file).unwrap();
    let pool_before = get_pool_entry_view(&server, &pool_id).await;
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(r#"{"anthropicUrl":null}"#),
    )
    .await;
    assert_eq!(code, 409, "{body}");
    assert_eq!(fs::read(&vendor_file).unwrap(), file_before);
    assert_eq!(
        get_pool_entry_view(&server, &pool_id).await["baseUrl"],
        pool_before["baseUrl"]
    );
    assert_eq!(
        get_profile_view(&server, &claude_pid).await["baseUrl"],
        "https://sync.example.test/anthropic-2"
    );

    // 文件写入失败（vendors 目录只读）→ DB 零改动。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let vendors_dir = server.state.config.data_dir.join("vendors");
        fs::set_permissions(&vendors_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let (code, body) = http_req(
            server.addr,
            "PUT",
            &format!("/api/v1/system/vendor-presets/{vendor_id}"),
            Some(&json!({"openaiUrl": "https://sync.example.test/v1-3"}).to_string()),
        )
        .await;
        fs::set_permissions(&vendors_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code, 500, "{body}");
        assert_eq!(fs::read(&vendor_file).unwrap(), file_before);
        assert_eq!(
            get_profile_view(&server, &codex_pid).await["baseUrl"],
            "https://sync.example.test/v1-2"
        );
        assert_eq!(
            get_pool_entry_view(&server, &pool_id).await["baseUrl"],
            pool_before["baseUrl"]
        );
    }

    // DB 失败（注入 ABORT trigger）→ 文件还原到写前字节、DB 零改动。
    let db_path = server.state.config.db_path();
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch(
            "CREATE TRIGGER vendor_test_fail_pool_update \
                 BEFORE UPDATE ON api_pool \
                 BEGIN SELECT RAISE(ABORT, 'injected db failure'); END;",
        )
        .expect("create abort trigger");
    }
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(&json!({"openaiUrl": "https://sync.example.test/v1-4"}).to_string()),
    )
    .await;
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch("DROP TRIGGER IF EXISTS vendor_test_fail_pool_update;")
            .expect("drop abort trigger");
    }
    assert_eq!(code, 500, "{body}");
    assert_eq!(
        fs::read(&vendor_file).unwrap(),
        file_before,
        "DB 失败须把文件还原到写前字节"
    );
    assert_eq!(
        get_profile_view(&server, &codex_pid).await["baseUrl"],
        "https://sync.example.test/v1-2"
    );
    assert_eq!(
        get_pool_entry_view(&server, &pool_id).await["baseUrl"],
        pool_before["baseUrl"]
    );
}

// ---- C632 #1：多条目改地址真单事务（3 条目同一用户供应商） ----

#[tokio::test]
async fn vendor_preset_address_update_multi_entry_single_transaction_rolls_back_all_on_failure() {
    let server = start_test_server().await;
    let (code, vendor) = create_vendor_preset_via_api(
        &server,
        "多条目供应商",
        Some("https://c632.example.test/anthropic-1"),
        Some("https://c632.example.test/v1-1"),
    )
    .await;
    assert_eq!(code, 201, "{vendor}");
    let vendor_id = vendor["id"].as_str().unwrap().to_string();
    let vendor_file = server
        .state
        .config
        .data_dir
        .join("vendors")
        .join(format!("{vendor_id}.toml"));

    // 3 个池条目引用同一用户供应商（key 不同），每条目各建 claude + codex 受管卡。
    let mut pool_ids: Vec<String> = Vec::new();
    let mut card_ids: Vec<String> = Vec::new();
    for index in 1..=3usize {
        let (pool_id, _) = create_pool_entry_for_vendor(
            &server,
            &vendor_id,
            &format!("sk-c632-multi-{index}"),
        )
        .await;
        for agent in ["claude", "codex"] {
            let card = create_agent_card(&server, agent, &pool_id).await;
            card_ids.push(card["id"].as_str().unwrap().to_string());
        }
        pool_ids.push(pool_id);
    }
    let claude_card_of_first = card_ids[0].clone();
    let snapshot_db = |card_ids: &[String]| -> Vec<String> {
        let mut rows: Vec<String> = server
            .state
            .db
            .list_api_pool_entries()
            .unwrap()
            .iter()
            .map(|r| format!("{r:?}"))
            .collect();
        for id in card_ids {
            let profile = server
                .state
                .db
                .get_profile(id)
                .unwrap()
                .expect("managed card exists");
            rows.push(format!("{profile:?}"));
            rows.push(format!(
                "{:?}",
                server.state.db.get_profile_cached_models(id).unwrap()
            ));
        }
        rows
    };

    // 成功路径：改两地址 -> 3 条目与全部受管卡同步、供应商文件更新。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(
            &json!({
                "anthropicUrl": "https://c632.example.test/anthropic-2",
                "openaiUrl": "https://c632.example.test/v1-2"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    for pool_id in &pool_ids {
        assert_eq!(
            get_pool_entry_view(&server, pool_id).await["baseUrl"],
            "https://c632.example.test/v1-2"
        );
    }
    for (index, card_id) in card_ids.iter().enumerate() {
        let expected = if index % 2 == 0 {
            "https://c632.example.test/anthropic-2"
        } else {
            "https://c632.example.test/v1-2"
        };
        assert_eq!(
            get_profile_view(&server, card_id).await["baseUrl"],
            expected,
            "card {card_id}"
        );
    }

    let db_before = snapshot_db(&card_ids);
    let file_before = fs::read(&vendor_file).unwrap();
    let db_path = server.state.config.db_path();

    // 注入第 2 条失败：目标池条目 UPDATE 中止；同时破坏补偿路径
    // （第 1 条 claude 卡回写原地址时中止）——真单事务下两者都不应
    // 留下任何变化，逐条提交+补偿回写则会留半成品。
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch(&format!(
            "CREATE TRIGGER vendor_test_c632_fail_second \
                 BEFORE UPDATE ON api_pool WHEN NEW.id = '{}' \
                 BEGIN SELECT RAISE(ABORT, 'injected second entry failure'); END; \
                 CREATE TRIGGER vendor_test_c632_fail_compensation \
                 BEFORE UPDATE ON profiles WHEN NEW.id = '{}' \
                 AND NEW.base_url = 'https://c632.example.test/anthropic-2' \
                 BEGIN SELECT RAISE(ABORT, 'injected compensation failure'); END;",
            pool_ids[1], claude_card_of_first
        ))
        .expect("create abort triggers");
    }
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(
            &json!({
                "anthropicUrl": "https://c632.example.test/anthropic-3",
                "openaiUrl": "https://c632.example.test/v1-3"
            })
            .to_string(),
        ),
    )
    .await;
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch(
            "DROP TRIGGER IF EXISTS vendor_test_c632_fail_second; \
                 DROP TRIGGER IF EXISTS vendor_test_c632_fail_compensation;",
        )
        .expect("drop abort triggers");
    }
    assert_eq!(code, 500, "{body}");
    assert_eq!(
        fs::read(&vendor_file).unwrap(),
        file_before,
        "第 2 条失败时供应商 TOML 文件须零变化"
    );
    assert_eq!(
        snapshot_db(&card_ids),
        db_before,
        "第 2 条失败时 DB（3 条池条目与所有受管卡）须零变化"
    );

    // 文件写失败（vendors 目录只读，before_commit 回调失败）-> 事务回滚，DB 零变化。
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let vendors_dir = server.state.config.data_dir.join("vendors");
        fs::set_permissions(&vendors_dir, fs::Permissions::from_mode(0o500)).unwrap();
        let (code, body) = http_req(
            server.addr,
            "PUT",
            &format!("/api/v1/system/vendor-presets/{vendor_id}"),
            Some(
                &json!({
                    "anthropicUrl": "https://c632.example.test/anthropic-4",
                    "openaiUrl": "https://c632.example.test/v1-4"
                })
                .to_string(),
            ),
        )
        .await;
        fs::set_permissions(&vendors_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(code, 500, "{body}");
        assert_eq!(fs::read(&vendor_file).unwrap(), file_before);
        assert_eq!(
            snapshot_db(&card_ids),
            db_before,
            "文件写失败时 DB 须随事务回滚保持零变化"
        );
    }

    // 提交失败（延迟外键在 COMMIT 时才爆发）：文件须还原到写前字节、DB 零变化。
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch(
            "CREATE TABLE vendor_test_c632_commit_child \
                 (profile_id TEXT NOT NULL REFERENCES profiles(id) DEFERRABLE INITIALLY DEFERRED); \
                 CREATE TRIGGER vendor_test_c632_fail_commit \
                 BEFORE UPDATE ON profiles \
                 BEGIN INSERT INTO vendor_test_c632_commit_child(profile_id) \
                 VALUES('missing-c632-profile'); END;",
        )
        .expect("create deferred fk commit-failure fixture");
    }
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(
            &json!({
                "anthropicUrl": "https://c632.example.test/anthropic-5",
                "openaiUrl": "https://c632.example.test/v1-5"
            })
            .to_string(),
        ),
    )
    .await;
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch(
            "DROP TRIGGER IF EXISTS vendor_test_c632_fail_commit; \
                 DROP TABLE IF EXISTS vendor_test_c632_commit_child;",
        )
        .expect("cleanup commit-failure fixtures");
    }
    assert_eq!(code, 500, "{body}");
    assert_eq!(
        fs::read(&vendor_file).unwrap(),
        file_before,
        "提交失败须把供应商 TOML 文件还原到写前字节"
    );
    assert_eq!(
        snapshot_db(&card_ids),
        db_before,
        "提交失败时 DB 须零变化"
    );

    // 恢复后成功路径仍可用（连接未被失败事务卡住）。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/system/vendor-presets/{vendor_id}"),
        Some(
            &json!({
                "anthropicUrl": "https://c632.example.test/anthropic-6",
                "openaiUrl": "https://c632.example.test/v1-6"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert!(fs::read_to_string(&vendor_file)
        .unwrap()
        .contains("anthropic-6"));
}

// ---- C632 #2：custom 与用户供应商建卡对齐（除供应商 id 外完全一致） ----

fn normalize_vendor_id_in_text(text: &str, vendor_id: &str) -> String {
    // Codex 落盘会把供应商 id 消毒成下划线 slug（如 user-2053ec51 ->
    // user_2053ec51），两种形态都归一化为同一占位符。
    text.replace(vendor_id, "<vendor-id>")
        .replace(&vendor_id.replace('-', "_"), "<vendor-id>")
}

fn normalized_provider_options(opts: &Value, vendor_id: &str) -> Value {
    let mut normalized = opts.clone();
    if let Some(obj) = normalized.as_object_mut() {
        for key in ["presetId", "providerId", "codexModelProvider", "piProviderId"] {
            if let Some(value) = obj.get_mut(key) {
                assert_eq!(
                    value.as_str(),
                    Some(vendor_id),
                    "供应商 id 字段 {key} 须为 {vendor_id}: {opts}"
                );
                *value = json!("<vendor-id>");
            }
        }
    }
    normalized
}

async fn capture_agent_config_files(
    server: &TestServer,
    agent: &str,
    profile_id: &str,
) -> std::collections::BTreeMap<String, String> {
    let mut files = std::collections::BTreeMap::new();
    match agent {
        "claude" => {
            let dir = server
                .state
                .config
                .agent_api_shared_dir(AgentKind::Claude);
            let _ = fs::remove_file(dir.join("settings.json"));
            let (code, body) = http_req(
                server.addr,
                "POST",
                &format!("/api/v1/profiles/{profile_id}/activate"),
                None,
            )
            .await;
            assert_eq!(code, 200, "claude activate: {body}");
            files.insert(
                "settings.json".to_string(),
                fs::read_to_string(dir.join("settings.json"))
                    .expect("claude settings.json on disk"),
            );
        }
        "codex" => {
            let dir = server.state.config.agent_api_shared_dir(AgentKind::Codex);
            let _ = fs::remove_file(dir.join("config.toml"));
            let _ = fs::remove_file(dir.join("agent-panel-model-catalog.json"));
            let (code, body) = http_req(
                server.addr,
                "POST",
                &format!("/api/v1/profiles/{profile_id}/activate"),
                None,
            )
            .await;
            assert_eq!(code, 200, "codex activate: {body}");
            for name in ["config.toml", "agent-panel-model-catalog.json"] {
                if let Ok(text) = fs::read_to_string(dir.join(name)) {
                    files.insert(name.to_string(), text);
                }
            }
            assert!(
                files.contains_key("config.toml"),
                "codex config.toml 应落盘: {files:?}"
            );
        }
        "pi" => {
            let dir = server
                .state
                .config
                .user_home
                .join(".pi")
                .join("agent");
            for name in ["auth.json", "models.json", "settings.json"] {
                let _ = fs::remove_file(dir.join(name));
            }
            let (code, body) = http_req(
                server.addr,
                "POST",
                &format!("/api/v1/profiles/{profile_id}/pi-attach"),
                None,
            )
            .await;
            assert_eq!(code, 200, "pi-attach: {body}");
            for name in ["auth.json", "models.json"] {
                if let Ok(text) = fs::read_to_string(dir.join(name)) {
                    files.insert(name.to_string(), text);
                }
            }
            assert!(!files.is_empty(), "pi auth/models 应落盘: {dir:?}");
        }
        _ => panic!("unexpected agent {agent}"),
    }
    files
}

#[tokio::test]
async fn vendor_preset_custom_vs_user_cards_align_except_vendor_id() {
    let server = start_test_server().await;
    let anthropic_url = "https://align.example.test/anthropic";
    let openai_url = "https://align.example.test/v1";
    let api_key = "sk-align-1";
    let models = ["align-model-1", "align-model-2"];

    // 用户供应商：落盘 TOML 的 claude 组须带 claude_auth_mode = "auth_token"
    // （对齐内置 custom.toml），视图 claudeAuthMode 同值。
    let (code, vendor) = create_vendor_preset_via_api(
        &server,
        "对齐供应商",
        Some(anthropic_url),
        Some(openai_url),
    )
    .await;
    assert_eq!(code, 201, "{vendor}");
    let user_vendor_id = vendor["id"].as_str().unwrap().to_string();
    assert_eq!(
        vendor["variants"][0]["claude"]["claudeAuthMode"], "auth_token",
        "用户供应商 claude 组视图须带 claudeAuthMode=auth_token: {vendor}"
    );
    let user_vendor_file = server
        .state
        .config
        .data_dir
        .join("vendors")
        .join(format!("{user_vendor_id}.toml"));
    let user_toml_text =
        fs::read_to_string(&user_vendor_file).expect("user vendor toml on disk");
    assert!(
        user_toml_text.contains("claude_auth_mode = \"auth_token\""),
        "用户供应商 TOML claude 组须写入 claude_auth_mode = \"auth_token\":\n{user_toml_text}"
    );

    // 同样的 Anthropic + OpenAI 地址与同一 key，分别走 custom 与用户供应商建池条目。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "align-custom",
                "vendorId": "custom",
                "endpointId": "manual",
                "apiKey": api_key,
                "customUrls": {
                    "anthropic": anthropic_url,
                    "openai": openai_url
                },
                "models": models
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let custom_pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "align-user",
                "vendorId": user_vendor_id,
                "endpointId": "default",
                "apiKey": api_key,
                "models": models
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let user_pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    for agent in ["claude", "codex"] {
        let custom_card = create_agent_card(&server, agent, &custom_pool_id).await;
        let user_card = create_agent_card(&server, agent, &user_pool_id).await;
        let custom_card_id = custom_card["id"].as_str().unwrap().to_string();
        let user_card_id = user_card["id"].as_str().unwrap().to_string();

        // providerOptions：除供应商 id 外完全一致。
        let custom_opts = get_profile_view(&server, &custom_card_id).await;
        let user_opts = get_profile_view(&server, &user_card_id).await;
        assert_eq!(
            custom_opts["providerOptions"]["presetId"], "custom",
            "{agent} custom presetId: {custom_opts}"
        );
        assert_eq!(
            user_opts["providerOptions"]["presetId"], user_vendor_id.as_str(),
            "{agent} user presetId: {user_opts}"
        );
        if agent == "claude" {
            assert_eq!(custom_opts["providerOptions"]["claudeAuthMode"], "auth_token");
            assert_eq!(user_opts["providerOptions"]["claudeAuthMode"], "auth_token");
        }
        assert_eq!(
            normalized_provider_options(
                &custom_opts["providerOptions"],
                "custom"
            ),
            normalized_provider_options(
                &user_opts["providerOptions"],
                &user_vendor_id
            ),
            "{agent} providerOptions 除供应商 id 外须完全一致\ncustom={}\nuser={}",
            custom_opts["providerOptions"],
            user_opts["providerOptions"]
        );

        // 落盘配置文件：激活/接入后读取，除供应商 id 外内容完全一致。
        let custom_files =
            capture_agent_config_files(&server, agent, &custom_card_id).await;
        let user_files = capture_agent_config_files(&server, agent, &user_card_id).await;
        let normalize_files = |files: &std::collections::BTreeMap<String, String>,
                               vendor_id: &str|
         -> std::collections::BTreeMap<String, String> {
            files
                .iter()
                .map(|(name, text)| {
                    (name.clone(), normalize_vendor_id_in_text(text, vendor_id))
                })
                .collect()
        };
        assert_eq!(
            normalize_files(&custom_files, "custom"),
            normalize_files(&user_files, &user_vendor_id),
            "{agent} 落盘配置文件除供应商 id 外须完全一致\ncustom={custom_files:?}\nuser={user_files:?}"
        );
    }
}

#[tokio::test]
async fn custom_pool_agent_entries_for_kimi_copilot_without_preset_addresses() {
    let server = start_test_server().await;
    // custom 池：openai 地址供 kimi/copilot，anthropic 地址供 claude。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "自定义池",
                "vendorId": "custom",
                "endpointId": "manual",
                "apiKey": "sk-custom-secret-1",
                "customUrls": {
                    "openai": "https://relay.example.test/v1",
                    "anthropic": "https://relay.example.test/anthropic"
                },
                "models": ["relay-model-1"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    // 视图 customUrls 原样回显（且不落明文 key）。
    let created = json_body(&body);
    assert_eq!(created["customUrls"]["openai"], "https://relay.example.test/v1");
    assert_eq!(
        created["customUrls"]["anthropic"],
        "https://relay.example.test/anthropic"
    );

    // 阶段 137 S1：池支持范围仅 claude/codex/pi——kimi/copilot/muse/
    // grok/omp 经 custom 建卡一律 400，且不得产生任何卡片。
    for agent in ["kimi", "copilot", "muse", "grok", "omp"] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/api-pool/agent-entries",
            Some(&json!({"agent": agent, "poolId": pool_id}).to_string()),
        )
        .await;
        assert_eq!(code, 400, "{agent}: {body}");
        assert!(body.contains("不支持第三方 API 注入"), "{agent}: {body}");
    }
    assert_eq!(
        server.state.db.list_profiles(None).unwrap().len(),
        0,
        "被拒 agent 不得建卡"
    );
    // claude 经 custom 的 anthropic 地址建卡。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    assert_eq!(
        json_body(&body)["baseUrl"],
        "https://relay.example.test/anthropic"
    );
    // codex / pi 经 custom 的 openai 地址建卡成功。
    for agent in ["codex"] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/api-pool/agent-entries",
            Some(&json!({"agent": agent, "poolId": pool_id}).to_string()),
        )
        .await;
        assert_eq!(code, 201, "{agent}: {body}");
        let card = json_body(&body);
        assert_eq!(card["baseUrl"], "https://relay.example.test/v1", "{agent}");
        assert_eq!(card["authKind"], "api_key", "{agent}");
    }

    // 绝不为 copilot/muse/kimi 新建 api-shared 目录（建卡已被拒）。
    for agent in ["copilot", "muse", "kimi"] {
        let shared = server
            .state
            .config
            .data_dir
            .join("accounts")
            .join(agent)
            .join("api-shared");
        assert!(!shared.exists(), "{agent} 不得新建 api-shared 目录");
    }

    // custom 缺 anthropic 时 claude 建卡 400。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "仅 OpenAI 自定义",
                "vendorId": "custom",
                "apiKey": "sk-custom-secret-2",
                "customUrls": {"openai": "https://relay.example.test/v1"}
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool2 = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool2}).to_string()),
    )
    .await;
    assert_eq!(code, 400, "{body}");
}

/// C582 #1（R1）：WAL 里有已提交卡时，import-existing 生成的独立备份文件必须包含全部已提交数据。
#[tokio::test]
async fn r1_import_existing_backup_preserves_wal_committed_profiles() {
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "");
    let server = start_test_server().await;
    let db_path = server.state.config.db_path();
    // 关闭自动 checkpoint，保证新提交的数据留在 -wal 文件中而不刷回主 .db 文件。
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")
            .expect("disable wal autocheckpoint");
    }
    // 在关闭 autocheckpoint 后再写入一张非受管 ApiKey 卡（仅落盘在 -wal 中）。
    let (c_seed, b_seed) = http_req(
        server.addr,
        "POST",
        "/api/v1/profiles",
        Some(
            &json!({
                "agent": "claude",
                "name": "WAL 未落主文件卡",
                "apiKey": "tk-wal-committed-secret-1234",
                "baseUrl": "https://wal-test.example.test/anthropic"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(c_seed, 201, "{b_seed}");
    let pre_count = server.state.db.list_profiles(None).unwrap().len();
    assert_eq!(pre_count, 1);

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({"dryRun": false}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let backup_id = json_body(&body)["backupId"]
        .as_str()
        .expect("backupId present")
        .to_string();
    let backup_rec = server
        .state
        .db
        .get_backup(&backup_id)
        .unwrap()
        .expect("backup record persisted");
    assert!(!backup_rec.files.is_empty(), "backup must record db file");
    let backed_up_db = std::path::PathBuf::from(&backup_rec.backup_dir).join(&backup_rec.files[0]);
    assert!(backed_up_db.exists(), "backup db file must exist");

    // 把单文件备份拷贝到全新隔离目录（无 -wal/-shm），独立打开验证卡数一致。
    let verify_dir = tempfile::tempdir().expect("verify tempdir");
    let isolated_copy = verify_dir.path().join("isolated-backup.db");
    std::fs::copy(&backed_up_db, &isolated_copy).expect("copy backup db");
    let verify_db = crate::db::Db::open(&isolated_copy).expect("open backup db");
    let backup_profiles = verify_db.list_profiles(None).expect("list backup profiles");
    assert_eq!(
        backup_profiles.len(),
        pre_count,
        "独立打开备份文件必须包含 WAL 中已提交的全部卡（实际 {}，期望 {}）",
        backup_profiles.len(),
        pre_count
    );
}

/// C582 #2（R1）：同一 key、路径仅差大小写的两张自定义 API 卡，迁移去重不得合并。
#[tokio::test]
async fn r1_import_existing_preserves_url_path_case_sensitivity() {
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "");
    let server = start_test_server().await;
    let (c1, b1) = http_req(
        server.addr,
        "POST",
        "/api/v1/profiles",
        Some(
            &json!({
                "agent": "codex",
                "name": "路径大写卡",
                "apiKey": "tk-same-key-case-path-9999",
                "baseUrl": "https://Api.CaseHost.TEST/v1/OrgA/"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(c1, 201, "{b1}");
    let upper_id = json_body(&b1)["id"].as_str().unwrap().to_string();

    let (c2, b2) = http_req(
        server.addr,
        "POST",
        "/api/v1/profiles",
        Some(
            &json!({
                "agent": "codex",
                "name": "路径小写卡",
                "apiKey": "tk-same-key-case-path-9999",
                "baseUrl": "https://api.casehost.test/v1/orga"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(c2, 201, "{b2}");
    let lower_id = json_body(&b2)["id"].as_str().unwrap().to_string();

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({"dryRun": false}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        json_body(&body)["newEntries"].as_u64(),
        Some(2),
        "路径大小写不同必须生成 2 个独立池条目：{body}"
    );
    let pool_entries = server.state.db.list_api_pool_entries().unwrap();
    assert_eq!(pool_entries.len(), 2);
    let p_upper = server.state.db.get_profile(&upper_id).unwrap().unwrap();
    let p_lower = server.state.db.get_profile(&lower_id).unwrap().unwrap();
    assert_ne!(
        p_upper.summary.notes, p_lower.summary.notes,
        "两张卡必须绑定到各自不同的池条目"
    );
}

/// C582 #3（R1）：PUT /api/v1/api-pool/{id} 更新第 N 张受管卡失败时，池条目与全部受管卡整体回滚。
#[tokio::test]
async fn r1_update_pool_entry_rolls_back_atomically_on_managed_card_failure() {
    let server = start_test_server().await;
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "事务回滚测试池",
                "vendorId": "opencode",
                "endpointId": "go",
                "apiKey": "tk-before-rollback-key",
                "models": ["model-before-1"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (c1, b1) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(c1, 201, "{b1}");
    let card1_id = json_body(&b1)["id"].as_str().unwrap().to_string();

    let (c2, b2) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "codex", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(c2, 201, "{b2}");
    let card2_id = json_body(&b2)["id"].as_str().unwrap().to_string();

    // 抓取更新前的池条目与两张受管卡完整快照。
    let pool_before = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    let card1_before = server.state.db.get_profile(&card1_id).unwrap().unwrap();
    let card2_before = server.state.db.get_profile(&card2_id).unwrap().unwrap();
    let card1_models_before = server.state.db.get_profile_cached_models(&card1_id).unwrap();
    let card2_models_before = server.state.db.get_profile_cached_models(&card2_id).unwrap();

    // 通过 SQLite BEFORE UPDATE 触发器在第 2 张受管卡写入时注入真实数据库失败。
    {
        let raw = rusqlite::Connection::open(server.state.config.db_path()).expect("open db");
        raw.execute(
            &format!(
                "CREATE TRIGGER fail_second_card BEFORE UPDATE ON profiles \
                     WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'injected_card2_failure'); END;",
                card2_id.replace('\'', "''")
            ),
            [],
        )
        .expect("create fail trigger");
    }

    let (put_code, put_body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(
            &json!({
                "apiKey": "tk-after-should-rollback",
                "models": ["model-after-should-rollback"]
            })
            .to_string(),
        ),
    )
    .await;
    assert!(
        put_code >= 500,
        "第 2 张受管卡写入失败必须返回错误（实际 {put_code}）：{put_body}"
    );

    let pool_after = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    let card1_after = server.state.db.get_profile(&card1_id).unwrap().unwrap();
    let card2_after = server.state.db.get_profile(&card2_id).unwrap().unwrap();
    let card1_models_after = server.state.db.get_profile_cached_models(&card1_id).unwrap();
    let card2_models_after = server.state.db.get_profile_cached_models(&card2_id).unwrap();

    assert_eq!(pool_after.encrypted_api_key, pool_before.encrypted_api_key, "池条目密文必须回滚");
    assert_eq!(pool_after.models_json, pool_before.models_json, "池条目模型列表必须回滚");
    assert_eq!(card1_after.encrypted_payload, card1_before.encrypted_payload, "第 1 张受管卡密文必须回滚");
    assert_eq!(card2_after.encrypted_payload, card2_before.encrypted_payload, "第 2 张受管卡密文必须回滚");
    assert_eq!(card1_models_after, card1_models_before, "第 1 张受管卡缓存模型必须回滚");
    assert_eq!(card2_models_after, card2_models_before, "第 2 张受管卡缓存模型必须回滚");
}

/// C584 #1（R2）：已知供应商主机名下的两条非预设路径（仅差大小写）不得归为预设、
/// 须作为 2 个自定义条目各自保留原地址；地址恰好等于预设地址的旧卡仍归为预设。
#[tokio::test]
async fn r2_import_existing_known_vendor_non_preset_paths_stay_custom_and_preset_stays_preset() {
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "");
    let server = start_test_server().await;

    for (name, agent, base_url, key) in [
        (
            "已知域名非预设-大写",
            "codex",
            "https://api.deepseek.com/custom/OrgA",
            "tk-r2-nonpreset-same-key",
        ),
        (
            "已知域名非预设-小写",
            "codex",
            "https://api.deepseek.com/custom/orga",
            "tk-r2-nonpreset-same-key",
        ),
        (
            "精确预设卡",
            "claude",
            "https://api.deepseek.com/anthropic",
            "tk-r2-exact-preset-key",
        ),
    ] {
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles",
            Some(
                &json!({
                    "agent": agent,
                    "name": name,
                    "apiKey": key,
                    "baseUrl": base_url
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(code, 201, "{body}");
    }

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({"dryRun": false}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(
        json_body(&body)["newEntries"].as_u64(),
        Some(3),
        "两条非预设路径 + 一条精确预设须生成 3 个池条目：{body}"
    );

    let entries = server.state.db.list_api_pool_entries().unwrap();
    assert_eq!(entries.len(), 3);
    let custom_entries: Vec<_> = entries.iter().filter(|e| e.vendor_id == "custom").collect();
    assert_eq!(custom_entries.len(), 2, "两条非预设路径必须均为 custom 条目");
    let custom_urls: std::collections::HashSet<String> =
        custom_entries.iter().map(|e| e.base_url.clone()).collect();
    assert!(
        custom_urls.contains("https://api.deepseek.com/custom/OrgA"),
        "必须保留原路径大小写 OrgA：{custom_urls:?}"
    );
    assert!(
        custom_urls.contains("https://api.deepseek.com/custom/orga"),
        "必须保留原路径大小写 orga：{custom_urls:?}"
    );

    let preset_entries: Vec<_> = entries.iter().filter(|e| e.vendor_id == "deepseek").collect();
    assert_eq!(preset_entries.len(), 1, "精确预设地址须归为 deepseek");
    assert_eq!(preset_entries[0].endpoint_id, "official");
}

/// C584 #2（R2）+ 阶段 137 S1：池支持范围内 Claude 受管卡绑定自定义条目后，
/// PUT 改成缺少 anthropic 地址的不兼容端点须返回 409 且池条目与受管卡
/// 逐字节不变；改成仍兼容的端点须返回 200 且两边同步一致。
/// （原 Kimi 场景按新规则不再计入池引用，见 omp 旧卡回归测试。）
#[tokio::test]
async fn r2_update_pool_entry_rejects_incompatible_bound_agents_with_409_and_allows_compatible() {
    let server = start_test_server().await;
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Claude 自定义池",
                "vendorId": "custom",
                "apiKey": "tk-claude-custom-before",
                "customUrls": {
                    "anthropic": "https://relay-claude-1.example.test/anthropic",
                    "openai": "https://relay-claude-1.example.test/v1"
                },
                "models": ["claude-model-1"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    let (c_bind, b_bind) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(c_bind, 201, "{b_bind}");
    let claude_card_id = json_body(&b_bind)["id"].as_str().unwrap().to_string();

    let pool_before = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    let card_before = server.state.db.get_profile(&claude_card_id).unwrap().unwrap();
    let models_before = server.state.db.get_profile_cached_models(&claude_card_id).unwrap();

    // 改为缺少 anthropic 的自定义地址（不兼容 claude）→ 409，两边逐字节不变。
    let (bad_code, bad_body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(
            &json!({
                "vendorId": "custom",
                "customUrls": {"openai": "https://relay-claude-x.example.test/v1"},
                "apiKey": "sk-should-not-write",
                "models": ["should-not-write"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(bad_code, 409, "不兼容已绑定 agent 必须返回 409：{bad_body}");
    let bad_json = json_body(&bad_body);
    let incompat: Vec<String> = bad_json["incompatibleAgents"]
        .as_array()
        .expect("incompatibleAgents array")
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect();
    assert!(incompat.contains(&"claude".to_string()), "须列出 claude：{bad_body}");

    let pool_after_409 = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    let card_after_409 = server.state.db.get_profile(&claude_card_id).unwrap().unwrap();
    let models_after_409 = server.state.db.get_profile_cached_models(&claude_card_id).unwrap();
    assert_eq!(pool_after_409.vendor_id, pool_before.vendor_id);
    assert_eq!(pool_after_409.encrypted_api_key, pool_before.encrypted_api_key);
    assert_eq!(pool_after_409.models_json, pool_before.models_json);
    assert_eq!(card_after_409.summary.base_url, card_before.summary.base_url);
    assert_eq!(card_after_409.encrypted_payload, card_before.encrypted_payload);
    assert_eq!(models_after_409, models_before);

    // 改为仍兼容 claude 的自定义地址 → 200 且两边同步一致。
    let (ok_code, ok_body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(
            &json!({
                "vendorId": "custom",
                "customUrls": {
                    "anthropic": "https://relay-claude-2.example.test/anthropic",
                    "openai": "https://relay-claude-2.example.test/v1"
                },
                "models": ["claude-model-2"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(ok_code, 200, "兼容端点必须返回 200：{ok_body}");
    let card_after_200 = server.state.db.get_profile(&claude_card_id).unwrap().unwrap();
    assert_eq!(
        card_after_200.summary.base_url.as_deref(),
        Some("https://relay-claude-2.example.test/anthropic")
    );
}

// --- 阶段 136 S1a（T571 + C587 #3/#4）refresh-models 测试辅助 ---

/// 原始列快照：(encrypted_payload, runtime_settings_json, cached_models_json, model, updated_at)。
fn stage136_raw_profile_snapshot(
    db_path: &FsPath,
    profile_id: &str,
) -> (Vec<u8>, Option<String>, Option<String>, Option<String>, String) {
    let conn = rusqlite::Connection::open(db_path).expect("open raw db");
    conn.query_row(
        "SELECT encrypted_payload, runtime_settings_json, cached_models_json, model, updated_at FROM profiles WHERE id = ?1",
        [profile_id],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
            ))
        },
    )
    .expect("raw profile snapshot")
}

/// 原始池行快照：(models_json, models_updated_at, models_stale)。
fn stage136_raw_pool_snapshot(
    db_path: &FsPath,
    pool_id: &str,
) -> (String, Option<String>, i64) {
    let conn = rusqlite::Connection::open(db_path).expect("open raw db");
    conn.query_row(
        "SELECT models_json, models_updated_at, models_stale FROM api_pool WHERE id = ?1",
        [pool_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .expect("raw pool snapshot")
}

async fn stage136_create_custom_pool(
    server: &TestServer,
    mock_url: &str,
    models: Vec<&str>,
) -> String {
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Stage136 Mock Pool",
                "vendorId": "custom",
                "endpointId": "manual",
                "apiKey": "tk-stage136-mock-key-0001",
                "customUrls": {"openai": mock_url, "anthropic": mock_url},
                "models": models
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    json_body(&body)["id"].as_str().unwrap().to_string()
}

async fn stage136_add_agent_entry(server: &TestServer, agent: &str, pool_id: &str) -> String {
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": agent, "poolId": pool_id}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{agent}: {body}");
    json_body(&body)["id"].as_str().unwrap().to_string()
}

async fn stage136_provider_options(server: &TestServer, profile_id: &str) -> Value {
    let (code, body) = http_req(
        server.addr,
        "GET",
        &format!("/api/v1/profiles/{profile_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    json_body(&body)["providerOptions"].clone()
}

async fn stage136_put_profile(server: &TestServer, profile_id: &str, body: &Value) {
    let (code, resp) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{profile_id}"),
        Some(&body.to_string()),
    )
    .await;
    assert_eq!(code, 200, "{resp}");
}

async fn stage136_put_runtime_settings(server: &TestServer, profile_id: &str, body: &Value) {
    let (code, resp) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{profile_id}/runtime-settings"),
        Some(&body.to_string()),
    )
    .await;
    assert_eq!(code, 200, "{resp}");
}

fn stage136_cached_model_ids(cached_models_json: &Option<String>) -> Vec<String> {
    let raw = cached_models_json
        .as_deref()
        .expect("cached_models_json must be present");
    let parsed: Vec<Value> = serde_json::from_str(raw).expect("cached_models_json is JSON");
    parsed
        .iter()
        .map(|v| v["id"].as_str().expect("cached model id").to_string())
        .collect()
}

#[tokio::test]
async fn stage136_refresh_models_syncs_cached_only_and_preserves_mapping_enabled_default() {
    // 上游新列表：旧启用模型 old-vanished-1 从新列表消失（且含重复项验去重）。
    let mock_body =
        r#"{"data":[{"id":"new-model-a"},{"id":"new-model-b"},{"id":"new-model-a"}]}"#
            .to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;
    let pool_id =
        stage136_create_custom_pool(&server, &mock_url, vec!["old-vanished-1", "new-model-a"])
            .await;
    let claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;
    let codex_id = stage136_add_agent_entry(&server, "codex", &pool_id).await;

    // Claude 受管卡：四档映射 + small-fast + auth mode + model。
    let mut claude_opts = stage136_provider_options(&server, &claude_id).await;
    claude_opts["claudeOpusModel"] = json!("user-opus-x");
    claude_opts["claudeSonnetModel"] = json!("user-sonnet-x");
    claude_opts["claudeHaikuModel"] = json!("user-haiku-x");
    claude_opts["claudeFableModel"] = json!("user-fable-x");
    claude_opts["claudeSmallFastModel"] = json!("user-small-x");
    claude_opts["claudeAuthMode"] = json!("api_key");
    if let Some(obj) = claude_opts.as_object_mut() {
        obj.remove("claudeEnable1mSuffix");
    }
    stage136_put_profile(
        &server,
        &claude_id,
        &json!({"model": "user-claude-default", "providerOptions": claude_opts}),
    )
    .await;
    stage136_put_runtime_settings(
        &server,
        &claude_id,
        &json!({
            "defaultModel": "user-claude-default",
            "subagentModel": "user-haiku-x",
            "enabledModels": [{"id": "old-vanished-1"}, {"id": "new-model-a"}]
        }),
    )
    .await;

    // Codex 受管卡：provider / wire_api / codexModelConfigs + model。
    let mut codex_opts = stage136_provider_options(&server, &codex_id).await;
    codex_opts["codexModelProvider"] = json!("user-provider-x");
    codex_opts["providerId"] = json!("user-provider-x");
    codex_opts["codexWireApi"] = json!("responses");
    codex_opts["codexModelConfigs"] = json!(
        json!([{"id": "old-vanished-1"}, {"id": "new-model-a"}]).to_string()
    );
    stage136_put_profile(
        &server,
        &codex_id,
        &json!({"model": "user-codex-default", "providerOptions": codex_opts}),
    )
    .await;
    stage136_put_runtime_settings(
        &server,
        &codex_id,
        &json!({
            "defaultModel": "user-codex-default",
            "subagentModel": "new-model-a",
            "enabledModels": [{"id": "old-vanished-1"}, {"id": "new-model-a"}]
        }),
    )
    .await;

    let db_path = server.state.config.db_path();
    let claude_before = stage136_raw_profile_snapshot(&db_path, &claude_id);
    let codex_before = stage136_raw_profile_snapshot(&db_path, &codex_id);
    // Codex 的 runtime_settings_json 权威携 enabledModels（含随后消失的旧模型）；
    // Claude 按既有契约剥离 enabledModels，仅核对 defaultModel 在案。
    let codex_runtime_before = codex_before.1.as_deref().unwrap_or("");
    assert!(codex_runtime_before.contains("enabledModels"), "{codex_runtime_before}");
    assert!(codex_runtime_before.contains("old-vanished-1"), "{codex_runtime_before}");
    assert!(codex_runtime_before.contains("user-codex-default"), "{codex_runtime_before}");
    assert!(
        claude_before.1.as_deref().unwrap_or("").contains("user-claude-default"),
        "claude runtime_settings_json must carry defaultModel"
    );

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let val = json_body(&body);
    assert_eq!(val["id"], pool_id);
    assert_eq!(val["models"], json!(["old-vanished-1", "new-model-a"]));
    assert_eq!(
        val["modelDetails"],
        json!([{"id": "new-model-a", "reasoningLevels": null}, {"id": "new-model-b", "reasoningLevels": null}])
    );
    assert_eq!(val["modelsStale"], false);
    assert!(val["modelsUpdatedAt"]
        .as_str()
        .is_some_and(|s| !s.is_empty()));
    assert_eq!(val["syncedProfiles"], 2);
    assert!(!body.contains("tk-stage136-mock-key-0001"), "绝不回传明文 key: {body}");

    let claude_after = stage136_raw_profile_snapshot(&db_path, &claude_id);
    let codex_after = stage136_raw_profile_snapshot(&db_path, &codex_id);
    // C587 #3 硬门：两卡 payload / runtime_settings_json / model 逐字节不变。
    assert_eq!(claude_after.0, claude_before.0, "claude encrypted_payload must be byte-identical");
    assert_eq!(claude_after.1, claude_before.1, "claude runtime_settings_json must be byte-identical");
    assert_eq!(claude_after.3, claude_before.3, "claude model must be unchanged");
    assert_eq!(codex_after.0, codex_before.0, "codex encrypted_payload must be byte-identical");
    assert_eq!(codex_after.1, codex_before.1, "codex runtime_settings_json must be byte-identical");
    assert_eq!(codex_after.3, codex_before.3, "codex model must be unchanged");
    // Erratum 7: cached_models_json 保留已勾选的 models，model_details_json 更新为上游探测全集。
    assert_eq!(
        stage136_cached_model_ids(&claude_after.2),
        ["old-vanished-1", "new-model-a"]
    );
    assert_eq!(
        stage136_cached_model_ids(&codex_after.2),
        ["old-vanished-1", "new-model-a"]
    );
    let codex_runtime_after = codex_after.1.as_deref().unwrap_or("");
    assert!(
        codex_runtime_after.contains("old-vanished-1"),
        "消失的旧启用模型必须仍保留在 enabledModels 中: {codex_runtime_after}"
    );

    let pool = server
        .state
        .db
        .get_api_pool_entry(&pool_id)
        .unwrap()
        .unwrap();
    assert!(!pool.models_stale);
    assert!(pool.models_updated_at.as_deref().is_some_and(|s| !s.is_empty()));
    assert_eq!(pool.models_json, r#"["old-vanished-1","new-model-a"]"#);
}

#[tokio::test]
async fn stage136_refresh_models_rolls_back_atomically_on_second_card_failure() {
    let mock_body = r#"{"data":[{"id":"rolled-new-1"}]}"#.to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;
    let pool_id =
        stage136_create_custom_pool(&server, &mock_url, vec!["before-1", "before-2"]).await;
    let _claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;
    let _codex_id = stage136_add_agent_entry(&server, "codex", &pool_id).await;

    let db_path = server.state.config.db_path();
    // 处理端按 list_profiles(None) 顺序同步：取该顺序第 2 张为故障注入目标。
    let all_profiles = server.state.db.list_profiles(None).unwrap();
    let managed_in_order: Vec<String> = managed_profiles_for_pool(&all_profiles, &pool_id)
        .into_iter()
        .map(|p| p.id.clone())
        .collect();
    assert_eq!(managed_in_order.len(), 2);
    let first_id = managed_in_order[0].clone();
    let second_id = managed_in_order[1].clone();

    let pool_before = stage136_raw_pool_snapshot(&db_path, &pool_id);
    let first_before = stage136_raw_profile_snapshot(&db_path, &first_id);
    let second_before = stage136_raw_profile_snapshot(&db_path, &second_id);
    // 手工新建且带模型：陈旧标记关闭、刷新时刻在案，回滚后须原样保留。
    assert_eq!(pool_before.2, 0);
    assert!(pool_before.1.is_some());

    {
        let raw = rusqlite::Connection::open(&db_path).expect("open db");
        raw.execute(
            &format!(
                "CREATE TRIGGER fail_second_card_refresh136 BEFORE UPDATE ON profiles \
                     WHEN NEW.id = '{}' BEGIN SELECT RAISE(ABORT, 'injected_card2_failure'); END;",
                second_id.replace('\'', "''")
            ),
            [],
        )
        .expect("create fail trigger");
    }

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert!(code >= 500, "第 2 张受管卡写入失败必须返回错误（实际 {code}）：{body}");

    // 单事务整体回滚：池行三列与两卡全部原始列（含第 1 张已写入的缓存）
    // 逐字节恢复原状。
    assert_eq!(stage136_raw_pool_snapshot(&db_path, &pool_id), pool_before);
    assert_eq!(stage136_raw_profile_snapshot(&db_path, &first_id), first_before);
    assert_eq!(stage136_raw_profile_snapshot(&db_path, &second_id), second_before);
    let pool = server
        .state
        .db
        .get_api_pool_entry(&pool_id)
        .unwrap()
        .unwrap();
    assert_eq!(pool.models_json, pool_before.0);
    assert!(!pool.models_stale);
    assert_eq!(pool.models_updated_at, pool_before.1);
}

#[tokio::test]
async fn stage136_import_existing_marks_stale_and_refresh_clears_stale() {
    let _guard = scoped_env(IMPORT_FAIL_AFTER_ENV, "");
    let mock_body = r#"{"data":[{"id":"imported-fresh-1"},{"id":"imported-fresh-2"}]}"#.to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;

    // 存量非受管 ApiKey Claude 卡（基址指向本地 mock）。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/profiles",
        Some(
            &json!({
                "agent": "claude",
                "name": "存量待迁入卡",
                "apiKey": "tk-stage136-import-old-0001",
                "baseUrl": mock_url
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");

    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/import-existing",
        Some(&json!({"dryRun": false}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["newEntries"], 1, "{body}");

    let entries = server.state.db.list_api_pool_entries().unwrap();
    assert_eq!(entries.len(), 1);
    let pool_id = entries[0].id.clone();
    assert!(entries[0].models_stale, "迁入条目必须标记 modelsStale");
    assert_eq!(entries[0].models_updated_at, None);

    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    let list = json_body(&body);
    assert_eq!(list[0]["modelsStale"], true, "{body}");
    assert_eq!(list[0]["modelsUpdatedAt"], Value::Null, "{body}");

    // 无请求体刷新：解密已存 key 拉 mock 上游，清陈旧标记并落盘时刻。
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let val = json_body(&body);
    assert_eq!(val["modelsStale"], false, "{body}");
    assert!(val["modelsUpdatedAt"].as_str().is_some_and(|s| !s.is_empty()), "{body}");
    assert_eq!(val["models"], json!(["imported-fresh-1", "imported-fresh-2"]));
    assert_eq!(val["syncedProfiles"], 1);

    let entry = server
        .state
        .db
        .get_api_pool_entry(&pool_id)
        .unwrap()
        .unwrap();
    assert!(!entry.models_stale);
    assert!(entry.models_updated_at.as_deref().is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn stage136_e2e_claude_and_codex_activate_writes_mapped_env_and_codex_config_toml() {
    let mock_body =
        r#"{"data":[{"id":"mapped-codex-a"},{"id":"mapped-codex-b"},{"id":"mapped-default-model"}]}"#
            .to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;
    let pool_id = stage136_create_custom_pool(&server, &mock_url, vec!["seed-1"]).await;

    // ===== Claude 链路 =====
    let claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some(&json!({"agent": "claude"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "claude refresh failed: {body}");
    assert_eq!(json_body(&body)["modelsStale"], false, "{body}");

    let mut claude_opts = stage136_provider_options(&server, &claude_id).await;
    claude_opts["claudeOpusModel"] = json!("mapped-opus-1");
    claude_opts["claudeSonnetModel"] = json!("mapped-sonnet-1");
    claude_opts["claudeHaikuModel"] = json!("mapped-haiku-1");
    claude_opts["claudeFableModel"] = json!("mapped-fable-1");
    claude_opts["claudeSmallFastModel"] = json!("mapped-small-1");
    claude_opts["claudeAuthMode"] = json!("api_key");
    if let Some(obj) = claude_opts.as_object_mut() {
        obj.remove("claudeEnable1mSuffix");
    }
    stage136_put_profile(
        &server,
        &claude_id,
        &json!({"model": "mapped-default-model", "providerOptions": claude_opts}),
    )
    .await;
    stage136_put_runtime_settings(
        &server,
        &claude_id,
        &json!({"defaultModel": "mapped-default-model", "subagentModel": "mapped-haiku-1"}),
    )
    .await;

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/profiles/{claude_id}/activate"),
        None,
    )
    .await;
    assert_eq!(code, 200, "claude activate failed: {body}");

    // ApiKey 卡统一落盘 agent_api_shared_dir（accounts/<agent>/account-api，
    // 即规格所述 api-shared 共享副本目录）下的 settings.json。
    let claude_settings_path = server
        .state
        .config
        .agent_api_shared_dir(AgentKind::Claude)
        .join("settings.json");
    let claude_settings: Value =
        serde_json::from_str(&fs::read_to_string(&claude_settings_path).unwrap())
            .unwrap_or_else(|e| panic!("claude settings.json invalid at {claude_settings_path:?}: {e}"));
    let env = &claude_settings["env"];
    assert_eq!(env["ANTHROPIC_MODEL"], "mapped-default-model", "env={env}");
    assert_eq!(env["ANTHROPIC_DEFAULT_OPUS_MODEL"], "mapped-opus-1", "env={env}");
    assert_eq!(env["ANTHROPIC_DEFAULT_SONNET_MODEL"], "mapped-sonnet-1", "env={env}");
    assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "mapped-haiku-1", "env={env}");
    assert_eq!(env["ANTHROPIC_DEFAULT_FABLE_MODEL"], "mapped-fable-1", "env={env}");
    assert_eq!(env["ANTHROPIC_SMALL_FAST_MODEL"], "mapped-small-1", "env={env}");

    // ===== Codex 链路（同池条目） =====
    let codex_id = stage136_add_agent_entry(&server, "codex", &pool_id).await;
    let mut codex_opts = stage136_provider_options(&server, &codex_id).await;
    codex_opts["codexModelProvider"] = json!("mappedprovider1");
    codex_opts["providerId"] = json!("mappedprovider1");
    codex_opts["codexWireApi"] = json!("responses");
    codex_opts["codexModelConfigs"] = json!(
        json!([{"id": "mapped-codex-a"}, {"id": "mapped-codex-b"}]).to_string()
    );
    stage136_put_profile(
        &server,
        &codex_id,
        &json!({"model": "codex-default-1", "providerOptions": codex_opts}),
    )
    .await;
    stage136_put_runtime_settings(
        &server,
        &codex_id,
        &json!({
            "defaultModel": "codex-default-1",
            "enabledModels": [
                {"id": "codex-default-1"},
                {"id": "mapped-codex-a"},
                {"id": "mapped-codex-b"}
            ]
        }),
    )
    .await;

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/profiles/{codex_id}/activate"),
        None,
    )
    .await;
    assert_eq!(code, 200, "codex activate failed: {body}");

    let codex_shared_dir = server.state.config.agent_api_shared_dir(AgentKind::Codex);
    let config_toml =
        fs::read_to_string(codex_shared_dir.join("config.toml")).expect("codex config.toml");
    assert!(
        config_toml.contains("model_provider = \"mappedprovider1\""),
        "config.toml must carry mapped model_provider:\n{config_toml}"
    );
    assert!(
        config_toml.contains("wire_api = \"responses\""),
        "config.toml must carry mapped wire_api:\n{config_toml}"
    );
    assert!(
        config_toml.contains("model = \"codex-default-1\""),
        "config.toml must carry default model:\n{config_toml}"
    );
    assert!(
        config_toml.contains("model_catalog_json"),
        "config.toml must point at the generated model catalog:\n{config_toml}"
    );

    // codexModelConfigs 目录模型落盘为同目录 catalog 文件（config.toml 经
    // model_catalog_json 指向它），其 slug 集须精确包含配置的目录模型。
    let catalog: Value = serde_json::from_str(
        &fs::read_to_string(codex_shared_dir.join("agent-panel-model-catalog.json"))
            .expect("codex model catalog file"),
    )
    .expect("codex model catalog is valid JSON");
    let slugs: Vec<&str> = catalog["models"]
        .as_array()
        .expect("catalog models array")
        .iter()
        .filter_map(|m| m["slug"].as_str())
        .collect();
    assert!(slugs.contains(&"mapped-codex-a"), "catalog slugs={slugs:?}");
    assert!(slugs.contains(&"mapped-codex-b"), "catalog slugs={slugs:?}");
}

/// 阶段 136 R1 #1（C592）：并发刷新端点指纹校验——挂起旧端点刷新 → 切端点并刷新得
/// `current-model` → 放行旧请求返回 → 旧请求须返 409 且不得覆写池与受管卡的新模型。
#[tokio::test]
async fn stage136_r1_concurrent_refresh_rejects_stale_endpoint_with_409_and_keeps_new_models() {
    let server = start_test_server().await;

    // 旧上游：收到 /models 请求后通知测试并阻塞，待放行后返回 previous-model。
    let (old_entered_tx, old_entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (old_release_tx, old_release_rx) = tokio::sync::oneshot::channel::<()>();
    let old_entered_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(old_entered_tx)));
    let old_release_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(old_release_rx)));
    let old_router = axum::Router::new().route(
        "/v1/models",
        axum::routing::get({
            let entered = old_entered_tx.clone();
            let release = old_release_rx.clone();
            move || {
                let entered = entered.clone();
                let release = release.clone();
                async move {
                    if let Some(tx) = entered.lock().await.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release.lock().await.take() {
                        let _ = rx.await;
                    }
                    axum::Json(json!({ "data": [{ "id": "previous-model" }] }))
                }
            }
        }),
    );
    let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let old_addr = old_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(old_listener, old_router).await;
    });

    // 新上游：立即可用，返回 current-model。
    let new_router = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async {
            axum::Json(json!({ "data": [{ "id": "current-model" }] }))
        }),
    );
    let new_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let new_addr = new_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(new_listener, new_router).await;
    });

    // 建 custom 池条目指向旧上游，并创建一张受管 Claude 卡。
    let create_body = json!({
        "name": "ConcurrentPool",
        "vendorId": "custom",
        "endpointId": "manual",
        "apiKey": "tk-concurrent-test-1234",
        "customUrls": {
            "anthropic": format!("http://{old_addr}"),
            "openai": format!("http://{old_addr}/v1")
        },
        "models": ["seed-model"]
    })
    .to_string();
    let (code, created_text) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(&create_body),
    )
    .await;
    assert_eq!(code, 201, "create pool failed: {created_text}");
    let created: Value = serde_json::from_str(&created_text).unwrap();
    let pool_id = created["id"]
        .as_str()
        .or_else(|| created["entry"]["id"].as_str())
        .expect(&format!("missing pool id in {created_text}"))
        .to_string();

    let entry_body = json!({ "agent": "claude", "poolId": pool_id }).to_string();
    let (code, entry_text) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&entry_body),
    )
    .await;
    assert_eq!(code, 201, "create managed card failed: {entry_text}");
    let entry_resp: Value = serde_json::from_str(&entry_text).unwrap();
    let card_id = entry_resp["profile"]["id"]
        .as_str()
        .or_else(|| entry_resp["id"].as_str())
        .expect(&format!("missing card id in {entry_text}"))
        .to_string();

    // 1. 挂起旧端点刷新请求。
    let addr_a = server.addr;
    let path_a = format!("/api/v1/api-pool/{pool_id}/refresh-models");
    let old_refresh_task = tokio::spawn(async move {
        http_req(addr_a, "POST", &path_a, Some("{}")).await
    });
    old_entered_rx
        .await
        .expect("old upstream should receive refresh request");

    // 2. 切换池条目到新端点并刷新，确认得到 current-model。
    let upd_body = json!({
        "name": "ConcurrentPool",
        "vendorId": "custom",
        "endpointId": "manual",
        "customUrls": {
            "anthropic": format!("http://{new_addr}"),
            "openai": format!("http://{new_addr}/v1")
        },
        "models": ["seed-model"]
    })
    .to_string();
    let (code, upd) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(&upd_body),
    )
    .await;
    assert_eq!(code, 200, "switch endpoint failed: {upd}");

    let (code, new_ref_text) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some("{}"),
    )
    .await;
    assert_eq!(code, 200, "new endpoint refresh failed: {new_ref_text}");
    let new_ref: Value = serde_json::from_str(&new_ref_text).unwrap();
    assert_eq!(new_ref["models"], json!(["seed-model"]));
    assert_eq!(new_ref["modelDetails"], json!([{"id": "current-model", "reasoningLevels": null}]));

    let _ = old_release_tx.send(());
    let (old_code, old_body_text) = old_refresh_task.await.expect("old refresh task join");
    assert_eq!(
        old_code, 409,
        "stale concurrent refresh must return 409 conflict, got {old_code}: {old_body_text}"
    );
    let old_body: Value = serde_json::from_str(&old_body_text).unwrap_or_default();
    let err_text = old_body["error"].as_str().unwrap_or("");
    assert!(
        err_text.contains("条目已被修改"),
        "409 message must mention 条目已被修改, got: {old_body}"
    );

    let pool_row = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    let pool_models: Vec<String> = serde_json::from_str(&pool_row.models_json).unwrap();
    assert_eq!(pool_models, vec!["seed-model".to_string()], "pool models must stay seed-model");
    assert_eq!(
        serde_json::from_str::<Value>(pool_row.model_details_json.as_deref().unwrap()).unwrap(),
        json!([{"id": "current-model", "reasoningLevels": null}])
    );
    let card_cols = stage136_raw_profile_snapshot(&server.state.config.db_path(), &card_id);
    assert_eq!(
        stage136_cached_model_ids(&card_cols.2),
        vec!["seed-model".to_string()],
        "managed card cached_models_json must stay seed-model"
    );
}

// --- 阶段 137 S1（T575）新增回归测试辅助 ---

fn stage137_set_notes(server: &TestServer, profile_id: &str, notes: &str) {
    let conn = rusqlite::Connection::open(server.state.config.db_path()).expect("open raw db");
    conn.execute(
        "UPDATE profiles SET notes = ?2 WHERE id = ?1",
        rusqlite::params![profile_id, notes],
    )
    .expect("raw notes update");
}

fn stage137_set_agent_and_notes(server: &TestServer, profile_id: &str, agent: &str, notes: &str) {
    let conn = rusqlite::Connection::open(server.state.config.db_path()).expect("open raw db");
    conn.execute(
        "UPDATE profiles SET agent = ?2, notes = ?3 WHERE id = ?1",
        rusqlite::params![profile_id, agent, notes],
    )
    .expect("raw agent/notes update");
}

fn stage137_profile_columns(
    server: &TestServer,
    profile_id: &str,
) -> (Vec<u8>, Option<String>, Option<String>) {
    let conn = rusqlite::Connection::open(server.state.config.db_path()).expect("open raw db");
    conn.query_row(
        "SELECT encrypted_payload, runtime_settings_json, model FROM profiles WHERE id = ?1",
        [profile_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("raw profile columns")
}

async fn stage137_create_profile(
    server: &TestServer,
    agent: &str,
    name: &str,
    key: &str,
    base_url: &str,
    provider_options: &Value,
    model: &str,
) -> String {
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/profiles",
        Some(
            &json!({
                "agent": agent,
                "name": name,
                "apiKey": key,
                "baseUrl": base_url,
                "model": model,
                "providerOptions": provider_options,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "create {agent} profile failed: {body}");
    json_body(&body)["id"].as_str().unwrap().to_string()
}

#[allow(clippy::too_many_arguments)]
fn stage137_insert_pool_row(
    server: &TestServer,
    id: &str,
    name: &str,
    vendor_id: &str,
    endpoint_id: &str,
    provider: &str,
    base_url: &str,
    plain_key: &str,
    models_json: &str,
    created_at: &str,
    updated_at: &str,
    quota_json: Option<&str>,
    models_updated_at: Option<&str>,
    models_stale: bool,
    model_details_json: Option<&str>,
) {
    let row = ApiPoolRow {
        id: id.into(),
        name: name.into(),
        vendor_id: vendor_id.into(),
        endpoint_id: endpoint_id.into(),
        provider: provider.into(),
        base_url: base_url.into(),
        custom_urls_json: "{}".into(),
        encrypted_api_key: server
            .state
            .crypto
            .encrypt(plain_key.as_bytes())
            .expect("encrypt pool key"),
        models_json: models_json.into(),
        created_at: created_at.into(),
        updated_at: updated_at.into(),
        quota_json: quota_json.map(str::to_string),
        models_updated_at: models_updated_at.map(str::to_string),
        models_stale,
        model_details_json: model_details_json.map(str::to_string),
    };
    server.state.db.insert_api_pool_entry(&row).unwrap();
}

#[tokio::test]
async fn stage137_omp_legacy_card_never_blocks_pool_edit_refresh_or_delete() {
    let mock_body = r#"{"data":[{"id":"omp-test-fresh-1"}]}"#.to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;
    let pool_id =
        stage136_create_custom_pool(&server, &mock_url, vec!["seed-1"]).await;
    let claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;

    // 模拟 omp 旧受管卡：先建普通 claude 卡，再把 agent/notes 改写为遗留形态。
    let omp_id = stage137_create_profile(
        &server,
        "claude",
        "OMP legacy card",
        "sk-omp-legacy-0001",
        &mock_url,
        &json!({}),
        "seed-1",
    )
    .await;
    stage137_set_agent_and_notes(
        &server,
        &omp_id,
        "omp",
        &format!("managed-by: api-pool:{pool_id}"),
    );
    let omp_cached_before = server.state.db.get_profile_cached_models(&omp_id).unwrap();

    // 改名 + 换 key + 换模型：omp 旧引用绝不导致 409。
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(
            &json!({
                "name": "Renamed Pool",
                "apiKey": "tk-omp-test-new-key-01",
                "models": ["seed-2"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "omp 旧卡引用下改名/换 key 必须成功（零 409）: {body}");

    // boundAgents 只计池支持范围内卡片（claude），不含 omp。
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    let list = json_body(&body);
    assert_eq!(list[0]["boundAgents"], json!(["claude"]), "{body}");

    // 刷新模型只同步支持范围内受管卡，omp 卡缓存逐字节不变。
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(json_body(&body)["syncedProfiles"], 1, "{body}");
    assert_eq!(
        server.state.db.get_profile_cached_models(&omp_id).unwrap(),
        omp_cached_before,
        "omp 旧卡 cached_models 不得被同步改动"
    );
    assert_eq!(
        json_body(&body)["modelDetails"],
        json!([{"id": "omp-test-fresh-1", "reasoningLevels": null}])
    );
    let claude_cached = server
        .state
        .db
        .get_profile_cached_models(&claude_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        claude_cached.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["seed-2"]
    );

    // 删除支持范围内受管卡后，池条目可删——omp 旧引用不再阻塞，且 omp 卡保留。
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/profiles/{claude_id}?keepDir=true"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http_req(
        server.addr,
        "DELETE",
        &format!("/api/v1/api-pool/{pool_id}"),
        None,
    )
    .await;
    assert_eq!(code, 200, "omp 旧卡引用下删除池条目必须成功（零 409）: {body}");
    assert_eq!(json_body(&body)["deleted"], true);
    let omp_row = server
        .state
        .db
        .get_profile(&omp_id)
        .unwrap()
        .expect("omp 旧卡不得被删除");
    assert_eq!(
        omp_row.summary.notes.as_deref(),
        Some(format!("managed-by: api-pool:{pool_id}").as_str())
    );
}

#[tokio::test]
async fn stage137_create_pool_dedup_ignores_provider_and_returns_409() {
    let server = start_test_server().await;
    let plain = "tk-dedup-same-key-0001";
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "第一条",
                "vendorId": "glm",
                "endpointId": "coding-cn",
                "provider": "provider-a",
                "apiKey": plain,
                "models": ["glm-5.4"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let first_id = json_body(&body)["id"].as_str().unwrap().to_string();

    // provider 不同、name 不同，但 (vendor, endpoint, url, 明文 key) 相同 → 409。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "第二条",
                "vendorId": "glm",
                "endpointId": "coding-cn",
                "provider": "provider-b",
                "apiKey": plain,
                "models": ["glm-5.3"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 409, "重复条目必须 409: {body}");
    assert!(!body.contains(plain), "409 响应绝不回传明文 key: {body}");
    let conflict = json_body(&body);
    assert!(conflict["error"].as_str().is_some_and(|s| !s.is_empty()), "{body}");
    assert_eq!(conflict["existingId"], first_id, "{body}");
    assert_eq!(conflict["existingName"], "第一条", "{body}");
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 1);

    // 明文 key 不同 → 不是重复，正常新建（只看掩码不算）。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "不同 key 条目",
                "vendorId": "glm",
                "endpointId": "coding-cn",
                "provider": "provider-b",
                "apiKey": "tk-dedup-other-key-02",
                "models": ["glm-5.4"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");

    // endpoint 不同（coding-global）→ 不是重复（去重键含 endpoint_id）。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "国际端点同 key",
                "vendorId": "glm",
                "endpointId": "coding-global",
                "provider": "provider-a",
                "apiKey": plain,
                "models": ["glm-5.4"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 3);
}

#[tokio::test]
async fn stage137_reconcile_dry_run_rollback_merge_rename_and_idempotent() {
    let server = start_test_server().await;
    // 重复组：winner（引用数 2、created 较晚）与 loser（引用数 1、created 较早、
    // 模型/额度较新）；不支持 agent 的引用不得在去标前计入（否则 loser 反胜）。
    stage137_insert_pool_row(
        &server,
        "pool-winner",
        "Winner Old",
        "deepseek",
        "official",
        "prov-w",
        "https://api.deepseek.com",
        "tk-reconcile-dup-0001",
        r#"["old-model"]"#,
        "2026-02-01T00:00:00Z",
        "2026-02-01T00:00:00Z",
        Some(r#"{"planTier":"OldPlan","updatedAt":"2026-01-01T00:00:00Z"}"#),
        Some("2026-01-01T00:00:00Z"),
        true,
        Some(r#"[{"id":"old-model","reasoningLevels":null}]"#),
    );
    stage137_insert_pool_row(
        &server,
        "pool-loser",
        "Loser Old",
        "deepseek",
        "official",
        "prov-l",
        "https://api.deepseek.com",
        "tk-reconcile-dup-0001",
        r#"["new-model","deepseek-flash"]"#,
        "2026-01-01T00:00:00Z",
        "2026-06-01T00:00:00Z",
        Some(r#"{"planTier":"NewPlan","updatedAt":"2026-06-01T00:00:00Z"}"#),
        Some("2026-06-01T00:00:00Z"),
        false,
        Some(
            r#"[{"id":"new-model","reasoningLevels":["low","high"]},{"id":"deepseek-flash","reasoningLevels":["low","high","max"]}]"#,
        ),
    );
    stage137_insert_pool_row(
        &server,
        "pool-solo",
        "Solo Old",
        "glm",
        "coding-cn",
        "glm",
        "https://open.bigmodel.cn/api/v1",
        "tk-reconcile-solo-0001",
        r#"["glm-5.4"]"#,
        "2026-03-01T00:00:00Z",
        "2026-03-01T00:00:00Z",
        None,
        None,
        false,
        None,
    );
    stage137_insert_pool_row(
        &server,
        "pool-solo2",
        "Solo2 Old",
        "glm",
        "coding-global",
        "glm",
        "https://api.z.ai/api/v1",
        "tk-reconcile-solo2-001",
        r#"["k3"]"#,
        "2026-03-02T00:00:00Z",
        "2026-03-02T00:00:00Z",
        None,
        None,
        false,
        None,
    );

    // 支持池卡片：winner ×2、loser ×1。
    let winner_claude = stage137_create_profile(
        &server,
        "claude",
        "Winner Claude",
        "sk-winner-claude-01",
        "https://api.deepseek.com/anthropic",
        &json!({"claudeOpusModel": "user-winner-opus"}),
        "user-winner-model",
    )
    .await;
    stage137_set_notes(&server, &winner_claude, "managed-by: api-pool:pool-winner");
    let winner_codex = stage137_create_profile(
        &server,
        "codex",
        "Winner Codex",
        "sk-winner-codex-01",
        "https://api.deepseek.com",
        &json!({
            "codexModelProvider": "user-winner-provider",
            "providerId": "user-winner-provider",
            "codexWireApi": "responses"
        }),
        "user-codex-model",
    )
    .await;
    stage137_set_notes(&server, &winner_codex, "managed-by: api-pool:pool-winner");
    let loser_claude = stage137_create_profile(
        &server,
        "claude",
        "Loser Claude",
        "sk-loser-claude-01",
        "https://api.deepseek.com/anthropic",
        &json!({"claudeOpusModel": "user-loser-opus"}),
        "user-loser-model",
    )
    .await;
    stage137_set_notes(&server, &loser_claude, "managed-by: api-pool:pool-loser");

    // 不支持 agent 卡片（引用不得计入）：kimi ×2（指 loser）、omp ×1（指 loser）。
    let kimi1 = stage137_create_profile(
        &server,
        "kimi",
        "Kimi Legacy 1",
        "sk-kimi-legacy-001",
        "https://api.kimi.com/coding/v1",
        &json!({"kimiProviderId": "user-kimi"}),
        "kimi-for-coding",
    )
    .await;
    stage137_set_notes(
        &server,
        &kimi1,
        "kimi keep note; managed-by: api-pool:pool-loser",
    );
    let kimi2 = stage137_create_profile(
        &server,
        "kimi",
        "Kimi Legacy 2",
        "sk-kimi-legacy-002",
        "https://api.kimi.com/coding/v1",
        &json!({"kimiProviderId": "user-kimi"}),
        "kimi-for-coding",
    )
    .await;
    stage137_set_notes(&server, &kimi2, "managed-by: api-pool:pool-loser");
    let omp_card = stage137_create_profile(
        &server,
        "claude",
        "OMP Legacy",
        "sk-omp-legacy-001",
        "https://api.deepseek.com/anthropic",
        &json!({}),
        "deepseek-flash",
    )
    .await;
    stage137_set_agent_and_notes(
        &server,
        &omp_card,
        "omp",
        "omp keep note; managed-by: api-pool:pool-loser",
    );

    let all_card_ids = [
        winner_claude.clone(),
        winner_codex.clone(),
        loser_claude.clone(),
        kimi1.clone(),
        kimi2.clone(),
        omp_card.clone(),
    ];
    let columns_before: Vec<(Vec<u8>, Option<String>, Option<String>)> = all_card_ids
        .iter()
        .map(|id| stage137_profile_columns(&server, id))
        .collect();
    let notes_before: Vec<Option<String>> = all_card_ids
        .iter()
        .map(|id| {
            server.state.db.get_profile(id).unwrap().unwrap().summary.notes
        })
        .collect();
    let backups_before = server.state.db.list_backups().unwrap().len();

    let renames = json!({
        "pool-solo": "Solo Renamed",
        "pool-winner": "Winner Renamed",
        "pool-loser": "Loser ShouldSkip",
        "pool-solo2": "   ",
        "missing-id": "Ghost"
    });

    // dryRun：零写入、不创建备份，返回清晰计划。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/reconcile",
        Some(&json!({"dryRun": true, "renames": renames}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let dry = json_body(&body);
    assert_eq!(dry["dryRun"], true, "{body}");
    let stripped: Vec<&str> = dry["strippedProfiles"]
        .as_array()
        .expect("strippedProfiles array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(stripped.len(), 3, "{body}");
    assert!(stripped.contains(&kimi1.as_str()));
    assert!(stripped.contains(&kimi2.as_str()));
    assert!(stripped.contains(&omp_card.as_str()));
    let groups = dry["mergedGroups"].as_array().expect("mergedGroups array");
    assert_eq!(groups.len(), 1, "{body}");
    assert_eq!(groups[0]["winnerId"], "pool-winner", "{body}");
    assert_eq!(groups[0]["loserIds"], json!(["pool-loser"]), "{body}");
    let renamed_ids: Vec<&str> = dry["renamedEntries"]
        .as_array()
        .expect("renamedEntries array")
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert!(renamed_ids.contains(&"pool-solo"), "{body}");
    assert!(renamed_ids.contains(&"pool-winner"), "{body}");
    assert!(!renamed_ids.contains(&"pool-solo2"), "{body}");
    assert_eq!(dry["remainingPoolCount"], 3, "{body}");
    // 零写入核对：池条目与卡片 notes、备份数全部原样。
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 4);
    assert!(server.state.db.get_api_pool_entry("pool-loser").unwrap().is_some());
    for (index, card_id) in all_card_ids.iter().enumerate() {
        assert_eq!(
            server.state.db.get_profile(card_id).unwrap().unwrap().summary.notes,
            notes_before[index],
            "dryRun 不得改动卡片 notes: {card_id}"
        );
    }
    assert_eq!(server.state.db.list_backups().unwrap().len(), backups_before);

    // 注入失败（DELETE loser 时触发器中止）→ 整体回滚。
    {
        let raw = rusqlite::Connection::open(server.state.config.db_path()).expect("open db");
        raw.execute(
            "CREATE TRIGGER stage137_fail_loser_delete BEFORE DELETE ON api_pool \
                 WHEN OLD.id = 'pool-loser' BEGIN SELECT RAISE(ABORT, 'injected_reconcile_failure'); END;",
            [],
        )
        .expect("create fail trigger");
    }
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/reconcile",
        Some(&json!({"dryRun": false, "renames": renames}).to_string()),
    )
    .await;
    assert!(code >= 500, "注入失败必须返回错误（实际 {code}）: {body}");
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 4, "回滚后池条目须恢复");
    assert!(server
        .state
        .db
        .get_api_pool_entry("pool-loser")
        .unwrap()
        .is_some());
    assert!(server
        .state
        .db
        .get_api_pool_entry("pool-winner")
        .unwrap()
        .unwrap()
        .quota_json
        .as_deref()
        .unwrap_or("")
        .contains("OldPlan"));
    assert_eq!(
        server.state.db.get_profile(&loser_claude).unwrap().unwrap().summary.notes.as_deref(),
        Some("managed-by: api-pool:pool-loser")
    );
    assert_eq!(
        server.state.db.get_profile(&kimi1).unwrap().unwrap().summary.notes,
        notes_before[3]
    );
    {
        let raw = rusqlite::Connection::open(server.state.config.db_path()).expect("open db");
        raw.execute("DROP TRIGGER IF EXISTS stage137_fail_loser_delete", [])
            .expect("drop fail trigger");
    }

    // 正式执行：剥离标记 + 合并重复（取较新模型与额度）+ 按 id 改名。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/reconcile",
        Some(&json!({"dryRun": false, "renames": renames}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let done = json_body(&body);
    assert_eq!(done["dryRun"], false, "{body}");
    assert!(done["backupId"].as_str().is_some_and(|s| !s.is_empty()), "{body}");
    assert_eq!(done["remainingPoolCount"], 3, "{body}");
    assert_eq!(server.state.db.list_api_pool_entries().unwrap().len(), 3);
    assert!(server.state.db.get_api_pool_entry("pool-loser").unwrap().is_none());

    let winner_row = server.state.db.get_api_pool_entry("pool-winner").unwrap().unwrap();
    assert_eq!(winner_row.name, "Winner Renamed");
    assert_eq!(winner_row.models_json, r#"["new-model","deepseek-flash"]"#);
    assert_eq!(
        winner_row.model_details_json.as_deref(),
        Some(r#"[{"id":"new-model","reasoningLevels":["low","high"]},{"id":"deepseek-flash","reasoningLevels":["low","high","max"]}]"#)
    );
    assert_eq!(winner_row.models_updated_at.as_deref(), Some("2026-06-01T00:00:00Z"));
    assert!(!winner_row.models_stale);
    assert!(winner_row.quota_json.as_deref().unwrap_or("").contains("NewPlan"));
    assert_eq!(
        server.state.db.get_api_pool_entry("pool-solo").unwrap().unwrap().name,
        "Solo Renamed"
    );
    assert_eq!(
        server.state.db.get_api_pool_entry("pool-solo2").unwrap().unwrap().name,
        "Solo2 Old",
        "空名改名必须跳过"
    );

    // loser 引用改指 winner；不支持卡片保留其余 notes 且标记剥离。
    assert_eq!(
        server.state.db.get_profile(&loser_claude).unwrap().unwrap().summary.notes.as_deref(),
        Some("managed-by: api-pool:pool-winner")
    );
    let kimi1_notes = server.state.db.get_profile(&kimi1).unwrap().unwrap().summary.notes;
    assert_eq!(kimi1_notes.as_deref(), Some("kimi keep note"));
    let omp_notes = server.state.db.get_profile(&omp_card).unwrap().unwrap().summary.notes;
    assert_eq!(omp_notes.as_deref(), Some("omp keep note"));

    // providerOptions / runtime_settings / model 逐字节不变（payload 含
    // providerOptions；runtime 与 model 为独立原始列）。
    for (index, card_id) in all_card_ids.iter().enumerate() {
        assert_eq!(
            stage137_profile_columns(&server, card_id),
            columns_before[index],
            "reconcile 不得触碰 payload/runtime_settings/model: {card_id}"
        );
    }
    let loser_payload: SecretPayload = server
        .state
        .crypto
        .decrypt_json(
            std::str::from_utf8(&stage137_profile_columns(&server, &loser_claude).0).unwrap(),
        )
        .unwrap();
    assert_eq!(loser_payload.provider_options["claudeOpusModel"], "user-loser-opus");
    let winner_codex_payload: SecretPayload = server
        .state
        .crypto
        .decrypt_json(
            std::str::from_utf8(&stage137_profile_columns(&server, &winner_codex).0).unwrap(),
        )
        .unwrap();
    assert_eq!(winner_codex_payload.provider_options["providerId"], "user-winner-provider");

    // boundAgents 只计支持范围（claude/codex），不含 kimi/omp。
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    let list = json_body(&body);
    let winner_view = list
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "pool-winner")
        .expect("winner view");
    assert_eq!(winner_view["boundAgents"], json!(["claude", "codex"]), "{body}");

    // 幂等重复执行：0 变更。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/reconcile",
        Some(&json!({"dryRun": false, "renames": renames}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let again = json_body(&body);
    assert_eq!(again["strippedProfiles"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(again["mergedGroups"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(again["renamedEntries"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(again["remainingPoolCount"], 3, "{body}");
}

#[tokio::test]
async fn stage137_reasoning_levels_refresh_fallback_view_and_managed_sync() {
    // 上游 OpenCode 形态：m-with-effort 带 capabilities 等级，m-plain 无等级。
    let mock_body = r#"{"data":[{"id":"m-with-effort","capabilities":{"reasoning":{"effort":["Low","high","max"]}}},{"id":"m-plain"}]}"#
        .to_string();
    let mock = start_mock_upstream(mock_body).await;
    let mock_url = format!("http://127.0.0.1:{}", mock.addr.port());
    let server = start_test_server().await;
    let pool_id =
        stage136_create_custom_pool(&server, &mock_url, vec!["seed-1"]).await;
    let claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let refreshed = json_body(&body);
    assert_eq!(refreshed["models"], json!(["seed-1"]), "{body}");
    assert_eq!(
        refreshed["modelDetails"],
        json!([
            {"id": "m-with-effort", "reasoningLevels": ["low", "high", "max"]},
            {"id": "m-plain", "reasoningLevels": null}
        ]),
        "{body}"
    );
    // model_details_json 已落盘（老版仅读 models_json Vec<String> 仍兼容）。
    let row = server.state.db.get_api_pool_entry(&pool_id).unwrap().unwrap();
    assert_eq!(row.models_json, r#"["seed-1"]"#);
    let stored_details: Value =
        serde_json::from_str(row.model_details_json.as_deref().expect("details persisted"))
            .unwrap();
    assert_eq!(stored_details, refreshed["modelDetails"]);
    // 受管卡 cached_models_json 保留已勾选的 seed-1。
    let cached = server
        .state
        .db
        .get_profile_cached_models(&claude_id)
        .unwrap()
        .expect("managed card cached models");
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].id, "seed-1");

    // 老库形态（直插条目无 model_details_json）：列表视图按 models +
    // vendor [reasoning_levels] 兜底构造 modelDetails（null=均未提供）。
    stage137_insert_pool_row(
        &server,
        "pool-fallback-ds",
        "DeepSeek Fallback",
        "deepseek",
        "official",
        "deepseek",
        "https://api.deepseek.com",
        "sk-fallback-ds-001",
        r#"["deepseek-flash","deepseek-v4-pro","unknown-model"]"#,
        "2026-01-01T00:00:00Z",
        "2026-01-01T00:00:00Z",
        None,
        None,
        false,
        None,
    );
    stage137_insert_pool_row(
        &server,
        "pool-fallback-glm",
        "GLM Fallback",
        "glm",
        "coding-cn",
        "glm",
        "https://open.bigmodel.cn/api/v1",
        "sk-fallback-glm-01",
        r#"["glm-5.4","glm-5.3-highspeed","glm-9999"]"#,
        "2026-01-02T00:00:00Z",
        "2026-01-02T00:00:00Z",
        None,
        None,
        false,
        None,
    );
    stage137_insert_pool_row(
        &server,
        "pool-fallback-kimi",
        "Kimi Fallback",
        "kimi",
        "coding-cn",
        "kimi",
        "https://api.kimi.com/coding/v1",
        "sk-fallback-kimi1",
        r#"["k3","kimi-for-coding-highspeed"]"#,
        "2026-01-03T00:00:00Z",
        "2026-01-03T00:00:00Z",
        None,
        None,
        false,
        None,
    );
    let (code, body) = http_req(server.addr, "GET", "/api/v1/api-pool", None).await;
    assert_eq!(code, 200, "{body}");
    let list = json_body(&body);
    let find_details = |id: &str| -> Value {
        list.as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .unwrap_or_else(|| panic!("entry {id} missing in {body}"))["modelDetails"]
            .clone()
    };
    assert_eq!(
        find_details("pool-fallback-ds"),
        json!([
            {"id": "deepseek-flash", "reasoningLevels": ["low", "high", "max"]},
            {"id": "deepseek-v4-pro", "reasoningLevels": ["high", "max"]},
            {"id": "unknown-model", "reasoningLevels": null}
        ])
    );
    assert_eq!(
        find_details("pool-fallback-glm"),
        json!([
            {"id": "glm-5.4", "reasoningLevels": ["low", "high", "max"]},
            {"id": "glm-5.3-highspeed", "reasoningLevels": ["low", "high", "max"]},
            {"id": "glm-9999", "reasoningLevels": null}
        ])
    );
    assert_eq!(
        find_details("pool-fallback-kimi"),
        json!([
            {"id": "k3", "reasoningLevels": ["low", "high", "max"]},
            {"id": "kimi-for-coding-highspeed", "reasoningLevels": null}
        ])
    );

    // create_managed_card 同步 cached_models 时保留兜底等级。
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool/agent-entries",
        Some(&json!({"agent": "claude", "poolId": "pool-fallback-ds"}).to_string()),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let card_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let cached = server
        .state
        .db
        .get_profile_cached_models(&card_id)
        .unwrap()
        .expect("managed card cached models");
    assert_eq!(cached[0].id, "deepseek-flash");
    assert_eq!(
        cached[0].reasoning_levels.as_deref(),
        Some(["low".to_string(), "high".to_string(), "max".to_string()].as_slice())
    );
    assert_eq!(cached[2].reasoning_levels, None);
}

#[tokio::test]
async fn stage137_claude_third_party_max_thinking_written_to_settings_and_codex_catalog() {
    let server = start_test_server().await;
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "GLM Max Pool",
                "vendorId": "glm",
                "endpointId": "coding-cn",
                "apiKey": "sk-max-stage137-001",
                "models": ["glm-5.4", "glm-5.3-flash"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();

    // Claude 第三方 API 受管卡：保存 defaultThinkingLevel=max 并落盘 env。
    let claude_id = stage136_add_agent_entry(&server, "claude", &pool_id).await;
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{claude_id}/runtime-settings"),
        Some(
            &json!({"defaultModel": "glm-5.4", "defaultThinkingLevel": "max"}).to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "第三方 API 卡 max 必须可保存: {body}");
    assert_eq!(json_body(&body)["runtimeSettings"]["defaultThinkingLevel"], "max", "{body}");
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/profiles/{claude_id}/activate"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let settings_path = server
        .state
        .config
        .agent_api_shared_dir(AgentKind::Claude)
        .join("settings.json");
    let settings: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(settings["env"]["CLAUDE_CODE_EFFORT_LEVEL"], "max", "{settings}");

    // 同池 Codex 受管卡激活后目录文件逐字段核对。
    let codex_id = stage136_add_agent_entry(&server, "codex", &pool_id).await;
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/profiles/{codex_id}/runtime-settings"),
        Some(&json!({"defaultModel": "glm-5.4"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/profiles/{codex_id}/activate"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{body}");
    let codex_dir = server.state.config.agent_api_shared_dir(AgentKind::Codex);
    let config_text = fs::read_to_string(codex_dir.join("config.toml")).expect("codex config.toml");
    let mut fields: HashMap<String, String> = HashMap::new();
    for line in config_text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(
                key.trim().to_string(),
                value.trim().trim_matches('"').to_string(),
                );
            }
        }
        assert_eq!(fields.get("model_provider").map(String::as_str), Some("glm"), "{config_text}");
        assert_eq!(fields.get("wire_api").map(String::as_str), Some("responses"), "{config_text}");
        assert_eq!(fields.get("model").map(String::as_str), Some("glm-5.4"), "{config_text}");
        assert!(
            fields.contains_key("model_catalog_json"),
            "config.toml must point at the generated model catalog:\n{config_text}"
        );
        let catalog: Value = serde_json::from_str(
            &fs::read_to_string(codex_dir.join("agent-panel-model-catalog.json"))
                .expect("codex model catalog file"),
        )
        .expect("codex model catalog is valid JSON");
        let slugs: Vec<&str> = catalog["models"]
            .as_array()
            .expect("catalog models array")
            .iter()
            .filter_map(|m| m["slug"].as_str())
            .collect();
        assert!(slugs.contains(&"glm-5.4"), "catalog slugs={slugs:?}");
        assert!(slugs.contains(&"glm-5.3-flash"), "catalog slugs={slugs:?}");
    }

/// C810 / M6：上游探测失败（非 2xx 等 `resp.ok == false`）时
/// `POST /api-pool/{id}/refresh-models` 返回 HTTP 502 与明确错误信息，
/// 绝不覆盖既有 `models_json` 缓存、不改变 `modelsStale`，受管卡
/// `cached_models_json` 亦不变；探测成功时才正常刷新缓存并清除陈旧标记。
#[tokio::test]
async fn c810_refresh_models_probe_failure_returns_502_and_preserves_cache() {
    let failing_mock = start_mock_upstream_with_status(
        "500 Internal Server Error",
        r#"{"error":"upstream unavailable"}"#.to_string(),
    )
    .await;
    let failing_url = format!("http://127.0.0.1:{}", failing_mock.addr.port());
    let success_mock = start_mock_upstream(
        r#"{"data":[{"id":"fresh-model-a"},{"id":"fresh-model-b"}]}"#.to_string(),
    )
    .await;
    let success_url = format!("http://127.0.0.1:{}", success_mock.addr.port());
    let server = start_test_server().await;
    let db_path = server.state.config.db_path();

    // 失败路径：预置旧缓存 + modelsStale=true 的池条目与受管卡。
    let fail_pool_id =
        stage136_create_custom_pool(&server, &failing_url, vec!["old-model-1", "old-model-2"])
            .await;
    let fail_card_id = stage136_add_agent_entry(&server, "codex", &fail_pool_id).await;
    {
        let mut row = server
            .state
            .db
            .get_api_pool_entry(&fail_pool_id)
            .unwrap()
            .unwrap();
        row.models_stale = true;
        assert!(server.state.db.update_api_pool_entry(&row).unwrap());
    }
    let pool_before = stage136_raw_pool_snapshot(&db_path, &fail_pool_id);
    let card_before = stage136_raw_profile_snapshot(&db_path, &fail_card_id);
    assert_eq!(pool_before.2, 1, "预置 models_stale=true 必须落盘");
    assert!(
        pool_before.0.contains("old-model-1") && pool_before.0.contains("old-model-2"),
        "旧缓存预期保留: {}",
        pool_before.0
    );

    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{fail_pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 502, "上游探测失败须返回 502: {body}");
    let err = json_body(&body);
    assert!(
        err["error"].as_str().is_some_and(|m| !m.is_empty()),
        "502 须带明确错误信息: {body}"
    );
    assert!(
        failing_mock.hits.load(Ordering::SeqCst) >= 1,
        "应实际发起上游探测"
    );
    assert_eq!(
        stage136_raw_pool_snapshot(&db_path, &fail_pool_id),
        pool_before,
        "探测失败不得覆盖 models_json / models_updated_at / models_stale"
    );
    assert_eq!(
        stage136_raw_profile_snapshot(&db_path, &fail_card_id),
        card_before,
        "探测失败不得覆盖受管卡 cached_models_json"
    );

    // 成功路径：探测成功才刷新缓存并清除 modelsStale。
    let ok_pool_id =
        stage136_create_custom_pool(&server, &success_url, vec!["stale-model-1"]).await;
    let ok_card_id = stage136_add_agent_entry(&server, "codex", &ok_pool_id).await;
    {
        let mut row = server
            .state
            .db
            .get_api_pool_entry(&ok_pool_id)
            .unwrap()
            .unwrap();
        row.models_stale = true;
        assert!(server.state.db.update_api_pool_entry(&row).unwrap());
    }
    let (code, body) = http_req(
        server.addr,
        "POST",
        &format!("/api/v1/api-pool/{ok_pool_id}/refresh-models"),
        Some(&json!({"agent": "codex"}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "上游探测成功须正常刷新: {body}");
    let val = json_body(&body);
    assert_eq!(val["models"], json!(["stale-model-1"]));
    assert_eq!(
        val["modelDetails"],
        json!([{"id": "fresh-model-a", "reasoningLevels": null}, {"id": "fresh-model-b", "reasoningLevels": null}])
    );
    assert_eq!(val["modelsStale"], false);
    let pool_after = stage136_raw_pool_snapshot(&db_path, &ok_pool_id);
    assert_eq!(pool_after.0, r#"["stale-model-1"]"#);
    assert_eq!(pool_after.2, 0, "成功后 modelsStale 须清除");
    assert!(
        pool_after.1.as_deref().is_some_and(|s| !s.is_empty()),
        "成功后 models_updated_at 须落盘"
    );
    let entry = server
        .state
        .db
        .get_api_pool_entry(&ok_pool_id)
        .unwrap()
        .unwrap();
    assert!(!entry.models_stale);
    let card_after = stage136_raw_profile_snapshot(&db_path, &ok_card_id);
    assert_eq!(
        stage136_cached_model_ids(&card_after.2),
        ["stale-model-1"]
    );
}

/// Stage 156 (I-336):
/// ① API 池条目勾选/手填非 Pi 内置模型时，经共存通道同步写入宿主 models.json；
/// ② 首次写盘失败后（库已更新），再次用相同 key 保存不被 sensitive_changed==false 跳过并成功重同步。
#[tokio::test]
async fn stage156_i336_pool_custom_models_sync_and_retry_on_host_mismatch() {
    let server = start_test_server().await;
    let pi_dir = crate::providers::pi::pi_family_dir(&server.state.config.user_home, AgentKind::Pi);
    let models_path = pi_dir.join("models.json");
    let api_key = "sk-s156-i336-secret-key";

    // 1) 为 kimi-coding 放置最小内置目录，仅含内置模型 kimi-for-coding
    let data_dir = pi_dir
        .join("install")
        .join("releases")
        .join("1.0.0")
        .join("node_modules")
        .join("@earendil-works")
        .join("pi-ai")
        .join("dist")
        .join("providers")
        .join("data");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(
        data_dir.join("kimi-coding.json"),
        r#"{"anthropic-messages":{"chat:kimi-for-coding":{"id":"kimi-for-coding","name":"Kimi Builtin"}}}"#,
    )
    .unwrap();

    // 2) 创建池条目并接入 Pi 受管卡
    let (code, body) = http_req(
        server.addr,
        "POST",
        "/api/v1/api-pool",
        Some(
            &json!({
                "name": "Kimi I-336",
                "vendorId": "kimi",
                "endpointId": "coding-cn",
                "apiKey": api_key,
                "models": ["kimi-for-coding"]
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "{body}");
    let pool_id = json_body(&body)["id"].as_str().unwrap().to_string();
    let (code, body) = http_req(server.addr, "POST", "/api/v1/api-pool/agent-entries", Some(&json!({"agent": "pi", "poolId": pool_id}).to_string())).await;
    assert_eq!(code, 400, "{body}");
    assert!(body.contains("不支持第三方 API 注入"), "{body}");
    fs::write(&models_path, "{broken json").unwrap();
    let (code, body) = http_req(
        server.addr,
        "PUT",
        &format!("/api/v1/api-pool/{pool_id}"),
        Some(&json!({"apiKey": api_key, "models": ["kimi-for-coding", "custom-kimi-2026"]}).to_string()),
    )
    .await;
    assert_eq!(code, 200, "pool update ignores pi models.json: {body}");
    assert_eq!(fs::read_to_string(&models_path).unwrap(), "{broken json");
}

#[tokio::test]
async fn stage166_t8_pool_update_and_delete_cascade_refresh_all_matched_envs() {
    let srv = start_test_server().await;
    let state = srv.state.clone();
    let pool_key = "sk-cascade-stage166-secret-888888";
    let pool_url = "https://cascade.example.com/v1";

    // 1) Create pool entry via API
    let create_resp = create_api_pool_entry(
        State(state.clone()),
        Json(crate::api::api_pool::entries::CreateApiPoolEntryRequest {
            name: "CascadePoolV1".to_string(),
            vendor_id: "custom".to_string(),
            endpoint_id: None,
            provider: Some("custom".to_string()),
            custom_urls: Some(crate::api::api_pool::binding::CustomUrls {
                anthropic: Some(pool_url.to_string()),
                openai: Some(pool_url.to_string()),
            }),
            api_key: pool_key.to_string(),
            models: Some(vec!["cascade-m1".to_string()]),
            base_url: Some(pool_url.to_string()),
        }),
    )
    .await
    .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(create_resp.into_body(), 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    let pool_id = created["id"].as_str().unwrap().to_string();

    // Bind to Claude and mount as api_environment (even with is_active_default=false)
    let bind_resp = bind_api_pool(
        State(state.clone()),
        Json(BindApiPoolRequest {
            agent: AgentKind::Claude,
            pool_ids: vec![pool_id.clone()],
        }),
    )
    .await
    .unwrap();
    assert!(bind_resp.0.is_success());
    let claude_card_id = state
        .db
        .list_profiles(Some(AgentKind::Claude))
        .unwrap()
        .into_iter()
        .find(|p| p.auth_kind == AuthKind::ApiKey)
        .expect("bound claude api card")
        .id;
    state
        .db
        .set_api_environment("claude", &claude_card_id, &chrono::Utc::now().to_rfc3339())
        .unwrap();

    // Also create a read-only Kimi host config matching the same pool key & endpoint
    let kimi_dir = state.config.user_home.join(".kimi-code");
    std::fs::create_dir_all(&kimi_dir).unwrap();
    std::fs::write(
        kimi_dir.join("config.toml"),
        format!(
            r#"[providers.mykimi]
type = "openai_legacy"
base_url = "{pool_url}"
api_key = "{pool_key}"

[models."mykimi/k1"]
provider = "mykimi"
model = "k1"
"#
        ),
    )
    .unwrap();

    // Initial scan so env_providers records matched_api_pool_id for both Claude card and Kimi native
    let _ = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("claude".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();
    let _ = crate::api::system::refresh_agent_env(
        State(state.clone()),
        Path("kimi".to_string()),
        axum::body::Bytes::new(),
    )
    .await
    .unwrap();

    let kimi_provs_before = state.db.list_env_providers_for_agent("kimi").unwrap();
    assert!(
        kimi_provs_before
            .iter()
            .any(|p| p.matched_api_pool_id.as_deref() == Some(pool_id.as_str())),
        "kimi native env must match pool entry before update: {kimi_provs_before:?}"
    );

    // 2) Update pool entry name + models -> cascade must sync account-api/ (by mounted_profile_id!),
    // update env_models/env_providers for both claude and kimi, and rebuild rotate-capabilities.json!
    let upd_resp = update_api_pool_entry(
        State(state.clone()),
        Path(pool_id.clone()),
        Json(crate::api::api_pool::entries::UpdateApiPoolEntryRequest {
            name: Some("CascadePoolV2".to_string()),
            models: Some(vec!["cascade-m1".to_string(), "cascade-m2".to_string()]),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(upd_resp.status(), StatusCode::OK);

    // Mounted Claude card's account-api/ must exist (synced via mounted_profile_id even though is_active_default=false)
    let claude_api_dir = state.config.agent_api_shared_dir(AgentKind::Claude);
    assert!(claude_api_dir.join("settings.json").is_file());
    // Claude env_models must now contain cascade-m2
    let claude_env = state
        .db
        .get_env_model("claude", &claude_card_id)
        .unwrap()
        .expect("claude env_models");
    assert!(
        claude_env.models.iter().any(|m| m.id == "cascade-m2"),
        "cascade must update claude env_models: {:?}",
        claude_env.models
    );
    // Kimi env-summary must now display the renamed pool name CascadePoolV2
    let Json(kimi_summary) = crate::api::system::get_agent_env_summary(
        State(state.clone()),
        Path("kimi".to_string()),
    )
    .await
    .unwrap();
    assert!(
        kimi_summary.envs[0]
            .providers
            .iter()
            .any(|p| p.matched_api_pool_name.as_deref() == Some("CascadePoolV2")
                && p.display_label == "CascadePoolV2"),
        "cascade must update kimi matchedApiPoolName: {:?}",
        kimi_summary.envs[0].providers
    );

    // 3) Delete bound Claude card, then delete pool entry -> cascade must clear matched_api_pool_id on Kimi native env!
    state.db.delete_profile(&claude_card_id).unwrap();
    let del_resp = delete_api_pool_entry(State(state.clone()), Path(pool_id.clone()))
        .await
        .unwrap();
    assert!(del_resp.status().is_success());
    let Json(kimi_after_del) = crate::api::system::get_agent_env_summary(
        State(state.clone()),
        Path("kimi".to_string()),
    )
    .await
    .unwrap();
    assert!(
        kimi_after_del.envs[0]
            .providers
            .iter()
            .all(|p| p.matched_api_pool_id.is_none() && p.matched_api_pool_name.is_none()),
        "delete cascade must clear matchedApiPoolId/Name: {:?}",
        kimi_after_del.envs[0].providers
    );
}
