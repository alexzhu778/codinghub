use super::*;
use crate::providers::antigravity::KEYRING_SNAPSHOT_KEY as AGY_KEYRING_KEY;

#[test]
fn parse_antigravity_quota_groups_models_and_summary() {
    let models_json = json!({
        "models": {
            "gemini-2.5-pro": {
                "displayName": "Gemini 2.5 Pro",
                "quotaInfo": {
                    "remainingFraction": 0.85,
                    "resetTime": "2026-11-24T15:00:00Z"
                }
            },
            "gemini-3.1-pro-high": {
                "displayName": "Gemini 3.1 Pro",
                "quotaInfo": {
                    "remainingFraction": 0.60,
                    "resetTime": "2026-11-24T13:00:00Z"
                }
            },
            "gemini-2.5-flash": {
                "displayName": "Gemini 2.5 Flash",
                "quotaInfo": {
                    "remainingFraction": 1.0,
                    "resetTime": "2026-11-24T14:00:00Z"
                }
            },
            "claude-sonnet-4-5": {
                "displayName": "Claude Sonnet 4.5",
                "quotaInfo": {
                    "remainingFraction": 0.42,
                    "resetTime": "2026-11-24T12:30:00Z"
                }
            },
            "gpt-oss-120b": {
                "displayName": "GPT-OSS 120B",
                "quotaInfo": {
                    "remainingFraction": 0.75,
                    "resetTime": "2026-11-24T16:00:00Z"
                }
            },
            "argon-experimental": {
                "displayName": "Argon",
                "quotaInfo": {
                    "remainingFraction": 0.90,
                    "resetTime": "2026-11-25T00:00:00Z"
                }
            }
        }
    });

    let summary_json = json!({
        "groups": [{
            "groupId": "weekly",
            "displayName": "Weekly Pool",
            "buckets": [{
                "bucketId": "weekly_cap",
                "remainingFraction": 0.55,
                "resetTime": "2026-11-30T00:00:00Z"
            }]
        }]
    });

    let snap = parse_antigravity_quota(
        &models_json,
        Some(&summary_json),
        Some("Pro".to_string()),
        Some("agy@gmail.com".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );

    assert!(snap.supported);
    assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
    assert_eq!(snap.account_email.as_deref(), Some("agy@gmail.com"));
    assert_eq!(snap.windows.len(), 5);

    let pro = snap.windows.iter().find(|w| w.id == "gemini_pro").unwrap();
    assert_eq!(pro.remaining_percent, 60);
    assert_eq!(pro.reset_at.as_deref(), Some("2026-11-24T13:00:00Z"));
    assert!(pro.detail.as_deref().unwrap().contains("Gemini 2.5 Pro"));
    assert!(pro.detail.as_deref().unwrap().contains("Gemini 3.1 Pro"));

    let flash = snap
        .windows
        .iter()
        .find(|w| w.id == "gemini_flash")
        .unwrap();
    assert_eq!(flash.remaining_percent, 100);

    let cg = snap.windows.iter().find(|w| w.id == "claude_gpt").unwrap();
    assert_eq!(cg.remaining_percent, 42);
    assert_eq!(cg.reset_at.as_deref(), Some("2026-11-24T12:30:00Z"));

    let argon = snap
        .windows
        .iter()
        .find(|w| w.id == "argon-experimental")
        .unwrap();
    assert_eq!(argon.label, "Argon");
    assert_eq!(argon.group.as_deref(), Some("other_models"));
    assert_eq!(argon.remaining_percent, 90);

    let sum = snap
        .windows
        .iter()
        .find(|w| w.id == "summary_weekly_cap")
        .unwrap();
    assert_eq!(sum.group.as_deref(), Some("summary"));
    assert_eq!(sum.remaining_percent, 55);
}

/// Antigravity quota fetch must short-circuit before OAuth refresh: the
/// payload deliberately carries an expired token + refresh token, so if
/// the disabled refresh path were ever reached it would fire a live
/// Google token request. This test must stay fully offline. D1 (T307):
/// the fetch routes into the official `agy usage --json` module, where a
/// legacy copy-era card (no `AGY_ACCOUNT_HOME`) fails fast with a routing
/// error — never an OAuth refresh error and never a network attempt.
#[tokio::test]
async fn fetch_profile_quota_short_circuits_antigravity_without_oauth_refresh() {
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::Db;
    use crate::herdr::HerdrClient;
    use crate::models::ProfileSummary;
    use crate::oauth::OAuthManager;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = Db::open(&tmp.path().join("panel.db")).unwrap();
    let state = AppState {
        config: AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: HerdrClient::new(home),
        oauth: OAuthManager::new(db.clone(), crypto.clone()),
        db,
        crypto,
    };

    let expired_oauth = json!({
        "token": {
            "access_token": "expired-access-token",
            "refresh_token": "expired-refresh-token",
            "expiry": "2020-01-01T00:00:00Z"
        }
    });
    let mut files = HashMap::new();
    files.insert(AGY_KEYRING_KEY.to_string(), expired_oauth.to_string());
    let payload = SecretPayload {
        files,
        ..Default::default()
    };
    let encrypted = state.crypto.encrypt_json(&payload).unwrap();
    let now = Utc::now().to_rfc3339();
    let row = ProfileRow {
        summary: ProfileSummary {
            id: "agy-short-circuit".into(),
            agent: AgentKind::Antigravity,
            name: "Agy".into(),
            auth_kind: AuthKind::OAuth,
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
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload: encrypted.into_bytes(),
    };

    let snap = fetch_profile_quota(&state, &row).await.unwrap();

    assert!(!snap.supported);
    assert_eq!(snap.plan_tier.as_deref(), None);
    assert!(snap.account_email.is_none());
    assert!(snap.windows.is_empty());
    assert!(!snap.is_forbidden);
    // 旧版拷贝式卡（无 AGY_ACCOUNT_HOME）→ 路由类明确错误，而非刷新/网络类。
    let err = snap.error.as_deref().unwrap();
    assert!(
        err.contains("AGY_ACCOUNT_HOME") || err.contains("旧版"),
        "err: {err}"
    );
    assert!(!err.contains("续期"), "must not be a refresh error: {err}");
    assert!(
        !err.contains("refresh"),
        "must not be a refresh error: {err}"
    );
    assert!(!err.contains("Token"), "must not be a token error: {err}");
}

#[test]
fn parse_codex_usage_extracts_windows_and_plan() {
    let usage = json!({
        "plan_type": "plus",
        "rate_limit": {
            "primary_window": {
                "used_percent": 22.5,
                "reset_at": 1764000000
            },
            "secondary_window": {
                "used_percent": 65.0,
                "reset_at": 1764500000
            }
        }
    });

    let snap = parse_codex_usage(
        &usage,
        Some("codex@openai.com".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert_eq!(snap.plan_tier.as_deref(), Some("Plus"));
    assert_eq!(snap.account_email.as_deref(), Some("codex@openai.com"));
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].id, "primary_5h");
    assert_eq!(snap.windows[0].remaining_percent, 78);
    assert!(snap.windows[0].reset_at.is_some());
    assert_eq!(snap.windows[1].id, "secondary_weekly");
    assert_eq!(snap.windows[1].remaining_percent, 35);
}

#[test]
fn parse_claude_usage_extracts_all_windows() {
    let usage = json!({
        "five_hour": {
            "utilization": 15.2,
            "resets_at": "2026-11-24T15:00:00Z"
        },
        "seven_day": {
            "utilization": 48.0,
            "resets_at": "2026-11-30T00:00:00Z"
        },
        "seven_day_sonnet": {
            "utilization": 10.0,
            "resets_at": "2026-11-30T00:00:00Z"
        },
        "seven_day_opus": null
    });

    let snap = parse_claude_usage(
        &usage,
        Some("Max".to_string()),
        Some("claude@anthropic.com".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert_eq!(snap.plan_tier.as_deref(), Some("Max"));
    assert_eq!(snap.windows.len(), 3);
    assert_eq!(snap.windows[0].id, "five_hour");
    assert_eq!(snap.windows[0].remaining_percent, 85);
    assert_eq!(snap.windows[1].id, "seven_day");
    assert_eq!(snap.windows[1].remaining_percent, 52);
    assert_eq!(snap.windows[2].id, "seven_day_sonnet");
    assert_eq!(snap.windows[2].remaining_percent, 90);
}

#[test]
fn parse_copilot_quota_response_handles_unlimited_and_percent() {
    let payload = json!({
        "copilot_plan": "individual",
        "quota_reset_date": "2026-12-01",
        "quota_snapshots": {
            "premium_interactions": {
                "entitlement": 300,
                "remaining": 225,
                "percent_remaining": 75.0,
                "unlimited": false
            },
            "chat": {
                "unlimited": true
            },
            "completions": {
                "entitlement": 2000,
                "remaining": 1500
            }
        }
    });

    let snap = parse_copilot_quota_response(
        &payload,
        Some("octocat@github.com".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    // 阶段 040 S1（C018 补授权）："individual" 走 Title Case 兑底 → "Individual"。
    assert_eq!(snap.plan_tier.as_deref(), Some("Individual"));
    assert_eq!(snap.account_email.as_deref(), Some("octocat@github.com"));
    assert_eq!(snap.windows.len(), 3);

    let prem = snap
        .windows
        .iter()
        .find(|w| w.id == "premium_interactions")
        .unwrap();
    assert_eq!(prem.remaining_percent, 75);
    assert_eq!(prem.detail.as_deref(), Some("225/300"));
    assert_eq!(prem.reset_at.as_deref(), Some("2026-12-01"));

    let chat = snap.windows.iter().find(|w| w.id == "chat").unwrap();
    assert_eq!(chat.remaining_percent, 100);
    assert_eq!(chat.detail.as_deref(), Some("无限额度"));

    let comp = snap.windows.iter().find(|w| w.id == "completions").unwrap();
    assert_eq!(comp.remaining_percent, 75);
    assert_eq!(comp.detail.as_deref(), Some("1500/2000"));
}

#[test]
fn parse_grok_quota_response_extracts_tier_and_credits() {
    let user = json!({
        "user": {
            "email": "grok@x.ai",
            "subscription": {
                "subscriptionTier": "SuperGrok"
            }
        }
    });
    let billing = json!({
        "config": {
            "creditUsagePercent": 32.5,
            "weeklyCredits": {
                "total": 1000,
                "remaining": 675
            },
            "currentPeriod": {
                "end": "2026-12-01T00:00:00Z"
            }
        }
    });

    let snap = parse_grok_quota_response(
        Some(&user),
        Some(&billing),
        None,
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert_eq!(snap.plan_tier.as_deref(), Some("SuperGrok"));
    assert_eq!(snap.account_email.as_deref(), Some("grok@x.ai"));
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].remaining_percent, 68);
    assert_eq!(snap.windows[0].detail.as_deref(), Some("675/1000"));
    assert_eq!(
        snap.windows[0].reset_at.as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
}

#[test]
fn parse_zcode_quota_response_handles_personal_and_team() {
    let personal = json!({
        "code": 0,
        "data": {
            "plans": [{ "name": "ZCode Pro", "status": "active" }],
            "balances": [{
                "entitlement_id": "glm-coding",
                "show_name": "GLM 编码额度",
                "total_units": 500,
                "remaining_units": 400,
                "period_end": 1764500000
            }]
        }
    });
    let snap = parse_zcode_quota_response(
        &personal,
        Some("zc@z.ai".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert!(snap.error.is_none());
    // 阶段 040 S1（C018 补授权）："ZCode Pro" 剥 zcode 前缀 → "Pro"。
    assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].remaining_percent, 80);
    assert_eq!(snap.windows[0].detail.as_deref(), Some("400/500"));

    let team = json!({
        "code": 0,
        "data": {
            "level": "Team",
            "next_refresh_at": 1764600000,
            "total_usage": {
                "limit": 1000.0,
                "used": 250.0,
                "remaining": 750.0
            }
        }
    });
    let team_snap = parse_zcode_quota_response(&team, None, "2026-11-24T10:00:00Z".to_string());
    assert_eq!(team_snap.plan_tier.as_deref(), Some("Team"));
    assert_eq!(team_snap.windows[0].remaining_percent, 75);
}

#[test]
fn parse_bigmodel_coding_plan_quota_parses_pro_tier_and_remaining_percents() {
    let payload = json!({
        "code": 200,
        "success": true,
        "data": {
            "level": "pro",
            "limits": [
                {
                    "type": "CREDIT_LIMIT",
                    "unit": 3,
                    "number": 5,
                    "percentage": 92
                },
                {
                    "type": "CREDIT_LIMIT",
                    "unit": 6,
                    "number": 1,
                    "percentage": 68
                },
                {
                    "type": "TIME_LIMIT",
                    "unit": 5,
                    "number": 1,
                    "percentage": 10
                }
            ]
        }
    });

    let snap = parse_bigmodel_coding_plan_quota(
        &payload,
        "bigmodel",
        Some("zcode-user@bigmodel.cn".to_string()),
        "2026-11-24T10:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert!(snap.error.is_none());
    // 阶段 040 S1 预授权：BigModel 前缀拼接移除后 level "pro" → "Pro"。
    assert_eq!(snap.plan_tier.as_deref(), Some("Pro"));
    assert_eq!(
        snap.account_email.as_deref(),
        Some("zcode-user@bigmodel.cn")
    );
    assert_eq!(snap.windows.len(), 3);
    assert_eq!(snap.windows[0].id, "zcode_5h");
    assert_eq!(snap.windows[0].remaining_percent, 8);
    assert_eq!(snap.windows[1].id, "zcode_weekly");
    assert_eq!(snap.windows[1].remaining_percent, 32);
    assert_eq!(snap.windows[2].id, "zcode_mcp_monthly");
    assert_eq!(snap.windows[2].remaining_percent, 90);
}

/// 阶段 040 S1：合成无密钥测试 JWT（仅本地 base64url 编码，零网络、零真实密钥）。
fn make_test_jwt(payload_json: &str) -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#);
    let payload = URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
    format!("{header}.{payload}.synthetic-signature")
}

/// 阶段 040 S1 AT1：五家典型输入 → 契约 S1-① 规范短名（期望值逐条取自契约表）。
#[test]
fn format_plan_tier_normalizes_five_vendor_typical_inputs() {
    let cases: [(&str, &str); 16] = [
        ("BigModel Pro", "Pro"),                // S1-① 剥 bigmodel 前缀 + pro→Pro
        ("Z.AI Max", "Max"),                    // S1-① 剥 z.ai 前缀 + max→Max
        ("pro", "Pro"),                         // S1-① pro→Pro
        ("lite", "Lite"),                       // S1-① lite→Lite
        ("go", "Go"),                           // S1-① go→Go
        ("plus", "Plus"),                       // S1-① plus→Plus
        ("pro100", "Pro 100"),                  // S1-① pro100→Pro 100
        ("pro_200", "Pro 200"),                 // S1-① pro_200→Pro 200
        ("pro-500", "Pro 500"),                 // S1-① pro-500→Pro 500
        ("default_claude_pro", "Pro"),          // S1-① 剥 default_claude_ 前缀 + pro→Pro
        ("default_claude_max_5x", "Max 5x"),    // S1-① max_5x→Max 5x
        ("default_claude_max_20x", "Max 20x"),  // S1-① max_20x→Max 20x
        ("ultra", "Ultra"),                     // S1-① ultra→Ultra
        ("Google AI Pro", "Pro"),               // S1-① 剥 google ai 前缀 + pro→Pro
        ("Google AI Ultra 20TB", "Ultra 20TB"), // S1-① ultra 前缀 + 尾缀容量大写
        ("LEVEL_ALLEGRETTO", "Allegretto"),     // S1-① 剥 level_ 前缀 + Title Case 兑底
    ];
    for (raw, expected) in cases {
        assert_eq!(format_plan_tier(raw), expected, "input: {raw:?}");
    }
    // 契约 S1-①：trim 后为空返回空。
    assert_eq!(format_plan_tier(""), "");
    assert_eq!(format_plan_tier("   "), "");
    assert_eq!(format_plan_tier("claude_"), "");
}

/// C018 规则 1：混合大小写品牌词原样保留；全大写/全小写词转 Title Case。
#[test]
fn format_plan_tier_preserves_mixed_case_words_per_c018() {
    // C018-reply 规则 1：SuperGrok 混合大小写 → 原样保留，不降格为 Supergrok。
    assert_eq!(format_plan_tier("SuperGrok"), "SuperGrok");
    // C018-reply 规则 1：ALLEGRETTO 全大写 → Allegretto。
    assert_eq!(format_plan_tier("ALLEGRETTO"), "Allegretto");
    // C018-reply 规则 1：individual 全小写 → Individual。
    assert_eq!(format_plan_tier("individual"), "Individual");
    // 契约 AT1/S1-①：default_claude_pro → Pro（回归锚）。
    assert_eq!(format_plan_tier("default_claude_pro"), "Pro");
    // C018-reply 规则 1：`_` 转空格并折叠空白（Kimi 乐谱体系多词）。
    assert_eq!(format_plan_tier("andante_moderato"), "Andante Moderato");
}

/// 阶段 040 S1：Claude 提取优先 rateLimitTier（保 Max 5x/20x 档位精度），
/// 缺省或为空再回落 subscriptionType。
#[test]
fn extract_claude_plan_tier_prefers_rate_limit_tier_over_subscription_type() {
    let five_x = json!({
        "subscriptionType": "pro",
        "rateLimitTier": "default_claude_max_5x"
    });
    assert_eq!(extract_claude_plan_tier(&five_x).as_deref(), Some("Max 5x"));

    let twenty_x = json!({
        "subscriptionType": "pro",
        "rateLimitTier": "default_claude_max_20x"
    });
    assert_eq!(
        extract_claude_plan_tier(&twenty_x).as_deref(),
        Some("Max 20x")
    );

    // rateLimitTier 缺省 → 回落 subscriptionType。
    let fallback = json!({ "subscriptionType": "default_claude_pro" });
    assert_eq!(extract_claude_plan_tier(&fallback).as_deref(), Some("Pro"));

    // rateLimitTier 为空串同样回落。
    let empty_tier = json!({ "subscriptionType": "pro", "rateLimitTier": "" });
    assert_eq!(
        extract_claude_plan_tier(&empty_tier).as_deref(),
        Some("Pro")
    );

    // 两键皆缺 → None。
    assert_eq!(extract_claude_plan_tier(&json!({})), None);
}

/// 077 I-110：Pro 套餐 `default_claude_ai` 泛指占位绝不误显 `Ai`——
/// rateLimitTier 归一化后为 `"ai"`/`"default"` 泛指时跳过并回落
/// subscriptionType；`default_claude_max_5x/20x` 精度档严格保留既有
/// 优先级；仅泛指 rateLimitTier 且无 subscriptionType 时返回 None
/// （绝不返回 `"Ai"`）。
#[test]
fn extract_claude_plan_tier_skips_generic_ai_placeholder_and_keeps_max_tiers() {
    // ① Pro 套餐：default_claude_ai + pro → Some("Pro")（绝不 "Ai"）。
    let pro = json!({
        "subscriptionType": "pro",
        "rateLimitTier": "default_claude_ai"
    });
    assert_eq!(extract_claude_plan_tier(&pro).as_deref(), Some("Pro"));

    // ② default_claude_max_5x 精度档严格保留优先于 subscriptionType。
    let five_x = json!({
        "subscriptionType": "max",
        "rateLimitTier": "default_claude_max_5x"
    });
    assert_eq!(extract_claude_plan_tier(&five_x).as_deref(), Some("Max 5x"));

    // ③ default_claude_max_20x 同理。
    let twenty_x = json!({
        "subscriptionType": "max",
        "rateLimitTier": "default_claude_max_20x"
    });
    assert_eq!(
        extract_claude_plan_tier(&twenty_x).as_deref(),
        Some("Max 20x")
    );

    // ④ claude_ai 泛指（无 default_ 前缀）同样跳过 → 回落 team。
    let team = json!({
        "subscriptionType": "team",
        "rateLimitTier": "claude_ai"
    });
    assert_eq!(extract_claude_plan_tier(&team).as_deref(), Some("Team"));

    // ⑤ 仅泛指 rateLimitTier 且无 subscriptionType → None（绝不 "Ai"）。
    let ai_only = json!({ "rateLimitTier": "default_claude_ai" });
    assert_eq!(extract_claude_plan_tier(&ai_only), None);
}

/// 阶段 040 S1：Codex JWT 计划兑底——合成无密钥 JWT 本地 base64url 解码，
/// 零网络；非法 token 返 None。
#[test]
fn extract_codex_jwt_plan_tier_decodes_local_jwt_without_network() {
    // auth claim 内 chatgpt_plan_type：pro200 → Pro 200。
    let auth_claim =
        make_test_jwt(r#"{"https://api.openai.com/auth":{"chatgpt_plan_type":"pro200"}}"#);
    assert_eq!(
        extract_codex_jwt_plan_tier(&auth_claim, "").as_deref(),
        Some("Pro 200")
    );

    // 顶层 chatgpt_plan_type：go → Go。
    let top_level = make_test_jwt(r#"{"chatgpt_plan_type":"go"}"#);
    assert_eq!(
        extract_codex_jwt_plan_tier("", &top_level).as_deref(),
        Some("Go")
    );

    // 顶层 plan_type 兑底。
    let plan_type = make_test_jwt(r#"{"plan_type":"plus"}"#);
    assert_eq!(
        extract_codex_jwt_plan_tier(&plan_type, &plan_type).as_deref(),
        Some("Plus")
    );

    // 非法/非 JWT token → None。
    assert_eq!(extract_codex_jwt_plan_tier("garbage", "not.a.jwt"), None);
    assert_eq!(extract_codex_jwt_plan_tier("", ""), None);
}

#[test]
fn classify_api_vendor_quota_target_matches_known_hosts() {
    use ApiVendorQuotaTarget as T;
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://open.bigmodel.cn/api/paas/v4")),
        Some(T::BigmodelCn)
    );
    // Legacy bigmodel.cn host (BIGMODEL_QUOTA_URL) classifies identically.
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://bigmodel.cn/api/paas/v4")),
        Some(T::BigmodelCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.z.ai/api/paas/v4")),
        Some(T::ZaiGlobal)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.deepseek.com")),
        Some(T::DeepSeek)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.moonshot.cn/v1")),
        Some(T::MoonshotCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.moonshot.ai/v1")),
        Some(T::MoonshotAi)
    );
    // Unsupported vendors, private relays and empty URLs must not classify.
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://ark.cn-beijing.volces.com/api/v3")),
        None
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://relay.example.com/v1")),
        None
    );
    assert_eq!(classify_api_vendor_quota_target(Some("   ")), None);
    assert_eq!(classify_api_vendor_quota_target(None), None);
}

#[test]
fn classify_api_vendor_quota_target_recognizes_kimi_coding_plan_hosts() {
    use ApiVendorQuotaTarget as T;
    // Kimi Coding Plan API-key hosts: /coding, /coding/ and /coding/v1 all
    // classify to their regional target (I-069).
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.kimi.com/coding")),
        Some(T::KimiCodingCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.kimi.com/coding/")),
        Some(T::KimiCodingCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.kimi.com/coding/v1")),
        Some(T::KimiCodingCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.kimi.ai/coding/v1")),
        Some(T::KimiCodingGlobal)
    );
    // Moonshot balance hosts must keep their existing classification — no
    // misfire from the new kimi branches.
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.moonshot.cn/v1")),
        Some(T::MoonshotCn)
    );
    assert_eq!(
        classify_api_vendor_quota_target(Some("https://api.moonshot.ai/v1")),
        Some(T::MoonshotAi)
    );
    // A bare api.kimi.com host without the /coding prefix is not an
    // API-key quota target.
    assert_eq!(classify_api_vendor_quota_target(Some("https://api.kimi.com/v1")), None);
}

#[test]
fn classify_pi_provider_quota_target_maps_pi_provider_ids() {
    use ApiVendorQuotaTarget as T;
    assert_eq!(
        classify_pi_provider_quota_target(Some("kimi-coding")),
        Some(T::KimiCodingCn)
    );
    assert_eq!(
        classify_pi_provider_quota_target(Some("zai-coding-cn")),
        Some(T::BigmodelCn)
    );
    assert_eq!(classify_pi_provider_quota_target(Some("zai")), Some(T::ZaiGlobal));
    assert_eq!(classify_pi_provider_quota_target(Some("deepseek")), Some(T::DeepSeek));
    // C676 #4: empty-base_url quota routing by provider_id.
    assert_eq!(
        classify_pi_provider_quota_target(Some("opencode-go")),
        Some(T::OpenCodeGo)
    );
    assert_eq!(
        classify_pi_provider_quota_target(Some("opencode")),
        Some(T::OpenCodeGo)
    );
    assert_eq!(
        classify_pi_provider_quota_target(Some("moonshotai-cn")),
        Some(T::MoonshotCn)
    );
    assert_eq!(
        classify_pi_provider_quota_target(Some("moonshotai")),
        Some(T::MoonshotAi)
    );
    assert_eq!(
        classify_pi_provider_quota_target(Some(" ZAI-Coding-CN ")),
        Some(T::BigmodelCn)
    );
    // Unknown / blank / absent ids must not classify.
    assert_eq!(classify_pi_provider_quota_target(Some("unknown-provider")), None);
    assert_eq!(classify_pi_provider_quota_target(Some("   ")), None);
    assert_eq!(classify_pi_provider_quota_target(None), None);
}

#[test]
fn parse_deepseek_balance_quota_parses_cny_and_usd_balances() {
    let val = json!({
        "is_available": true,
        "balance_infos": [
            {
                "currency": "CNY",
                "total_balance": "110.00",
                "topped_up_balance": "100.00",
                "granted_balance": "10.00"
            },
            {
                "currency": "USD",
                "total_balance": "5.50",
                "granted_balance": "5.50"
            }
        ]
    });

    let snap = parse_deepseek_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.plan_tier.as_deref(), Some("DeepSeek 余额"));
    assert_eq!(snap.windows.len(), 2);

    let cny = &snap.windows[0];
    assert_eq!(cny.id, "deepseek_balance");
    assert_eq!(cny.label, "余额 (CNY)");
    assert_eq!(cny.remaining_percent, 100);
    assert_eq!(
        cny.detail.as_deref(),
        Some("总 ¥110.00（充值 ¥100.00 + 赠送 ¥10.00）")
    );

    let usd = &snap.windows[1];
    assert_eq!(usd.id, "deepseek_balance_USD");
    assert_eq!(usd.label, "余额 (USD)");
    assert_eq!(usd.remaining_percent, 100);
    assert_eq!(usd.detail.as_deref(), Some("总 $5.50（赠送 $5.50）"));
}

#[test]
fn parse_deepseek_balance_quota_marks_zero_balance_unavailable() {
    let val = json!({
        "is_available": false,
        "balance_infos": [{
            "currency": "CNY",
            "total_balance": "0.00"
        }]
    });

    let snap = parse_deepseek_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].remaining_percent, 0);
    assert_eq!(snap.windows[0].detail.as_deref(), Some("总 ¥0.00"));
}

#[test]
fn parse_moonshot_balance_quota_parses_available_cash_and_voucher() {
    let val = json!({
        "data": {
            "available_balance": "3.00",
            "cash_balance": "5.00",
            "voucher_balance": "0.00",
            "currency": "CNY"
        }
    });

    let snap = parse_moonshot_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.plan_tier.as_deref(), Some("Moonshot 余额"));
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].id, "moonshot_balance");
    assert_eq!(snap.windows[0].label, "余额 (CNY)");
    assert_eq!(snap.windows[0].remaining_percent, 100);
    assert_eq!(
        snap.windows[0].detail.as_deref(),
        Some("可用 ¥3.00 · 现金 ¥5.00 · 代金券 ¥0.00")
    );
}

#[test]
fn parse_moonshot_balance_quota_reports_error_code_payload() {
    let val = json!({
        "error": {
            "message": "Invalid API key provided",
            "type": "invalid_request_error"
        }
    });

    let snap = parse_moonshot_balance_quota(&val, "2026-11-24T10:00:00Z".to_string());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
    assert_eq!(snap.error.as_deref(), Some("Invalid API key provided"));
}

#[test]
fn sync_live_oauth_back_updates_rotated_codex_tokens_safely() {
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".codex")).unwrap();

    let mut cx_payload = SecretPayload::default();
    cx_payload.files.insert(
        CODEX_AUTH_KEY.to_string(),
        json!({
            "auth_mode": "chatgpt",
            "last_refresh": "2026-11-24T10:00:00Z",
            "tokens": {
                "access_token": "cx-old-acc",
                "refresh_token": "cx-old-ref",
                "account_id": "acct-cx-1"
            }
        })
        .to_string(),
    );
    // Older last_refresh rejected
    fs::write(
        home.join(".codex/auth.json"),
        json!({
            "auth_mode": "chatgpt",
            "last_refresh": "2026-11-24T09:00:00Z",
            "tokens": {
                "access_token": "cx-stale",
                "refresh_token": "cx-stale-ref",
                "account_id": "acct-cx-1"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        !sync_codex_live_oauth(&mut cx_payload, &home, false)
            .unwrap()
            .0
    );

    // Mismatched account_id rejected
    fs::write(
        home.join(".codex/auth.json"),
        json!({
            "auth_mode": "chatgpt",
            "last_refresh": "2026-11-25T10:00:00Z",
            "tokens": {
                "access_token": "cx-other",
                "refresh_token": "cx-other-ref",
                "account_id": "acct-cx-other"
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(
        !sync_codex_live_oauth(&mut cx_payload, &home, false)
            .unwrap()
            .0
    );

    // Matching account_id + newer last_refresh synced
    fs::write(
        home.join(".codex/auth.json"),
        json!({
            "auth_mode": "chatgpt",
            "last_refresh": "2026-11-25T10:00:00Z",
            "tokens": {
                "access_token": "cx-new-acc",
                "refresh_token": "cx-new-ref",
                "account_id": "acct-cx-1"
            }
        })
        .to_string(),
    )
    .unwrap();
    let (cx_changed, _) = sync_codex_live_oauth(&mut cx_payload, &home, false).unwrap();
    assert!(cx_changed);
    assert!(cx_payload.files[CODEX_AUTH_KEY].contains("cx-new-ref"));
}

// ---- Kimi Code v2 (I-047) ----

/// Real-shape `GET /coding/v1/usages` sample (wire keys confirmed from the
/// official kimi CLI 2.8.1 parseQuotaEntry/parseBoosterWallet sources):
/// four usage windows + booster wallet, no membership level -> plan_tier
/// must stay None (the endpoint never reports a plan name).
#[test]
fn parse_kimi_code_usage_quota_extracts_windows_and_booster() {
    let usage = json!({
        "usages": {
            "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
            "limit_7d": {"used_ratio": "0.5", "reset_time": "2026-11-30T00:00:00Z"},
            "limit_month_total": {"used_ratio": 0.25},
            "limit_month_code": {"used_ratio": 0.4}
        },
        "boosterWallet": {
            "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
            "monthlyChargeLimitEnabled": true,
            "monthlyChargeLimit": {"priceInCents": 1000, "currency": "USD"},
            "monthlyUsed": {"priceInCents": 500, "currency": "USD"}
        }
    });

    let snap = parse_kimi_code_usage_quota(&usage, None, "2026-11-27T10:00:00Z".to_string());
    assert!(snap.supported);
    assert_eq!(snap.plan_tier, None, "no membership level -> no invented plan tier");
    assert_eq!(snap.account_email, None);
    assert_eq!(snap.windows.len(), 5);

    let w5h = snap.windows.iter().find(|w| w.id == "kimi_5h").unwrap();
    assert_eq!(w5h.remaining_percent, 90);
    assert_eq!(w5h.reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));

    let w7d = snap.windows.iter().find(|w| w.id == "kimi_7d").unwrap();
    assert_eq!(w7d.remaining_percent, 50, "numeric string used_ratio coerced");

    assert_eq!(
        snap.windows.iter().find(|w| w.id == "kimi_month_total").unwrap().remaining_percent,
        75
    );
    assert_eq!(
        snap.windows.iter().find(|w| w.id == "kimi_month_code").unwrap().remaining_percent,
        60
    );

    let booster = snap.windows.iter().find(|w| w.id == "kimi_booster").unwrap();
    assert_eq!(booster.remaining_percent, 50);
    let detail = booster.detail.as_deref().unwrap();
    assert!(detail.contains("USD 2.50 / USD 5.00"), "detail: {detail}");
    assert!(detail.contains("月充值上限已启用"));
    assert!(detail.contains("USD 10.00"), "monthly limit: {detail}");
    assert!(detail.contains("USD 10.00（已用 USD 5.00）"), "monthly used: {detail}");
}

/// Missing/foreign booster wallet and partial usages must degrade to only
/// the windows that actually parsed; an absent usages map yields none.
#[test]
fn parse_kimi_code_usage_quota_degrades_partial_payloads() {
    let usage = json!({
        "usages": {
            "limit_5h": {"used_ratio": 1.0}
        },
        "boosterWallet": {"balance": {"type": "SUBSCRIPTION", "amount": 9_000_000}}
    });
    let snap = parse_kimi_code_usage_quota(&usage, Some("kimi-quota@example.com".into()), "t".into());
    assert!(snap.supported);
    assert_eq!(snap.windows.len(), 1, "non-BOOSTER wallet must not produce a window");
    assert_eq!(snap.windows[0].id, "kimi_5h");
    assert_eq!(snap.windows[0].remaining_percent, 0);
    assert_eq!(snap.account_email.as_deref(), Some("kimi-quota@example.com"));

    let empty = json!({"usages": {}});
    let snap = parse_kimi_code_usage_quota(&empty, None, "t".into());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
    assert_eq!(snap.plan_tier, None);
}

/// Legacy fallback: top-level limits[] entries when the usages map is
/// missing entirely.
#[test]
fn parse_kimi_code_usage_quota_falls_back_to_limits_array() {
    let usage = json!({
        "limits": [
            {"window": "5h", "used_ratio": 0.2, "reset_time": "2026-11-27T12:00:00Z"},
            {"type": "month_code", "usedRatio": "0.8"},
            {"name": "mystery", "label": "神秘额度", "used_ratio": 0.0}
        ]
    });
    let snap = parse_kimi_code_usage_quota(&usage, None, "t".into());
    assert!(snap.supported);
    assert_eq!(snap.windows.len(), 3);
    assert_eq!(snap.windows[0].id, "kimi_5h");
    assert_eq!(snap.windows[0].remaining_percent, 80);
    assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));
    assert_eq!(snap.windows[1].id, "kimi_month_code");
    assert_eq!(snap.windows[1].remaining_percent, 20);
    assert_eq!(snap.windows[2].label, "神秘额度");
}

/// A non-object payload must produce an explicit error snapshot, never a
/// panic and never an empty success.
#[test]
fn parse_kimi_code_usage_quota_rejects_non_object_payload() {
    let snap = parse_kimi_code_usage_quota(&json!("nope"), None, "t".into());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
    assert!(snap.error.as_deref().unwrap().contains("不是 JSON 对象"));
}

/// Kimi managed OAuth refresh primitive (loopback): the request must carry
/// the documented form fields + X-Msh identity headers.
#[tokio::test]
async fn refresh_kimi_token_loopback_sends_documented_form() {
    use crate::db::Db;
    use crate::oauth::{refresh_kimi_token_with_client, OAuthManager};
    use crate::crypto::CryptoService;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut s, _) = mock.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let body = json!({
            "access_token": "kimi_new_acc",
            "expires_in": 7200
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes()).await;
        let _ = req;
    });

    let tmp = tempdir().unwrap();
    let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
    let manager = OAuthManager::new(db, crypto);
    let refreshed = refresh_kimi_token_with_client(
        manager.http_client(),
        &format!("http://{addr}/api/oauth/token"),
        "kimi_old_ref",
        Some("device-1"),
    )
    .await
    .unwrap();
    assert_eq!(refreshed["access_token"], "kimi_new_acc");
    // Refresh response without refresh_token falls back to the previous one.
    assert_eq!(refreshed["refresh_token"], "kimi_old_ref");
}

fn kimi_quota_test_state(
    tmp: &tempfile::TempDir,
) -> (AppState, crate::db::ProfileRow) {
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::Db;
    use crate::herdr::HerdrClient;
    use crate::models::ProfileSummary;
    use crate::oauth::OAuthManager;

    let home = tmp.path().join("home");
    let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = Db::open(&tmp.path().join("panel.db")).unwrap();
    let state = AppState {
        config: AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: HerdrClient::new(home.clone()),
        oauth: OAuthManager::new(db.clone(), crypto.clone()),
        db,
        crypto,
    };
    let now = "2026-11-27T10:00:00Z".to_string();
    let row = crate::db::ProfileRow {
        summary: ProfileSummary {
            id: "kimi-quota-1".into(),
            agent: AgentKind::Kimi,
            name: "Kimi OAuth".into(),
            auth_kind: AuthKind::OAuth,
            base_url: None,
            model: Some("kimi-code/kimi-for-coding".into()),
            credential_hint: Some("Kimi Code OAuth".into()),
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
            is_host_default: None,
            host_api_remnants: None,
        },
        encrypted_payload: Vec::new(),
    };
    (state, row)
}

/// A fresh (far-from-expiry) Kimi token must short-circuit: Ok(false),
/// payload untouched, zero network (no listener exists at all).
#[tokio::test]
async fn ensure_fresh_kimi_skips_fresh_token_without_network() {
    use crate::models::SecretPayload;
    use std::collections::HashMap;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, row) = kimi_quota_test_state(&tmp);
    let mut files = HashMap::new();
    files.insert(
        KIMI_CODE_CREDENTIALS_KEY.to_string(),
        json!({
            "access_token": "kimi-acc-1",
            "refresh_token": "kimi-ref-1",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    );
    let mut payload = SecretPayload {
        files,
        ..Default::default()
    };
    let before = payload.files.clone();

    let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
        .await
        .unwrap();
    assert!(!refreshed, "fresh token must not trigger a refresh");
    assert_eq!(payload.files, before);
}

/// force=true with no stored refresh token must fail with the documented
/// refresh-unavailable error (offline: never reaches the auth endpoint).
#[tokio::test]
async fn ensure_fresh_kimi_force_without_refresh_token_bails() {
    use crate::models::SecretPayload;
    use std::collections::HashMap;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, row) = kimi_quota_test_state(&tmp);
    let mut files = HashMap::new();
    files.insert(
        KIMI_CODE_CREDENTIALS_KEY.to_string(),
        json!({"access_token": "kimi-acc-only"}).to_string(),
    );
    let mut payload = SecretPayload {
        files,
        ..Default::default()
    };

    let err = ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("无法自动续期"), "err: {err}");
}

/// Kimi OAuth card quota fetch end-to-end against a loopback usages
/// endpoint: base_url must come from the payload's config.toml
/// (providers."managed:kimi-code".base_url override), the access token
/// rides the Authorization header, and windows parse through the official
/// wire shape. Fresh token => no refresh, no host writes.
#[tokio::test]
async fn fetch_profile_quota_kimi_uses_config_base_url_and_parses_usages() {
    use crate::models::SecretPayload;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let hit_task = hit.clone();
    tokio::spawn(async move {
        let (mut s, _) = mock.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let req_lower = req.to_ascii_lowercase();
        assert!(req_lower.contains("get /usages"), "req: {req}");
        assert!(req_lower.contains("authorization: bearer kimi-acc-1"), "req: {req}");
        hit_task.store(true, Ordering::SeqCst);
        let body = json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
                "limit_7d": {"used_ratio": 0.5},
                "limit_month_total": {"used_ratio": 0.25},
                "limit_month_code": {"used_ratio": 0.4}
            },
            "boosterWallet": {
                "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
                "monthlyChargeLimitEnabled": false
            }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes()).await;
    });

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let mut files = HashMap::new();
    files.insert(
        KIMI_CONFIG_KEY.to_string(),
        format!(
            "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
        ),
    );
    files.insert(
        KIMI_CODE_CREDENTIALS_KEY.to_string(),
        json!({
            "access_token": "kimi-acc-1",
            "refresh_token": "kimi-ref-1",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    );
    let payload = SecretPayload {
        files,
        ..Default::default()
    };
    let encrypted = state.crypto.encrypt_json(&payload).unwrap();
    row.encrypted_payload = encrypted.into_bytes();
    state.db.insert_profile(&row).unwrap();

    let snap = fetch_profile_quota(&state, &row).await.unwrap();
    assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
    assert!(snap.supported);
    assert_eq!(snap.windows.len(), 5);
    assert_eq!(snap.windows[0].id, "kimi_5h");
    assert_eq!(snap.windows[0].remaining_percent, 90);
    assert!(snap.windows.iter().any(|w| w.id == "kimi_booster"));
    assert_eq!(snap.plan_tier, None);
}

/// Kimi Coding Plan API-key quota fetch end-to-end over loopback (I-069):
/// Bearer <api_key> + Accept headers hit the usages endpoint, the official
/// wire shape parses into the five windows (4 usages + booster), and a 403
/// maps to is_forbidden without ever echoing the api_key.
#[tokio::test]
async fn fetch_kimi_coding_vendor_quota_parses_usages_and_marks_forbidden() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let usage_body = json!({
        "usages": {
            "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-27T12:00:00Z"},
            "limit_7d": {"used_ratio": "0.5", "reset_time": "2026-11-30T00:00:00Z"},
            "limit_month_total": {"used_ratio": 0.25},
            "limit_month_code": {"used_ratio": 0.4}
        },
        "boosterWallet": {
            "balance": {"type": "BOOSTER", "amount": 500_000_000, "amountLeft": 250_000_000},
            "monthlyChargeLimitEnabled": true,
            "monthlyChargeLimit": {"priceInCents": 1000, "currency": "USD"},
            "monthlyUsed": {"priceInCents": 500, "currency": "USD"}
        }
    })
    .to_string();

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hit_ok = Arc::new(AtomicBool::new(false));
    let hit_task = hit_ok.clone();
    let req_count = Arc::new(AtomicUsize::new(0));
    let count_task = req_count.clone();
    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let req_lower = req.to_ascii_lowercase();
            assert!(req_lower.contains("get /coding/v1/usages"), "req: {req}");
            assert!(
                req_lower.contains("authorization: bearer sk-test-kimi-key"),
                "req: {req}"
            );
            assert!(req_lower.contains("accept: application/json"), "req: {req}");
            let resp = if count_task.fetch_add(1, Ordering::SeqCst) == 0 {
                hit_task.store(true, Ordering::SeqCst);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    usage_body.len(),
                    usage_body
                )
            } else {
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            };
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let http = reqwest::Client::new();
    let url = format!("http://{addr}/coding/v1/usages");
    let ok = fetch_kimi_coding_vendor_quota_at(
        &http,
        &url,
        "sk-test-kimi-key",
        "2026-11-27T10:00:00Z".to_string(),
    )
    .await
    .unwrap();
    assert!(hit_ok.load(Ordering::SeqCst), "usages endpoint must be hit");
    assert!(ok.supported);
    assert!(ok.error.is_none());
    assert!(!ok.is_forbidden);
    assert_eq!(ok.windows.len(), 5);
    let w5h = ok.windows.iter().find(|w| w.id == "kimi_5h").unwrap();
    assert_eq!(w5h.remaining_percent, 90);
    assert_eq!(w5h.reset_at.as_deref(), Some("2026-11-27T12:00:00Z"));
    assert_eq!(
        ok.windows.iter().find(|w| w.id == "kimi_month_total").unwrap().remaining_percent,
        75
    );
    assert_eq!(
        ok.windows.iter().find(|w| w.id == "kimi_month_code").unwrap().remaining_percent,
        60
    );
    let booster = ok.windows.iter().find(|w| w.id == "kimi_booster").unwrap();
    assert_eq!(booster.remaining_percent, 50);
    let detail = booster.detail.as_deref().unwrap();
    assert!(detail.contains("USD 2.50 / USD 5.00"), "detail: {detail}");

    let forbidden = fetch_kimi_coding_vendor_quota_at(
        &http,
        &url,
        "sk-test-kimi-key",
        "2026-11-27T10:00:00Z".to_string(),
    )
    .await
    .unwrap();
    assert!(forbidden.supported);
    assert!(forbidden.is_forbidden, "403 must set is_forbidden");
    assert!(forbidden.windows.is_empty());
    let err = forbidden.error.as_deref().unwrap_or_default();
    assert!(err.contains("403"), "err: {err}");
    assert!(!err.contains("sk-test-kimi-key"), "api_key must never be echoed: {err}");
}

// ---- I-094：Claude 合规化（契约 S2 单测 ①；062 S3 更新为原生 statusLine 读盘） ----

/// Claude OAuth 卡 `fetch_profile_quota` 必须零网络：非 ApiKey 卡改走原生
/// statusLine `rate_limits` 纯本地读盘通道（无缓存时返回 `supported: true`
/// 空窗口零网络引导文案）；payload 故意携带过期 token + RT：任何存活的
/// 伪造查额/代发刷新路径都会发起网络请求。`ensure_fresh_token(force=false)`
/// 恒 Ok(false)、force=true 明确拒止；`sync_live_oauth_back_to_profile` 对
/// Claude 零回写；Claude ApiKey 卡仍走第三方厂商余额分支（以不可分类
/// base_url 的厂商不支持快照实证 ApiKey 分支优先序未被短路影响）。
#[tokio::test]
async fn claude_quota_compliance_short_circuits_zero_network() {
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::Db;
    use crate::herdr::HerdrClient;
    use crate::models::ProfileSummary;
    use crate::oauth::OAuthManager;
    use std::collections::HashMap;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let crypto = CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
    let db = Db::open(&tmp.path().join("panel.db")).unwrap();
    let state = AppState {
        config: AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home.clone()),
            "127.0.0.1".to_string(),
            0,
            None,
            Vec::new(),
        )
        .unwrap(),
        herdr: HerdrClient::new(home.clone()),
        oauth: OAuthManager::new(db.clone(), crypto.clone()),
        db,
        crypto,
    };
    let now = Utc::now().to_rfc3339();
    let mk_row = |id: &str, auth_kind: AuthKind, encrypted: Vec<u8>| ProfileRow {
        summary: ProfileSummary {
            id: id.to_string(),
            agent: AgentKind::Claude,
            name: format!("Claude {id}"),
            auth_kind,
            base_url: None,
            model: None,
            credential_hint: None,
            tags: vec![],
            notes: None,
            is_active_default: false,
            created_at: now.clone(),
            updated_at: now.clone(),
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
        },
        encrypted_payload: encrypted,
    };

    // 1. Claude OAuth 卡：过期 token + RT。
    let creds = json!({
        "claudeAiOauth": {
            "accessToken": "cl-expired-acc",
            "refreshToken": "cl-refresh-me",
            "expiresAt": 1i64
        }
    });
    let mut files = HashMap::new();
    files.insert(
        crate::providers::claude::CREDENTIALS_KEY.to_string(),
        creds.to_string(),
    );
    let oauth_payload = SecretPayload {
        files,
        ..Default::default()
    };
    let row = mk_row(
        "claude-oauth-1",
        AuthKind::OAuth,
        state.crypto.encrypt_json(&oauth_payload).unwrap().into_bytes(),
    );
    state.db.insert_profile(&row).unwrap();

    let snap = fetch_profile_quota(&state, &row).await.unwrap();
    assert!(snap.supported, "无缓存读数时必须 supported=true 引导");
    assert!(snap.windows.is_empty());
    assert!(snap.plan_tier.is_none());
    let err = snap.error.as_deref().unwrap_or_default();
    // 134 S3 (C542)：零网络无读数提示文案更新。
    assert_eq!(err, "打开一次 Claude 并完成一轮对话后显示", "err: {err}");
    // G1 禁词红线：文案绝不回退成内部端点字面量（字面量经 concat 拼接，
    // 保证本静态门禁扫描自身零命中）。
    let forbidden_endpoint = concat!("/api/oauth", "/usage");
    assert!(!err.contains(forbidden_endpoint), "err: {err}");

    // 2. ensure_fresh：force=false 恒 Ok(false)；force=true 明确拒止。
    let mut payload = oauth_payload.clone();
    let fresh = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
        .await
        .unwrap();
    assert!(!fresh);
    let force_err = ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
        .await
        .unwrap_err();
    assert!(
        force_err.to_string().contains("面板不再代发刷新请求"),
        "err: {force_err}"
    );

    // 3. sync_live_oauth_back_to_profile 对 Claude 零回写（DB 密文不变）。
    let before = state.db.get_profile("claude-oauth-1").unwrap().unwrap();
    let changed = sync_live_oauth_back_to_profile(
        &state,
        "claude-oauth-1",
        AgentKind::Claude,
        &home,
        false,
    )
    .unwrap();
    assert!(!changed);
    let after = state.db.get_profile("claude-oauth-1").unwrap().unwrap();
    assert_eq!(before.encrypted_payload, after.encrypted_payload);

    // 4. Claude ApiKey 卡：仍走第三方厂商余额分支（不可分类 base_url →
    //    厂商不支持快照，而非 I-094 快照）。
    let api_payload = SecretPayload {
        api_key: Some("sk-claude-glm-test".to_string()),
        base_url: Some("https://relay.example.com/v1".to_string()),
        ..Default::default()
    };
    let api_row = mk_row(
        "claude-apikey-1",
        AuthKind::ApiKey,
        state.crypto.encrypt_json(&api_payload).unwrap().into_bytes(),
    );
    let api_snap = fetch_profile_quota(&state, &api_row).await.unwrap();
    assert!(!api_snap.supported);
    let api_err = api_snap.error.as_deref().unwrap_or_default();
    assert!(
        api_err.contains("该 API 供应商暂未开放公开余额查询接口"),
        "err: {api_err}"
    );
    assert!(
        !api_err.contains("I-094") && !api_err.contains("statusLine"),
        "ApiKey 卡不得落入 I-094 短路或 statusLine 通道: {api_err}"
    );
}

// ---- 062 S3：Claude 原生 statusLine 额度读盘单测（来源 1 / 来源 2 / 防串号 / 容错） ----

/// 来源 1：独立副号目录内的钩子落盘 `codinghub-rate-limits.json` 直接
/// 采纳：两窗口剩余百分比换算（25→75 / 60→40）、epoch `resets_at` 转
/// RFC3339、计划档位与邮箱来自账号目录自身身份文件。
#[test]
fn claude_statusline_source1_account_file_parses_windows() {
    use std::fs;
    use tempfile::tempdir;
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let account = tmp.path().join("accounts/claude-sub-1");
    fs::create_dir_all(&account).unwrap();
    fs::write(
        account.join(".claude.json"),
        json!({"oauthAccount": {"accountUuid": "uuid-sub-1", "emailAddress": "sub1@example.com"}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        account.join(".credentials.json"),
        json!({"claudeAiOauth": {"subscriptionType": "default_claude_pro", "rateLimitTier": "default_claude_max_5x"}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        account.join("codinghub-rate-limits.json"),
        json!({
            "rate_limits": {
                "five_hour": {"used_percentage": 25.0, "resets_at": 1795520000i64},
                "seven_day": {"used_percentage": 60.0}
            }
        })
        .to_string(),
    )
    .unwrap();

    let mut payload = SecretPayload::default();
    payload
        .extra_env
        .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
    let fixed_now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00+08:00")
        .unwrap()
        .with_timezone(&Utc);
    let snap = read_claude_statusline_quota_at(
        &home,
        &payload,
        fixed_now,
        "2026-01-01T00:00:00+08:00".to_string(),
    );

    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].id, "five_hour");
    assert_eq!(snap.windows[0].label, "5 小时窗口");
    assert_eq!(snap.windows[0].remaining_percent, 75);
    assert_eq!(
        snap.windows[0].reset_at,
        DateTime::<Utc>::from_timestamp(1795520000, 0).map(|dt| dt.to_rfc3339())
    );
    assert_eq!(snap.windows[0].detail, None);
    assert_eq!(snap.windows[0].group, None);
    assert_eq!(snap.windows[1].id, "seven_day");
    assert_eq!(snap.windows[1].label, "7 天窗口");
    assert_eq!(snap.windows[1].remaining_percent, 40);
    assert_eq!(snap.windows[1].reset_at, None);
    assert_eq!(snap.plan_tier.as_deref(), Some("Max 5x"));
    assert_eq!(snap.account_email.as_deref(), Some("sub1@example.com"));
}

/// 来源 2：宿主主号读 `<user_home>/.herdr/statusline-last.json`，本地
/// `oauthAccount.accountUuid` 与 `_herdr.account.id` 相等才采纳；
/// `account_email` 为空时以 `_herdr.account.label` 回填；RFC3339 字符串
/// `resets_at` 原样保留。
#[test]
fn claude_statusline_source2_herdr_last_json_adopts_matching_uuid() {
    use std::fs;
    use tempfile::tempdir;
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/.claude.json"),
        json!({"oauthAccount": {"accountUuid": "uuid-host-1"}}).to_string(),
    )
    .unwrap();
    fs::create_dir_all(home.join(".herdr")).unwrap();
    fs::write(
        home.join(".herdr/statusline-last.json"),
        json!({
            "_herdr": {"account": {"id": "uuid-host-1", "label": "host-label@example.com"}},
            "rate_limits": {"five_hour": {"used_percentage": 10.0, "resets_at": "2027-01-01T00:00:00Z"}}
        })
        .to_string(),
    )
    .unwrap();

    // 存量非零拷贝卡：payload 无 PANEL_ACCOUNT_DIR → 宿主主号语义。
    let payload = SecretPayload::default();
    let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());

    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].id, "five_hour");
    assert_eq!(snap.windows[0].remaining_percent, 90);
    assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    assert_eq!(snap.account_email.as_deref(), Some("host-label@example.com"));
}

/// 防串号对抗：独立副号（UUID 不匹配 / 本地 UUID 缺失）与宿主主号
/// （本地 UUID 与 herdr 记录不一致）都必须拒绝来源 2 读数，回落到
/// supported=true 空窗口引导文案，绝不误吃他号额度。
#[test]
fn claude_statusline_isolated_account_rejects_cross_account_herdr_reads() {
    use std::fs;
    use tempfile::tempdir;
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".herdr")).unwrap();
    let herdr_payload = json!({
        "_herdr": {"account": {"id": "uuid-host", "label": "host@example.com"}},
        "rate_limits": {"five_hour": {"used_percentage": 10.0}}
    })
    .to_string();
    fs::write(home.join(".herdr/statusline-last.json"), &herdr_payload).unwrap();

    // 场景 1：独立副号 uuid-sub ≠ herdr 记录的 uuid-host → 拒绝。
    let account = tmp.path().join("accounts/sub");
    fs::create_dir_all(&account).unwrap();
    fs::write(
        account.join(".claude.json"),
        json!({"oauthAccount": {"accountUuid": "uuid-sub"}}).to_string(),
    )
    .unwrap();
    let mut payload = SecretPayload::default();
    payload
        .extra_env
        .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
    let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
    assert!(snap.supported, "无可用读数仍须 supported=true 引导");
    assert!(snap.windows.is_empty());
    assert_eq!(
        snap.error.as_deref(),
        Some("打开一次 Claude 并完成一轮对话后显示")
    );

    // 场景 2：独立副号本地缺 .claude.json（UUID 缺失）→ 同样拒绝。
    let account_no_id = tmp.path().join("accounts/sub-no-id");
    fs::create_dir_all(&account_no_id).unwrap();
    let mut payload_no_id = SecretPayload::default();
    payload_no_id.extra_env.insert(
        PANEL_ACCOUNT_DIR_ENV.to_string(),
        account_no_id.display().to_string(),
    );
    let snap = read_claude_statusline_quota(&home, &payload_no_id, "t".to_string());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());

    // 场景 3：宿主主号本地 UUID（uuid-other）与 herdr 记录（uuid-host）
    // 均有值但不相等 → 拒绝。
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude/.claude.json"),
        json!({"oauthAccount": {"accountUuid": "uuid-other"}}).to_string(),
    )
    .unwrap();
    let snap = read_claude_statusline_quota(&home, &SecretPayload::default(), "t".to_string());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
}

/// 容错：身份/读数文件全部畸形（坏 JSON / used_percentage 非数值）时
/// 不 panic、不报错，静默回落 supported=true 空窗口引导快照。
#[test]
fn claude_statusline_tolerates_malformed_json_and_invalid_windows() {
    use std::fs;
    use tempfile::tempdir;
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let account = tmp.path().join("accounts/broken");
    fs::create_dir_all(&account).unwrap();
    fs::write(account.join(".claude.json"), "{not-json").unwrap();
    fs::write(account.join(".credentials.json"), "][").unwrap();
    fs::write(account.join("codinghub-rate-limits.json"), "{{{").unwrap();
    fs::create_dir_all(home.join(".herdr")).unwrap();
    fs::write(home.join(".herdr/statusline-last.json"), "oops").unwrap();

    let mut payload = SecretPayload::default();
    payload
        .extra_env
        .insert(PANEL_ACCOUNT_DIR_ENV.to_string(), account.display().to_string());
    let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
    assert!(snap.plan_tier.is_none());
    assert!(snap.account_email.is_none());
    assert_eq!(
        snap.error.as_deref(),
        Some("打开一次 Claude 并完成一轮对话后显示")
    );

    // 畸形窗口（used_percentage 非数值）同样零命中并回落引导文案。
    fs::write(
        account.join("codinghub-rate-limits.json"),
        json!({"rate_limits": {"five_hour": {"used_percentage": "25"}}}).to_string(),
    )
    .unwrap();
    let snap = read_claude_statusline_quota(&home, &payload, "t".to_string());
    assert!(snap.supported);
    assert!(snap.windows.is_empty());
}

/// 134 S3：来源 1（本账号目录 `codinghub-rate-limits.json`）优先于来源 2（`statusline-last.json`），
/// 快照带上读数文件自身的 `updated_at`，且重置时间已过的窗口标为「已重置」（用量按 0 计）。
#[test]
fn claude_statusline_stage134_priority_reset_and_reading_updated_at() {
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".herdr")).unwrap();
    fs::write(
        home.join(".claude/.claude.json"),
        json!({"oauthAccount": {"accountUuid": "uuid-host-134"}}).to_string(),
    )
    .unwrap();

    // 两个来源都存在时，本账号目录的 codinghub-rate-limits.json 必须优先于 herdr statusline-last.json
    fs::write(
        home.join(".claude/codinghub-rate-limits.json"),
        json!({
            "rate_limits": {
                "five_hour": {"used_percentage": 42.0, "resets_at": "2026-12-11T10:00:00Z"},
                "seven_day": {"used_percentage": 17.0, "resets_at": "2026-12-15T10:00:00Z"}
            },
            "updated_at": "2026-12-11T08:30:00Z"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        home.join(".herdr/statusline-last.json"),
        json!({
            "_herdr": {"account": {"id": "uuid-host-134"}},
            "rate_limits": {
                "five_hour": {"used_percentage": 99.0, "resets_at": "2026-12-15T10:00:00Z"}
            },
            "updated_at": "2026-12-11T09:00:00Z"
        })
        .to_string(),
    )
    .unwrap();

    let now = DateTime::parse_from_rfc3339("2026-12-11T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let snap = read_claude_statusline_quota_at(
        &home,
        &SecretPayload::default(),
        now,
        "2026-12-11T12:00:00Z".to_string(),
    );
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.updated_at, "2026-12-11T08:30:00Z");
    assert_eq!(snap.windows.len(), 2);
    // five_hour 重置时间已过 → 标为「已重置」，用量按 0 计（remaining_percent = 100）
    assert_eq!(snap.windows[0].id, "five_hour");
    assert_eq!(snap.windows[0].remaining_percent, 100);
    assert_eq!(snap.windows[0].detail.as_deref(), Some("已重置"));
    // seven_day 尚未重置 → 保持来源 1 的 17% 已用（83% 剩余），未误读来源 2 的 99%
    assert_eq!(snap.windows[1].id, "seven_day");
    assert_eq!(snap.windows[1].remaining_percent, 83);
    assert_eq!(snap.windows[1].detail, None);

    // 当读数 JSON 缺 updated_at 时回落文件 mtime（RFC3339），不返回调用方占位字符串
    fs::write(
        home.join(".claude/codinghub-rate-limits.json"),
        json!({
            "rate_limits": {
                "five_hour": {"used_percentage": 22.0, "resets_at": "2026-12-12T10:00:00Z"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let snap2 = read_claude_statusline_quota_at(
        &home,
        &SecretPayload::default(),
        now,
        "fallback-caller-ts".to_string(),
    );
    assert_ne!(snap2.updated_at, "fallback-caller-ts");
    assert!(DateTime::parse_from_rfc3339(&snap2.updated_at).is_ok());
    assert_eq!(snap2.windows[0].remaining_percent, 78);
}

// ---- I-089：Kimi 存量默认卡盘上优先回采（契约 S2 单测 ②） ----

/// 活跃默认存量卡的盘上 RT 已被原生 CLI 轮换且未过期 ⇒ ensure_fresh_kimi
/// 先回采盘上新 token 直接同步回库并返回 Ok(false)，零网络发包（本测试
/// 不存在任何监听器；若误触发刷新，对 auth.kimi.com 的请求必然失败）。
#[tokio::test]
async fn kimi_active_default_harvests_rotated_disk_token_without_network() {
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    row.summary.is_active_default = true;
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
    fs::write(
        home.join(".kimi/credentials/kimi-code.json"),
        json!({
            "access_token": "acc-disk-new",
            "refresh_token": "rt-disk-new",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();

    let mut payload = SecretPayload {
        files: HashMap::from([(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": "acc-db-old",
                "refresh_token": "rt-db-old",
                "expires_at": Utc::now().timestamp() - 1000
            })
            .to_string(),
        )]),
        ..Default::default()
    };
    row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
        .await
        .unwrap();
    assert!(!refreshed, "盘上未过期新 token 必须免刷新（零网络）");

    // 回采已同步回库：DB 里的 RT 是盘上轮换后的新 RT，绝非库里旧 RT。
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    let db_payload: SecretPayload = state
        .crypto
        .decrypt_json(std::str::from_utf8(&db_row.encrypted_payload).unwrap())
        .unwrap();
    let db_creds: Value =
        serde_json::from_str(&db_payload.files[KIMI_CODE_CREDENTIALS_KEY]).unwrap();
    assert_eq!(db_creds["refresh_token"], "rt-disk-new");
    assert_eq!(db_creds["access_token"], "acc-disk-new");
}

/// 盘上 RT 已轮换但 token 已过期 ⇒ ensure_fresh_kimi 用盘上**新 RT** 发
/// 刷新（绝不拿库里旧 RT 撞 400 invalid_grant），并双向原子写回 DB 与
/// 宿主活文件。loopback 回声端点实证请求体里的 refresh_token。
#[tokio::test]
async fn kimi_expired_disk_token_refreshes_with_disk_rt_loopback() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let observed = Arc::new(Mutex::new(String::new()));
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    {
        let observed = observed.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *observed.lock().unwrap() = req;
            let body = json!({
                "access_token": "acc-mock-2",
                "refresh_token": "rt-mock-2",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
    }

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    row.summary.is_active_default = true;
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
    fs::write(
        home.join(".kimi/credentials/kimi-code.json"),
        json!({
            "access_token": "acc-disk-old",
            "refresh_token": "rt-disk-new",
            "expires_at": Utc::now().timestamp() - 10
        })
        .to_string(),
    )
    .unwrap();

    let mut payload = SecretPayload {
        files: HashMap::from([(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": "acc-db-old",
                "refresh_token": "rt-db-old",
                "expires_at": Utc::now().timestamp() - 1000
            })
            .to_string(),
        )]),
        ..Default::default()
    };
    row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_kimi_at(
        &state,
        &row,
        &mut payload,
        false,
        &format!("http://{addr}/api/oauth/token"),
    )
    .await
    .unwrap();
    assert!(refreshed);

    // 刷新请求携带的是盘上轮换后的新 RT，绝不是库里旧 RT。
    let req = observed.lock().unwrap().clone();
    let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
    assert!(form.contains("refresh_token=rt-disk-new"), "form: {form}");
    assert!(
        !form.contains("rt-db-old"),
        "stale DB RT must never be sent: {form}"
    );

    // DB 双向写回：payload 与 DB 均为 mock 轮换后的新 token 对。
    assert!(payload.files[KIMI_CODE_CREDENTIALS_KEY].contains("rt-mock-2"));
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    let db_payload: SecretPayload = state
        .crypto
        .decrypt_json(std::str::from_utf8(&db_row.encrypted_payload).unwrap())
        .unwrap();
    assert!(db_payload.files[KIMI_CODE_CREDENTIALS_KEY].contains("rt-mock-2"));

    // 宿主活文件同步写回（is_active_default 双向原子回写）。
    let disk = fs::read_to_string(home.join(".kimi/credentials/kimi-code.json")).unwrap();
    assert!(disk.contains("rt-mock-2"), "disk: {disk}");
}

// ---- D-017：零拷贝 Kimi 卡（契约 S2 单测 ③） ----

/// 零拷贝 Kimi 卡直接读写 accountDir/credentials/kimi-code.json：刷新用
/// 盘上 RT、原子回写盘上文件（0600），SQLite 密文与 payload 均不留轮换 RT。
#[tokio::test]
async fn kimi_zero_copy_card_reads_writes_account_dir_only() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let observed = Arc::new(Mutex::new(String::new()));
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    {
        let observed = observed.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *observed.lock().unwrap() = req;
            let body = json!({
                "access_token": "zc-acc-mock",
                "refresh_token": "zc-rt-mock",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
    }

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let account_dir = tmp.path().join("account-kimi");
    fs::create_dir_all(account_dir.join("credentials")).unwrap();
    fs::write(
        account_dir.join("credentials/kimi-code.json"),
        json!({
            "access_token": "zc-acc-old",
            "refresh_token": "zc-rt-old",
            "expires_at": Utc::now().timestamp() - 10
        })
        .to_string(),
    )
    .unwrap();

    let stale_db_creds = json!({
        "access_token": "db-acc",
        "refresh_token": "db-rt",
        "expires_at": Utc::now().timestamp() - 9999
    })
    .to_string();
    let mut payload = SecretPayload {
        files: HashMap::from([(KIMI_CODE_CREDENTIALS_KEY.to_string(), stale_db_creds.clone())]),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    row.encrypted_payload = cipher_before.clone();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_kimi_at(
        &state,
        &row,
        &mut payload,
        false,
        &format!("http://{addr}/api/oauth/token"),
    )
    .await
    .unwrap();
    assert!(refreshed);

    // 刷新请求携带盘上 RT，绝不携带 SQLite 陈旧副本 RT。
    let req = observed.lock().unwrap().clone();
    let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
    assert!(form.contains("refresh_token=zc-rt-old"), "form: {form}");
    assert!(!form.contains("db-rt"), "stale DB RT must never be sent: {form}");

    // 盘上文件原子回写新 token 对，权限 0600。
    let disk_path = account_dir.join("credentials/kimi-code.json");
    let disk = fs::read_to_string(&disk_path).unwrap();
    assert!(disk.contains("zc-rt-mock"), "disk: {disk}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&disk_path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // SQLite 不留轮换 RT：密文逐字节不变；payload 内存副本亦不被改写。
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    assert_eq!(db_row.encrypted_payload, cipher_before);
    assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
}

/// 零拷贝 Kimi 卡盘上 token 未过期 ⇒ Ok(false) 零网络，SQLite 密文不变。
#[tokio::test]
async fn kimi_zero_copy_fresh_disk_token_skips_refresh_without_network() {
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let account_dir = tmp.path().join("account-kimi");
    fs::create_dir_all(account_dir.join("credentials")).unwrap();
    fs::write(
        account_dir.join("credentials/kimi-code.json"),
        json!({
            "access_token": "zc-acc-live",
            "refresh_token": "zc-rt-live",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();

    let stale_db_creds = json!({
        "access_token": "db-acc",
        "refresh_token": "db-rt",
        "expires_at": Utc::now().timestamp() - 9999
    })
    .to_string();
    let mut payload = SecretPayload {
        files: HashMap::from([(KIMI_CODE_CREDENTIALS_KEY.to_string(), stale_db_creds.clone())]),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    row.encrypted_payload = cipher_before.clone();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
        .await
        .unwrap();
    assert!(!refreshed, "fresh disk token must not trigger refresh");
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    assert_eq!(db_row.encrypted_payload, cipher_before);
    assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
}

/// 零拷贝 Kimi host_default 卡（`PANEL_ACCOUNT_DIR=__HOST_DEFAULT__`）
/// 盘上（`.kimi-code` v2 布局）token 未过期 ⇒ 经哨兵解析直读宿主活文件，
/// Ok(false) 零网络、零 DB 密文变化——即使 `is_active_default` 也绝不
/// 触发 legacy 回采把宿主活 RT 回写 SQLite（D-017 权威源回归钉）。
#[tokio::test]
async fn kimi_host_default_zero_copy_fresh_disk_token_never_touches_db() {
    use std::collections::HashMap;
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    row.summary.is_active_default = true;
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".kimi-code/credentials")).unwrap();
    fs::write(
        home.join(".kimi-code/credentials/kimi-code.json"),
        json!({
            "access_token": "hd-acc-live",
            "refresh_token": "hd-rt-live",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();

    let stale_db_creds = json!({
        "access_token": "db-acc-stale",
        "refresh_token": "db-rt-stale",
        "expires_at": Utc::now().timestamp() - 9999
    })
    .to_string();
    let mut payload = SecretPayload {
        files: HashMap::from([(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            stale_db_creds.clone(),
        )]),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            "__HOST_DEFAULT__".to_string(),
        )]),
        ..Default::default()
    };
    let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    row.encrypted_payload = cipher_before.clone();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_oauth_payload(&state, &row, &mut payload, false)
        .await
        .unwrap();
    assert!(!refreshed, "fresh host-default disk token must skip refresh");

    // 零 DB 密文变化：legacy 回采（把盘上活 RT 写进 SQLite）不得发生。
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    assert_eq!(db_row.encrypted_payload, cipher_before);
    assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);

    // 盘上活文件保持原样。
    let disk = fs::read_to_string(home.join(".kimi-code/credentials/kimi-code.json")).unwrap();
    assert!(disk.contains("hd-rt-live"), "disk: {disk}");
}

/// 零拷贝 Kimi host_default 卡盘上（`.kimi` 主布局）token 已过期 ⇒ 用盘上
/// RT 经 loopback 刷新，结果只原子回写盘上活文件；SQLite 密文逐字节不变，
/// `is_active_default` 也不触发 legacy 双向回写（D-017：轮换 RT 不进库）。
#[tokio::test]
async fn kimi_host_default_zero_copy_expired_token_refresh_writes_disk_only() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let observed = Arc::new(Mutex::new(String::new()));
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    {
        let observed = observed.clone();
        tokio::spawn(async move {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *observed.lock().unwrap() = req;
            let body = json!({
                "access_token": "hd-acc-mock",
                "refresh_token": "hd-rt-mock",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        });
    }

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    row.summary.is_active_default = true;
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join(".kimi/credentials")).unwrap();
    fs::write(
        home.join(".kimi/credentials/kimi-code.json"),
        json!({
            "access_token": "hd-acc-old",
            "refresh_token": "hd-rt-disk",
            "expires_at": Utc::now().timestamp() - 10
        })
        .to_string(),
    )
    .unwrap();

    let stale_db_creds = json!({
        "access_token": "db-acc-stale",
        "refresh_token": "db-rt-stale",
        "expires_at": Utc::now().timestamp() - 9999
    })
    .to_string();
    let mut payload = SecretPayload {
        files: HashMap::from([(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            stale_db_creds.clone(),
        )]),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            "__HOST_DEFAULT__".to_string(),
        )]),
        ..Default::default()
    };
    let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    row.encrypted_payload = cipher_before.clone();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_kimi_at(
        &state,
        &row,
        &mut payload,
        false,
        &format!("http://{addr}/api/oauth/token"),
    )
    .await
    .unwrap();
    assert!(refreshed);

    // 刷新请求携带盘上 RT，绝不携带 SQLite 陈旧副本 RT。
    let req = observed.lock().unwrap().clone();
    let (_, form) = req.split_once("\r\n\r\n").expect("request must have a body");
    assert!(form.contains("refresh_token=hd-rt-disk"), "form: {form}");
    assert!(
        !form.contains("db-rt-stale"),
        "stale DB RT must never be sent: {form}"
    );

    // 只写盘：宿主活文件原子回写 mock 轮换后的新 token 对。
    let disk = fs::read_to_string(home.join(".kimi/credentials/kimi-code.json")).unwrap();
    assert!(disk.contains("hd-rt-mock"), "disk: {disk}");
    assert!(disk.contains("hd-acc-mock"), "disk: {disk}");

    // 零 DB 密文变化：legacy 双向回写（is_active_default）不得发生。
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    assert_eq!(db_row.encrypted_payload, cipher_before);
    assert_eq!(payload.files[KIMI_CODE_CREDENTIALS_KEY], stale_db_creds);
}

/// 零拷贝 Kimi 卡的 fetch_profile_quota：Bearer 直取盘上活 token（而非
/// SQLite 陈旧副本），经 loopback usages 端点实证并解析出额度窗口。
#[tokio::test]
async fn kimi_zero_copy_quota_fetch_bears_disk_token() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let hit_task = hit.clone();
    tokio::spawn(async move {
        let (mut s, _) = mock.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let req_lower = req.to_ascii_lowercase();
        assert!(
            req_lower.contains("authorization: bearer zc-acc-live"),
            "req: {req}"
        );
        hit_task.store(true, Ordering::SeqCst);
        let body = json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.1, "reset_time": "2026-11-29T12:00:00Z"},
                "limit_7d": {"used_ratio": 0.5}
            }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = s.write_all(resp.as_bytes()).await;
    });

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let account_dir = tmp.path().join("account-kimi");
    fs::create_dir_all(account_dir.join("credentials")).unwrap();
    fs::write(
        account_dir.join("credentials/kimi-code.json"),
        json!({
            "access_token": "zc-acc-live",
            "refresh_token": "zc-rt-live",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();

    let mut files = HashMap::new();
    files.insert(
        KIMI_CONFIG_KEY.to_string(),
        format!(
            "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
        ),
    );
    files.insert(
        KIMI_CODE_CREDENTIALS_KEY.to_string(),
        json!({
            "access_token": "db-acc-stale",
            "refresh_token": "db-rt",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    );
    let payload = SecretPayload {
        files,
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    state.db.insert_profile(&row).unwrap();

    let snap = fetch_profile_quota(&state, &row).await.unwrap();
    assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
    assert!(snap.supported);
    assert!(!snap.windows.is_empty());
    assert_eq!(snap.windows[0].id, "kimi_5h");
    assert_eq!(snap.windows[0].remaining_percent, 90);
}

// ---- I-151: OpenCode Go quota ----

#[test]
fn classify_api_vendor_quota_target_recognizes_opencode_go_and_excludes_non_go() {
    use ApiVendorQuotaTarget as T;
    assert_eq!(T::OpenCodeGo.quota_url(), "https://opencode.ai/zen/go/v1/usage");

    for positive in [
        "https://opencode.ai/zen/go",
        "https://opencode.ai/zen/go/",
        "https://opencode.ai/zen/go/v1",
        "https://opencode.ai/inference/go",
        "https://opencode.ai/inference/go/v1",
        "HTTPS://OPENCODE.AI:443/ZEN/GO/V1?foo=bar#frag",
        "https://api.opencode.ai/inference/go/v1/",
        "opencode.ai/zen/go",
    ] {
        assert_eq!(
            classify_api_vendor_quota_target(Some(positive)),
            Some(T::OpenCodeGo),
            "expected OpenCodeGo for {positive}"
        );
    }

    for negative in [
        "https://opencode.ai/zen",
        "https://opencode.ai/zen/v1",
        "https://opencode.ai/inference",
        "https://opencode.ai/zen/goofy",
        "https://opencode.ai/inference/google",
        "https://notopencode.ai/zen/go",
        "https://relay.example.com/opencode.ai/zen/go",
        "https://opencode.ai@evil.example.com/zen/go",
    ] {
        assert_eq!(
            classify_api_vendor_quota_target(Some(negative)),
            None,
            "expected None for {negative}"
        );
    }

    assert_eq!(classify_pi_provider_quota_target(Some("opencode-go")), Some(T::OpenCodeGo));
    assert_eq!(classify_pi_provider_quota_target(Some("OpenCode-Go")), Some(T::OpenCodeGo));
    // C676 #4: empty-base_url quota routing maps the `opencode`
    // provider id to the OpenCode Go quota target as well (URL-based
    // classification above still excludes non-Go zen endpoints).
    assert_eq!(classify_pi_provider_quota_target(Some("opencode")), Some(T::OpenCodeGo));
}

#[test]
fn parse_opencode_go_usage_quota_extracts_all_three_windows_ok() {
    let payload = json!({
        "usage": {
            "rolling": { "status": "ok", "percent": 45, "resetsAt": "2026-12-03T15:00:00Z" },
            "weekly": { "status": "ok", "percent": "20.4", "resetAt": "2026-12-08T00:00:00Z" },
            "monthly": { "status": "ok", "percent": 5, "reset_at": "2027-01-01T00:00:00Z" }
        }
    });
    let snap = parse_opencode_go_usage_quota(&payload, "2026-12-03T10:00:00Z".into());
    assert!(snap.supported);
    assert!(!snap.is_forbidden);
    assert!(snap.error.is_none());
    assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
    assert_eq!(snap.windows.len(), 3);

    assert_eq!(snap.windows[0].id, "opencode_go_rolling");
    assert_eq!(snap.windows[0].label, "5 小时额度");
    assert_eq!(snap.windows[0].remaining_percent, 55);
    assert_eq!(snap.windows[0].reset_at.as_deref(), Some("2026-12-03T15:00:00Z"));
    assert_eq!(snap.windows[0].detail.as_deref(), Some("状态：正常 (ok)"));

    assert_eq!(snap.windows[1].id, "opencode_go_weekly");
    assert_eq!(snap.windows[1].label, "7 天额度");
    assert_eq!(snap.windows[1].remaining_percent, 80);
    assert_eq!(snap.windows[1].reset_at.as_deref(), Some("2026-12-08T00:00:00Z"));
    assert_eq!(snap.windows[1].detail.as_deref(), Some("状态：正常 (ok)"));

    assert_eq!(snap.windows[2].id, "opencode_go_monthly");
    assert_eq!(snap.windows[2].label, "月度额度");
    assert_eq!(snap.windows[2].remaining_percent, 95);
    assert_eq!(snap.windows[2].reset_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    assert_eq!(snap.windows[2].detail.as_deref(), Some("状态：正常 (ok)"));
}

#[test]
fn parse_opencode_go_usage_quota_handles_rate_limited_and_partial_windows() {
    let rate_limited = json!({
        "usage": {
            "rolling": { "status": "rate-limited", "percent": 100, "resetsAt": "2026-12-03T15:00:00Z" },
            "weekly": { "status": "warning", "percent": 120 },
            "monthly": { "status": "ok", "percent": -5 }
        }
    });
    let snap = parse_opencode_go_usage_quota(&rate_limited, "t".into());
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
    assert_eq!(snap.windows.len(), 3);
    assert_eq!(snap.windows[0].remaining_percent, 0);
    assert_eq!(
        snap.windows[0].detail.as_deref(),
        Some("状态：已限流 (rate-limited)")
    );
    assert_eq!(
        snap.windows[0].reset_at.as_deref(),
        Some("2026-12-03T15:00:00Z")
    );
    assert_eq!(snap.windows[1].remaining_percent, 0);
    assert_eq!(snap.windows[1].detail.as_deref(), Some("状态：warning"));
    assert_eq!(snap.windows[2].remaining_percent, 100);

    let partial = json!({
        "usage": {
            "rolling": { "status": "ok" },
            "weekly": { "status": "ok", "percent": "NaN" },
            "monthly": { "percent": 25 }
        }
    });
    let snap = parse_opencode_go_usage_quota(&partial, "t".into());
    assert!(snap.supported);
    assert!(snap.error.is_none());
    assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].id, "opencode_go_monthly");
    assert_eq!(snap.windows[0].remaining_percent, 75);
    assert_eq!(snap.windows[0].detail, None);
}

#[test]
fn parse_opencode_go_usage_quota_reports_missing_or_invalid_payloads() {
    for bad in [
        json!("nope"),
        json!([]),
    ] {
        let snap = parse_opencode_go_usage_quota(&bad, "t".into());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert_eq!(snap.plan_tier, None);
        assert!(snap.error.as_deref().unwrap().contains("不是 JSON 对象"));
    }

    for missing in [
        json!({}),
        json!({ "usage": null }),
        json!({ "usage": { "rolling": { "status": "ok" }, "weekly": { "percent": "Infinity" }, "monthly": {} } }),
    ] {
        let snap = parse_opencode_go_usage_quota(&missing, "t".into());
        assert!(snap.supported);
        assert!(snap.windows.is_empty());
        assert_eq!(snap.plan_tier, None);
        assert_eq!(
            snap.error.as_deref(),
            Some("OpenCode Go 配额响应缺少有效用量字段")
        );
    }
}

#[tokio::test]
async fn fetch_opencode_go_vendor_quota_loopback_ok_rate_limited_errors_and_redaction() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let secret = "mock-go-token-redact-01";
    let ok_body = json!({
        "usage": {
            "rolling": { "status": "ok", "percent": 45, "resetsAt": "2026-12-03T15:00:00Z" },
            "weekly": { "status": "ok", "percent": 20, "resetsAt": "2026-12-08T00:00:00Z" },
            "monthly": { "status": "ok", "percent": 5, "resetsAt": "2027-01-01T00:00:00Z" }
        }
    })
    .to_string();
    let rl_body = json!({
        "usage": {
            "rolling": { "status": "rate-limited", "percent": 100, "resetsAt": "2026-12-03T16:00:00Z" },
            "weekly": { "status": "ok", "percent": 60 },
            "monthly": { "status": "ok", "percent": 30 }
        }
    })
    .to_string();
    let echo_401_body = format!("invalid bearer token {secret} expired");
    let invalid_json_body = format!("not-json-{secret}");

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let seq = Arc::new(AtomicUsize::new(0));
    let seq_task = seq.clone();
    tokio::spawn(async move {
        for _ in 0..6 {
            let (mut s, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let req_lower = req.to_ascii_lowercase();
            assert!(req_lower.contains("get /zen/go/v1/usage"), "req: {req}");
            assert!(
                req.contains(&format!("Bearer {secret}"))
                    || req_lower.contains(&format!("authorization: bearer {}", secret.to_ascii_lowercase())),
                "req: {req}"
            );
            assert!(req_lower.contains("accept: application/json"), "req: {req}");
            let idx = seq_task.fetch_add(1, Ordering::SeqCst);
            let resp = match idx {
                0 => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    ok_body.len(),
                    ok_body
                ),
                1 => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    rl_body.len(),
                    rl_body
                ),
                2 => format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    echo_401_body.len(),
                    echo_401_body
                ),
                3 => "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                4 => "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\noops".to_string(),
                _ => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    invalid_json_body.len(),
                    invalid_json_body
                ),
            };
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let http = reqwest::Client::new();
    let url = format!("http://{addr}/zen/go/v1/usage");

    let ok = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(ok.supported);
    assert!(ok.error.is_none());
    assert!(!ok.is_forbidden);
    assert_eq!(ok.plan_tier.as_deref(), Some("Go"));
    assert_eq!(ok.windows.len(), 3);
    assert_eq!(ok.windows[0].remaining_percent, 55);
    assert_eq!(ok.windows[1].remaining_percent, 80);
    assert_eq!(ok.windows[2].remaining_percent, 95);

    let rl = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(rl.supported);
    assert!(rl.error.is_none());
    assert_eq!(rl.windows[0].remaining_percent, 0);
    assert_eq!(
        rl.windows[0].detail.as_deref(),
        Some("状态：已限流 (rate-limited)")
    );

    let unauth = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(unauth.supported);
    assert!(!unauth.is_forbidden);
    assert!(unauth.windows.is_empty());
    let unauth_err = unauth.error.as_deref().unwrap();
    assert!(unauth_err.contains("401"), "err: {unauth_err}");
    assert!(!unauth_err.contains(secret), "secret leaked: {unauth_err}");
    assert!(unauth_err.contains("[REDACTED]"), "err: {unauth_err}");

    let forbidden = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(forbidden.supported);
    assert!(forbidden.is_forbidden);
    assert!(forbidden.windows.is_empty());
    assert!(forbidden.error.as_deref().unwrap().contains("403"));

    let err500 = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(err500.supported);
    assert!(!err500.is_forbidden);
    assert!(err500.windows.is_empty());
    assert!(err500.error.as_deref().unwrap().contains("500"));

    let bad_json = fetch_opencode_go_vendor_quota_at(&http, &url, secret, "t".into())
        .await
        .unwrap();
    assert!(bad_json.supported);
    assert!(bad_json.windows.is_empty());
    let bad_json_err = bad_json.error.as_deref().unwrap();
    assert!(bad_json_err.contains("解析失败"), "err: {bad_json_err}");
    assert!(!bad_json_err.contains(secret), "secret leaked: {bad_json_err}");

    // Closed port -> HTTP send error handled gracefully without panic or leak
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    let net_err = fetch_opencode_go_vendor_quota_at(
        &http,
        &format!("http://{closed_addr}/zen/go/v1/usage"),
        secret,
        "t".into(),
    )
    .await
    .unwrap();
    assert!(net_err.supported);
    assert!(net_err.windows.is_empty());
    let net_msg = net_err.error.as_deref().unwrap();
    assert!(net_msg.contains("请求失败"), "err: {net_msg}");
    assert!(!net_msg.contains(secret), "secret leaked: {net_msg}");
}

#[tokio::test]
async fn fetch_profile_quota_routes_opencode_go_across_agents_and_rejects_non_go() {
    use crate::models::{ProfileSummary, SecretPayload};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let body = json!({
        "usage": {
            "rolling": { "status": "ok", "percent": 15, "resetsAt": "2026-12-03T15:00:00Z" },
            "weekly": { "status": "ok", "percent": 25, "resetsAt": "2026-12-08T00:00:00Z" },
            "monthly": { "status": "ok", "percent": 10, "resetsAt": "2027-01-01T00:00:00Z" }
        }
    })
    .to_string();

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_task = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = mock.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.to_ascii_lowercase().contains("authorization: bearer sk-go-route-test"),
                "req: {req}"
            );
            hits_task.fetch_add(1, Ordering::SeqCst);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let tmp = tempdir().unwrap();
    let (state, _) = kimi_quota_test_state(&tmp);
    let mock_url = format!("http://{addr}/zen/go/v1/usage");
    let now = "2026-12-03T10:00:00Z".to_string();

    let mk_card = |id: &str,
                   agent: AgentKind,
                   auth_kind: AuthKind,
                   base_url: Option<&str>,
                   opts: Vec<(&str, &str)>| {
        let mut provider_options = HashMap::new();
        for (k, v) in opts {
            provider_options.insert(k.to_string(), v.to_string());
        }
        let payload = SecretPayload {
            api_key: Some("sk-go-route-test".to_string()),
            base_url: base_url.map(str::to_string),
            model: Some("deepseek-v4.1-flash".to_string()),
            provider_options,
            ..Default::default()
        };
        let encrypted = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        crate::db::ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: id.to_string(),
                auth_kind,
                base_url: base_url.map(str::to_string),
                model: Some("deepseek-v4.1-flash".to_string()),
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: now.clone(),
                updated_at: now.clone(),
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
            },
            encrypted_payload: encrypted,
        }
    };

    let positive_cases = vec![
        mk_card("omp-opencode", AgentKind::Omp, AuthKind::ApiKey, Some("https://opencode.ai/zen/go"), vec![]),
        mk_card("omp-pi-id", AgentKind::Omp, AuthKind::ApiKey, None, vec![("piProviderId", "opencode-go")]),
        mk_card("oc-apikey", AgentKind::Opencode, AuthKind::ApiKey, Some("https://opencode.ai/zen/go/v1"), vec![]),
        mk_card("oc-live", AgentKind::Opencode, AuthKind::LiveSnapshot, Some("https://opencode.ai/zen/go"), vec![]),
        mk_card("pi-go", AgentKind::Pi, AuthKind::ApiKey, Some("https://opencode.ai/inference/go"), vec![]),
        mk_card("claude-go", AgentKind::Claude, AuthKind::ApiKey, Some("https://opencode.ai/zen/go"), vec![]),
        mk_card("codex-preset", AgentKind::Codex, AuthKind::ApiKey, None, vec![("presetId", "opencode-go")]),
        mk_card("grok-blank-preset", AgentKind::Grok, AuthKind::ApiKey, Some("   "), vec![("presetId", "opencode-go")]),
    ];

    for row in &positive_cases {
        let snap = fetch_profile_quota_inner(&state, row, Some(&mock_url), true)
            .await
            .unwrap();
        assert!(snap.supported, "card {} must be supported", row.summary.id);
        assert!(snap.error.is_none(), "card {} error: {:?}", row.summary.id, snap.error);
        assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].remaining_percent, 85);
        assert_eq!(snap.windows[1].remaining_percent, 75);
        assert_eq!(snap.windows[2].remaining_percent, 90);
    }
    assert_eq!(hits.load(Ordering::SeqCst), positive_cases.len());

    // Non-Go OpenCode (/zen/v1) and custom relay with presetId must return unsupported without touching network
    let non_go_api = mk_card(
        "oc-zen-v1",
        AgentKind::Opencode,
        AuthKind::ApiKey,
        Some("https://opencode.ai/zen/v1"),
        vec![("piProviderId", "opencode")],
    );
    let snap = fetch_profile_quota(&state, &non_go_api).await.unwrap();
    assert!(!snap.supported);
    assert!(snap
        .error
        .as_deref()
        .unwrap()
        .contains("该 API 供应商暂未开放公开余额查询接口"));

    let relay_with_preset = mk_card(
        "relay-with-preset",
        AgentKind::Omp,
        AuthKind::ApiKey,
        Some("https://relay.example.com/v1"),
        vec![("presetId", "opencode-go")],
    );
    let snap = fetch_profile_quota(&state, &relay_with_preset).await.unwrap();
    assert!(!snap.supported);
    assert!(snap
        .error
        .as_deref()
        .unwrap()
        .contains("该 API 供应商暂未开放公开余额查询接口"));

    let non_go_live = mk_card(
        "oc-live-zen",
        AgentKind::Opencode,
        AuthKind::LiveSnapshot,
        Some("https://opencode.ai/zen/v1"),
        vec![],
    );
    let snap = fetch_profile_quota(&state, &non_go_live).await.unwrap();
    assert!(!snap.supported);
    assert!(snap
        .error
        .as_deref()
        .unwrap()
        .contains("该平台主要使用 API Key"));

    assert_eq!(hits.load(Ordering::SeqCst), positive_cases.len());
}

// ---- I-173: OpenCode LiveSnapshot reuses a sibling Go API profile key ----

fn insert_i173_profile(
    state: &AppState,
    id: &str,
    agent: AgentKind,
    auth_kind: AuthKind,
    payload: &SecretPayload,
    tags: Vec<&str>,
    is_active_default: bool,
) -> crate::db::ProfileRow {
    use crate::models::ProfileSummary;
    let now = "2026-12-03T10:00:00Z".to_string();
    let row = crate::db::ProfileRow {
        summary: ProfileSummary {
            id: id.to_string(),
            agent,
            name: format!("{id}-name"),
            auth_kind,
            base_url: payload.base_url.clone(),
            model: None,
            credential_hint: None,
            tags: tags.into_iter().map(str::to_string).collect(),
            notes: None,
            is_active_default,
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
        },
        encrypted_payload: state.crypto.encrypt_json(payload).unwrap().into_bytes(),
    };
    state.db.insert_profile(&row).unwrap();
    row
}

#[tokio::test]
async fn opencode_live_snapshot_reuses_sibling_opencode_go_profile_quota() {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let go_key = "sk-go-linked-i173";
    let body = json!({
        "usage": {
            "rolling": { "status": "ok", "percent": 20, "resetsAt": "2026-12-03T15:00:00Z" },
            "weekly": { "status": "ok", "percent": 40, "resetsAt": "2026-12-08T00:00:00Z" },
            "monthly": { "status": "ok", "percent": 10, "resetsAt": "2027-01-01T00:00:00Z" }
        }
    })
    .to_string();
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_task = hits.clone();
    let mock_body = body.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = mock.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                req.to_ascii_lowercase().contains(&format!(
                    "authorization: bearer {}",
                    go_key.to_ascii_lowercase()
                )),
                "req: {req}"
            );
            hits_task.fetch_add(1, Ordering::SeqCst);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                mock_body.len(),
                mock_body
            );
            let _ = s.write_all(resp.as_bytes()).await;
        }
    });

    let tmp = tempdir().unwrap();
    let (state, _) = kimi_quota_test_state(&tmp);
    // `opencode 2.x` 导入的 LiveSnapshot：无 Go base_url、无 Go key。
    let live_payload = SecretPayload {
        provider_options: HashMap::from([(
            "opencodeDbSource".to_string(),
            "opencode.db".to_string(),
        )]),
        ..Default::default()
    };
    let live_row = insert_i173_profile(
        &state,
        "OpenCode-live",
        AgentKind::Opencode,
        AuthKind::LiveSnapshot,
        &live_payload,
        vec![],
        true,
    );
    let cipher_before = state
        .db
        .get_profile("OpenCode-live")
        .unwrap()
        .unwrap()
        .encrypted_payload;
    // 同保险库内的 Go API 档案（Pi 平台，自带 Go base_url + key）。
    insert_i173_profile(
        &state,
        "pi-opencode",
        AgentKind::Pi,
        AuthKind::ApiKey,
        &SecretPayload {
            api_key: Some(go_key.to_string()),
            base_url: Some("https://opencode.ai/zen/go/v1".to_string()),
            ..Default::default()
        },
        vec![],
        false,
    );

    let mock_url = format!("http://{addr}/zen/go/v1/usage");
    let snap = fetch_quota_for_profile_with_overrides(&state, &live_row, Some(&mock_url))
        .await
        .unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(snap.supported);
    assert!(snap.error.is_none(), "error: {:?}", snap.error);
    assert_eq!(snap.plan_tier.as_deref(), Some("Go"));
    assert_eq!(snap.windows.len(), 3);
    let labels: Vec<&str> = snap.windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["5 小时额度", "7 天额度", "月度额度"]);
    assert_eq!(snap.windows[0].remaining_percent, 80);
    assert_eq!(snap.windows[1].remaining_percent, 60);
    assert_eq!(snap.windows[2].remaining_percent, 90);
    assert!(snap.account_email.is_none());

    let wire = serde_json::to_string(&snap).unwrap();
    assert!(!wire.contains(go_key), "response must not leak the Go key");
    assert!(!wire.contains('@'), "response must not leak an email: {wire}");

    // 原 LiveSnapshot 卡零改写：密文逐字节一致，解密后仍无 key/base_url。
    let live_after = state.db.get_profile("OpenCode-live").unwrap().unwrap();
    assert_eq!(live_after.encrypted_payload, cipher_before);
    let decrypted: SecretPayload = state
        .crypto
        .decrypt_json(std::str::from_utf8(&live_after.encrypted_payload).unwrap())
        .unwrap();
    assert!(decrypted.api_key.is_none());
    assert!(decrypted.base_url.is_none());
}

#[tokio::test]
async fn opencode_live_snapshot_without_sibling_go_profile_reports_unsupported() {
    use std::collections::HashMap;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, _) = kimi_quota_test_state(&tmp);
    let live_payload = SecretPayload {
        provider_options: HashMap::from([(
            "opencodeDbSource".to_string(),
            "opencode.db".to_string(),
        )]),
        ..Default::default()
    };
    let live_row = insert_i173_profile(
        &state,
        "OpenCode-live-no-go",
        AgentKind::Opencode,
        AuthKind::LiveSnapshot,
        &live_payload,
        vec![],
        true,
    );
    // 非 Go 的 API 档案绝不能被误用。
    insert_i173_profile(
        &state,
        "pi-deepseek",
        AgentKind::Pi,
        AuthKind::ApiKey,
        &SecretPayload {
            api_key: Some("sk-deepseek-not-go".to_string()),
            base_url: Some("https://api.deepseek.com".to_string()),
            ..Default::default()
        },
        vec![],
        false,
    );

    let snap = fetch_quota_for_profile_with_overrides(
        &state,
        &live_row,
        Some("http://127.0.0.1:9/zen/go/v1/usage"),
    )
    .await
    .unwrap();
    assert!(!snap.supported);
    assert!(snap.windows.is_empty());
    assert!(!snap.is_forbidden);
    let err = snap.error.as_deref().unwrap();
    assert!(
        err.contains("未在面板中找到可用的 OpenCode Go API 档案"),
        "error: {err}"
    );
}

#[test]
fn find_linked_opencode_go_api_key_prefers_non_test_copy_active_preferred_agent_then_id() {
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let (state, _) = kimi_quota_test_state(&tmp);
    let payload = |key: &str| SecretPayload {
        api_key: Some(key.to_string()),
        base_url: Some("https://opencode.ai/zen/go/v1".to_string()),
        ..Default::default()
    };
    insert_i173_profile(
        &state,
        "go-00-testcopy",
        AgentKind::Opencode,
        AuthKind::ApiKey,
        &payload("key-00"),
        vec!["test-full-copy"],
        true,
    );
    insert_i173_profile(
        &state,
        "go-01-inactive-opencode",
        AgentKind::Opencode,
        AuthKind::ApiKey,
        &payload("key-01"),
        vec![],
        false,
    );
    insert_i173_profile(
        &state,
        "go-02-active-claude",
        AgentKind::Claude,
        AuthKind::ApiKey,
        &payload("key-02"),
        vec![],
        true,
    );
    insert_i173_profile(
        &state,
        "go-03-active-opencode",
        AgentKind::Opencode,
        AuthKind::ApiKey,
        &payload("key-03"),
        vec![],
        true,
    );
    insert_i173_profile(
        &state,
        "go-04-active-opencode",
        AgentKind::Opencode,
        AuthKind::ApiKey,
        &payload("key-04"),
        vec![],
        true,
    );
    // 非 ApiKey 的卡（即使带 Go key）绝不参与。
    insert_i173_profile(
        &state,
        "go-05-live-go",
        AgentKind::Opencode,
        AuthKind::LiveSnapshot,
        &payload("key-05"),
        vec![],
        true,
    );

    let (key, source_name) =
        find_linked_opencode_go_api_key(&state, "some-live-card").expect("linked Go key");
    assert_eq!(key, "key-03");
    assert_eq!(source_name, "go-03-active-opencode-name");
}

#[test]
fn live_native_cli_detection_with_fake_proc_root() {
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let proc_root = tmp.path().join("proc");
    let codex_dir = tmp.path().join("account-codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let codex_proc = proc_root.join("4242");
    fs::create_dir_all(&codex_proc).unwrap();
    fs::write(codex_proc.join("cmdline"), "/usr/local/bin/codex\u{0}").unwrap();
    fs::write(
        codex_proc.join("environ"),
        format!("CODEX_HOME={}\u{0}PATH=/usr/bin\u{0}", codex_dir.display()),
    )
    .unwrap();
    assert!(has_live_codex_cli_process(&proc_root, &codex_dir));
    assert!(should_skip_panel_oauth_refresh(
        &proc_root,
        AgentKind::Codex,
        &codex_dir
    ));
    assert!(!has_live_grok_cli_process(&proc_root, &codex_dir));

    // Same binary bound to a different home: no skip for this dir.
    let other_dir = tmp.path().join("other-codex-home");
    fs::write(
        codex_proc.join("environ"),
        format!("CODEX_HOME={}\u{0}", other_dir.display()),
    )
    .unwrap();
    assert!(!has_live_codex_cli_process(&proc_root, &codex_dir));

    // Grok twin: grok binary + GROK_HOME binding.
    let grok_dir = tmp.path().join("account-grok");
    fs::create_dir_all(&grok_dir).unwrap();
    let grok_proc = proc_root.join("4343");
    fs::create_dir_all(&grok_proc).unwrap();
    fs::write(grok_proc.join("cmdline"), "grok\u{0}").unwrap();
    fs::write(
        grok_proc.join("environ"),
        format!("GROK_HOME={}\u{0}", grok_dir.display()),
    )
    .unwrap();
    assert!(has_live_grok_cli_process(&proc_root, &grok_dir));
    assert!(!should_skip_panel_oauth_refresh(
        &proc_root,
        AgentKind::Codex,
        &grok_dir
    ));

    // Missing proc tree: safely false.
    assert!(!has_live_codex_cli_process(
        &tmp.path().join("no-such-proc"),
        &codex_dir
    ));
}

#[tokio::test]
async fn kimi_zero_copy_quota_reads_fallback_credentials_and_bound_config() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    let hit = Arc::new(AtomicBool::new(false));
    let hit_task = hit.clone();
    tokio::spawn(async move {
        let (mut stream, _) = mock.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(
            req.to_ascii_lowercase()
                .contains("authorization: bearer zc-fallback-acc"),
            "req: {req}"
        );
        hit_task.store(true, Ordering::SeqCst);
        let body = json!({
            "usages": {
                "limit_5h": {"used_ratio": 0.25, "reset_time": "2026-11-29T12:00:00Z"}
            }
        })
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let account_dir = tmp.path().join("account-kimi-fallback");
    fs::create_dir_all(&account_dir).unwrap();
    // Fallback flat credentials file (no credentials/kimi-code.json).
    fs::write(
        account_dir.join("credentials.json"),
        json!({
            "access_token": "zc-fallback-acc",
            "refresh_token": "zc-fallback-rt",
            "expires_at": Utc::now().timestamp() + 3600
        })
        .to_string(),
    )
    .unwrap();
    fs::write(account_dir.join("device_id"), "device-bound-1\n").unwrap();
    fs::write(
        account_dir.join("config.toml"),
        format!(
            "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{addr}\"\n"
        ),
    )
    .unwrap();

    let payload = SecretPayload {
        files: HashMap::new(),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    assert_eq!(
        zero_copy_kimi_device_id(&payload, &state.config.user_home).as_deref(),
        Some("device-bound-1")
    );
    row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    state.db.insert_profile(&row).unwrap();

    let snap = fetch_profile_quota(&state, &row).await.unwrap();
    assert!(hit.load(Ordering::SeqCst), "usages endpoint must be hit");
    assert!(snap.supported);
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].remaining_percent, 75);
}

#[tokio::test]
async fn kimi_zero_copy_refresh_uses_bound_device_id_and_fallback_credentials() {
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let observed = Arc::new(Mutex::new(String::new()));
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    {
        let observed = observed.clone();
        tokio::spawn(async move {
            let (mut stream, _) = mock.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            *observed.lock().unwrap() = req;
            let body = json!({
                "access_token": "fallback-acc-new",
                "refresh_token": "fallback-rt-new",
                "expires_in": 7200
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        });
    }

    let tmp = tempdir().unwrap();
    let (state, mut row) = kimi_quota_test_state(&tmp);
    let account_dir = tmp.path().join("account-kimi-refresh");
    fs::create_dir_all(&account_dir).unwrap();
    fs::write(
        account_dir.join("credentials.json"),
        json!({
            "access_token": "fallback-acc-old",
            "refresh_token": "fallback-rt-old",
            "expires_at": Utc::now().timestamp() - 10
        })
        .to_string(),
    )
    .unwrap();
    fs::write(account_dir.join("device_id"), "device-bound-123\n").unwrap();

    let mut payload = SecretPayload {
        files: HashMap::from([
            (
                KIMI_DEVICE_ID_KEY.to_string(),
                "device-stale-999\n".to_string(),
            ),
            (
                KIMI_CODE_CREDENTIALS_KEY.to_string(),
                json!({
                    "access_token": "db-acc",
                    "refresh_token": "db-rt-stale",
                    "expires_at": Utc::now().timestamp() - 9999
                })
                .to_string(),
            ),
        ]),
        extra_env: HashMap::from([(
            "PANEL_ACCOUNT_DIR".to_string(),
            account_dir.display().to_string(),
        )]),
        ..Default::default()
    };
    let cipher_before = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
    row.encrypted_payload = cipher_before.clone();
    state.db.insert_profile(&row).unwrap();

    let refreshed = ensure_fresh_kimi_at(
        &state,
        &row,
        &mut payload,
        false,
        &format!("http://{addr}/api/oauth/token"),
    )
    .await
    .unwrap();
    assert!(refreshed);

    let req = observed.lock().unwrap().clone();
    let req_lower = req.to_ascii_lowercase();
    assert!(
        req_lower.contains("x-msh-device-id: device-bound-123"),
        "bound device_id must win: {req}"
    );
    assert!(!req.contains("device-stale-999"), "stale snapshot device: {req}");
    let (_, form) = req.split_once("\r\n\r\n").expect("request body separator");
    assert!(form.contains("refresh_token=fallback-rt-old"), "form: {form}");
    assert!(!form.contains("db-rt-stale"), "form: {form}");

    let disk = fs::read_to_string(account_dir.join("credentials.json")).unwrap();
    assert!(disk.contains("fallback-rt-new"), "disk: {disk}");
    assert!(
        !account_dir.join("credentials/kimi-code.json").exists(),
        "fallback file stays the write-back target"
    );
    let db_row = state.db.get_profile(&row.summary.id).unwrap().unwrap();
    assert_eq!(db_row.encrypted_payload, cipher_before);
}

#[test]
fn sanitize_vendor_error_text_quota_redacts_multibyte_long_body() {
    let secret = ["sk-", "quota-secret-value-9988776655"].concat();
    let raw = format!(
        "Bearer {secret} api_key={secret} Cookie: session={secret} {} {secret}",
        "错误信息".repeat(120)
    );
    let sanitized = sanitize_vendor_error_text(&raw, &secret);
    assert!(!sanitized.contains(&secret), "{sanitized}");
    assert!(sanitized.chars().count() <= 240);
    assert!(!sanitized.contains('\n'));
}

#[tokio::test]
async fn kimi_coding_vendor_error_body_is_limited_and_sanitized() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let secret = "kimi-coding-secret-998877";
    let distinct = ["sk-", "distinct-token-112233"].concat();
    let distinct_for_mock = distinct.clone();
    let mock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = mock.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = mock.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await.unwrap_or(0);
        let body = format!(
            "Bearer {secret} {distinct_for_mock} {}",
            "错".repeat(400)
        );
        let resp = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    });

    let snap = fetch_kimi_coding_vendor_quota_at(
        &reqwest::Client::new(),
        &format!("http://{addr}/coding/v1/usages"),
        secret,
        "t".into(),
    )
    .await
    .unwrap();
    let err = snap.error.expect("500 snapshot error");
    assert!(!err.contains(secret), "{err}");
    assert!(!err.contains(&distinct), "{err}");
    assert!(err.chars().count() <= 290, "chars={} err={err}", err.chars().count());
}
