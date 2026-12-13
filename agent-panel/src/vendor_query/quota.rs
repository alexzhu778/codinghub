use crate::models::{QuotaSnapshot, QuotaWindow};
use crate::oauth::{
    read_response_text_limited, sanitize_vendor_error_text_with_secrets, ERROR_RESPONSE_MAX_BYTES,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

pub(crate) const BIGMODEL_QUOTA_URL: &str = "https://bigmodel.cn/api/monitor/usage/quota/limit";

pub(crate) const ZAI_QUOTA_URL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";

pub(crate) const BIGMODEL_OPEN_QUOTA_URL: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit";

pub(crate) const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";

pub(crate) const MOONSHOT_CN_BALANCE_URL: &str = "https://api.moonshot.cn/v1/users/me/balance";

pub(crate) const MOONSHOT_AI_BALANCE_URL: &str = "https://api.moonshot.ai/v1/users/me/balance";

/// Kimi Coding Plan API-key usages endpoints (I-069): plain API keys hit these
/// with `Bearer <api_key>`; the response shape matches the OAuth `/usages` wire.
pub(crate) const KIMI_CODING_CN_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";

pub(crate) const KIMI_CODING_GLOBAL_USAGE_URL: &str = "https://api.kimi.ai/coding/v1/usages";

/// OpenCode Go coding subscription usage endpoint (`https://opencode.ai/docs/go.md`).
pub(crate) const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";


/// Third-party API-key vendors with a public balance / coding-plan quota endpoint,
/// classified from the profile base_url. Vendors absent from this list (Volcano Ark,
/// pay-as-you-go OpenCode Zen, private relays, empty URLs) have no supported quota endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiVendorQuotaTarget {
    BigmodelCn,
    ZaiGlobal,
    DeepSeek,
    MoonshotCn,
    MoonshotAi,
    KimiCodingCn,
    KimiCodingGlobal,
    OpenCodeGo,
}


impl ApiVendorQuotaTarget {
    pub fn quota_url(self) -> &'static str {
        match self {
            // Legacy profiles may point at bigmodel.cn (BIGMODEL_QUOTA_URL host); both
            // hosts serve the same coding-plan quota endpoint and classify identically.
            ApiVendorQuotaTarget::BigmodelCn => BIGMODEL_OPEN_QUOTA_URL,
            ApiVendorQuotaTarget::ZaiGlobal => ZAI_QUOTA_URL,
            ApiVendorQuotaTarget::DeepSeek => DEEPSEEK_BALANCE_URL,
            ApiVendorQuotaTarget::MoonshotCn => MOONSHOT_CN_BALANCE_URL,
            ApiVendorQuotaTarget::MoonshotAi => MOONSHOT_AI_BALANCE_URL,
            ApiVendorQuotaTarget::KimiCodingCn => KIMI_CODING_CN_USAGE_URL,
            ApiVendorQuotaTarget::KimiCodingGlobal => KIMI_CODING_GLOBAL_USAGE_URL,
            ApiVendorQuotaTarget::OpenCodeGo => OPENCODE_GO_USAGE_URL,
        }
    }
}


/// Classify OpenCode Go subscription endpoints (`https://opencode.ai/zen/go`,
/// `/zen/go/v1`, `/inference/go`, `/inference/go/v1`) on `opencode.ai` or
/// `*.opencode.ai` using strict host + segment-boundary path checks so
/// pay-as-you-go `/zen`, `/zen/v1`, `/inference`, `/zen/goofy`,
/// `/inference/google`, and foreign/relay hosts never match.
pub(crate) fn is_opencode_go_base_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let Ok(parsed) = url::Url::parse(&candidate) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    let is_opencode_host = host_lower == "opencode.ai"
        || (host_lower.ends_with(".opencode.ai") && !host_lower.starts_with('.'));
    if !is_opencode_host {
        return false;
    }
    let path_lower = parsed.path().to_ascii_lowercase();
    let norm_path = path_lower.trim_end_matches('/');
    norm_path == "/zen/go"
        || norm_path.starts_with("/zen/go/")
        || norm_path == "/inference/go"
        || norm_path.starts_with("/inference/go/")
}


/// Pure routing classifier: map a provider base_url to its vendor quota target.
pub fn classify_api_vendor_quota_target(base_url: Option<&str>) -> Option<ApiVendorQuotaTarget> {
    let url = base_url?.trim();
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("bigmodel.cn") {
        Some(ApiVendorQuotaTarget::BigmodelCn)
    } else if lower.contains("api.z.ai") {
        Some(ApiVendorQuotaTarget::ZaiGlobal)
    } else if lower.contains("api.deepseek.com") {
        Some(ApiVendorQuotaTarget::DeepSeek)
    } else if lower.contains("api.moonshot.cn") {
        Some(ApiVendorQuotaTarget::MoonshotCn)
    } else if lower.contains("api.moonshot.ai") {
        Some(ApiVendorQuotaTarget::MoonshotAi)
    } else if lower.contains("api.kimi.com/coding") {
        // Kimi Coding Plan API-key hosts: Claude/Codex/Pi all point at
        // api.kimi.{com,ai}/coding[/...]; the `contains` match covers /coding,
        // /coding/ and /coding/v1 alike. Bare api.kimi.com hosts without the
        // /coding prefix are not API-key quota targets.
        Some(ApiVendorQuotaTarget::KimiCodingCn)
    } else if lower.contains("api.kimi.ai/coding") {
        Some(ApiVendorQuotaTarget::KimiCodingGlobal)
    } else if is_opencode_go_base_url(url) {
        Some(ApiVendorQuotaTarget::OpenCodeGo)
    } else {
        None
    }
}


/// Pure routing fallback for Pi-native cards: map the platform-written
/// `provider_options["piProviderId"]` to its vendor quota target when the
/// profile carries no classifiable base_url. Unknown ids must not classify.
pub fn classify_pi_provider_quota_target(provider_id: Option<&str>) -> Option<ApiVendorQuotaTarget> {
    match provider_id?.trim().to_ascii_lowercase().as_str() {
        "kimi-coding" => Some(ApiVendorQuotaTarget::KimiCodingCn),
        "zai-coding-cn" => Some(ApiVendorQuotaTarget::BigmodelCn),
        "zai" => Some(ApiVendorQuotaTarget::ZaiGlobal),
        "deepseek" => Some(ApiVendorQuotaTarget::DeepSeek),
        // C676 #4: empty-base_url Pi cards route quota purely by
        // provider_id — `opencode` is the pay-as-you-go aggregate sharing
        // the OpenCode Go quota endpoint family, moonshotai* are the
        // Moonshot balance endpoints.
        "opencode-go" | "opencode" => Some(ApiVendorQuotaTarget::OpenCodeGo),
        "moonshotai-cn" => Some(ApiVendorQuotaTarget::MoonshotCn),
        "moonshotai" => Some(ApiVendorQuotaTarget::MoonshotAi),
        _ => None,
    }
}


pub(crate) async fn fetch_bigmodel_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let provider = if target == ApiVendorQuotaTarget::ZaiGlobal {
        "zai"
    } else {
        "bigmodel"
    };
    let url = target.quota_url();

    // GLM Coding Plan quota endpoint accepts the raw api key; some deployments expect
    // the Bearer scheme, so retry exactly once with it on 401/403.
    let mut resp = match http
        .get(url)
        .header(reqwest::header::AUTHORIZATION, api_key.to_string())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };
    if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || resp.status() == reqwest::StatusCode::FORBIDDEN
    {
        resp = match http
            .get(url)
            .bearer_auth(api_key)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return Ok(QuotaSnapshot {
                    supported: true,
                    plan_tier: None,
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                    updated_at,
                });
            }
        };
    }

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Coding Plan 配额查询失败 ({status}): {safe_body}"
            )),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Coding Plan 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_bigmodel_coding_plan_quota(
        &val, provider, None, updated_at,
    ))
}


pub(crate) async fn fetch_deepseek_vendor_quota(
    http: &reqwest::Client,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(DEEPSEEK_BALANCE_URL)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "DeepSeek 余额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("DeepSeek 余额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "DeepSeek 余额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_deepseek_balance_quota(&val, updated_at))
}


pub(crate) async fn fetch_moonshot_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(target.quota_url())
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Moonshot 余额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Moonshot 余额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Moonshot 余额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_moonshot_balance_quota(&val, updated_at))
}


/// Kimi Coding Plan API-key quota (I-069): the endpoint accepts the plain
/// coding-plan api_key as `Bearer <api_key>` and returns the same wire shape
/// as the OAuth `/usages` payload, so parsing reuses
/// `parse_kimi_code_usage_quota` with no account email.
pub(crate) async fn fetch_kimi_coding_vendor_quota(
    http: &reqwest::Client,
    target: ApiVendorQuotaTarget,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_kimi_coding_vendor_quota_at(http, target.quota_url(), api_key, updated_at).await
}


/// Loopback-injectable variant: same request contract against an explicit URL
/// so tests can point it at a local mock without any real network traffic.
pub(crate) async fn fetch_kimi_coding_vendor_quota_at(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi Coding 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .unwrap_or_default();
    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&body, api_key);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Kimi Coding 配额查询失败 ({status}): {safe_body}"
            )),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi Coding 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), api_key)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_kimi_code_usage_quota(&val, None, updated_at))
}


pub(crate) fn sanitize_vendor_error_text(raw: &str, api_key: &str) -> String {
    sanitize_vendor_error_text_with_secrets(raw, &[api_key])
}


/// OpenCode Go coding subscription usage (`https://opencode.ai/docs/go.md`):
/// `GET https://opencode.ai/zen/go/v1/usage` with `Authorization: Bearer <key>`.
pub(crate) async fn fetch_opencode_go_vendor_quota(
    http: &reqwest::Client,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    fetch_opencode_go_vendor_quota_at(http, OPENCODE_GO_USAGE_URL, api_key, updated_at).await
}


/// Loopback-injectable variant: same request contract against an explicit URL
/// so tests can exercise the full request/parse/error/redaction lifecycle offline.
pub(crate) async fn fetch_opencode_go_vendor_quota_at(
    http: &reqwest::Client,
    url: &str,
    api_key: &str,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let resp = match http
        .get(url)
        .bearer_auth(api_key)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额请求失败: {safe_err}")),
                updated_at,
            });
        }
    };

    let status = resp.status();
    let raw_body = match read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES).await {
        Ok(t) => t,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额响应读取失败: {safe_err}")),
                updated_at,
            });
        }
    };

    if !status.is_success() {
        let safe_body = sanitize_vendor_error_text(&raw_body, api_key);
        let error = if status == reqwest::StatusCode::UNAUTHORIZED {
            if safe_body.is_empty() {
                "OpenCode Go API Key 无效或已过期 (401)".to_string()
            } else {
                format!("OpenCode Go API Key 无效或已过期 (401): {safe_body}")
            }
        } else if safe_body.is_empty() {
            format!("OpenCode Go 配额查询失败 ({status})")
        } else {
            format!("OpenCode Go 配额查询失败 ({status}): {safe_body}")
        };
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(error),
            updated_at,
        });
    }

    let val: Value = match serde_json::from_str(&raw_body) {
        Ok(v) => v,
        Err(e) => {
            let safe_err = sanitize_vendor_error_text(&e.to_string(), api_key);
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: None,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!("OpenCode Go 配额响应解析失败: {safe_err}")),
                updated_at,
            });
        }
    };

    Ok(parse_opencode_go_usage_quota(&val, updated_at))
}


/// Parse the OpenCode Go `GET /zen/go/v1/usage` payload:
/// `{ "usage": { "rolling": { "status", "percent", "resetsAt" }, "weekly": ..., "monthly": ... } }`.
/// `percent` represents percentage consumed (0..=100), so `remaining_percent = 100 - percent`.
pub fn parse_opencode_go_usage_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    let Some(obj) = val.as_object() else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应不是 JSON 对象".to_string()),
            updated_at,
        };
    };

    let Some(usage) = obj.get("usage").and_then(Value::as_object) else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应缺少有效用量字段".to_string()),
            updated_at,
        };
    };

    let mut windows = Vec::new();
    for (key, id, label) in [
        ("rolling", "opencode_go_rolling", "5 小时额度"),
        ("weekly", "opencode_go_weekly", "7 天额度"),
        ("monthly", "opencode_go_monthly", "月度额度"),
    ] {
        let Some(entry) = usage.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used_pct) = kimi_ratio_value(entry.get("percent")) else {
            continue;
        };
        let remaining_percent = (100.0 - used_pct).round().clamp(0.0, 100.0) as i32;
        let reset_at = entry
            .get("resetsAt")
            .or_else(|| entry.get("resetAt"))
            .or_else(|| entry.get("reset_at"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let detail = entry
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| match s.to_ascii_lowercase().as_str() {
                "ok" => "状态：正常 (ok)".to_string(),
                "rate-limited" => "状态：已限流 (rate-limited)".to_string(),
                _ => format!("状态：{s}"),
            });

        windows.push(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent,
            reset_at,
            detail,
        });
    }

    if windows.is_empty() {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("OpenCode Go 配额响应缺少有效用量字段".to_string()),
            updated_at,
        };
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("Go".to_string()),
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}


/// Mirror of the official Kimi CLI `parseQuotaEntry` numeric coercion: a
/// finite JSON number or a numeric string.
pub(crate) fn kimi_ratio_value(raw: Option<&Value>) -> Option<f64> {
    let val = raw?;
    match val {
        Value::Number(n) => n.as_f64().filter(|x| x.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}


/// Mirror of the official `intValue`: finite JSON number or numeric string,
/// truncated toward zero.
pub(crate) fn kimi_int_value(raw: Option<&Value>) -> Option<i64> {
    kimi_ratio_value(raw).map(|n| n.trunc() as i64)
}


/// Official `fixedPointToCents`: wallet amounts are fixed-point micro-cents
/// (cents * 1e6); positive sub-cent balances round up to 1 cent.
pub(crate) fn kimi_fixed_point_to_cents(value: i64) -> i64 {
    let cents = value as f64 / 1_000_000.0;
    if cents > 0.0 && cents < 1.0 {
        1
    } else {
        cents.round() as i64
    }
}


pub(crate) fn kimi_format_money(cents: i64, currency: &str) -> String {
    format!("{currency} {:.2}", cents as f64 / 100.0)
}


/// Parse the official Kimi Code `GET {base_url}/usages` payload (wire shape
/// confirmed from the kimi CLI 2.8.1 sources): `usages.{limit_5h, limit_7d,
/// limit_month_total, limit_month_code}` entries (`{used_ratio, reset_time}`),
/// the `boosterWallet` booster-package balance, and an optional
/// `user.membership.level`. When no `usages` entry parses, a legacy top-level
/// `limits[]` array is consulted as a fallback. The endpoint carries no
/// membership info by default, so `plan_tier` stays `None` unless
/// `user.membership.level` is present — never invented.
pub fn parse_kimi_code_usage_quota(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let Some(obj) = val.as_object() else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Kimi usages 响应不是 JSON 对象".to_string()),
            updated_at,
        };
    };
    let plan_tier = obj
        .get("user")
        .and_then(|u| u.get("membership"))
        .and_then(|m| m.get("level"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let entry_window = |id: &str, label: &str, raw: Option<&Value>| -> Option<QuotaWindow> {
        let raw = raw?.as_object()?;
        let used = kimi_ratio_value(raw.get("used_ratio")).or_else(|| kimi_ratio_value(raw.get("usedRatio")))?;
        let remaining = ((1.0 - used) * 100.0).round().clamp(0.0, 100.0) as i32;
        let reset_at = raw
            .get("reset_time")
            .or_else(|| raw.get("resetAt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Some(QuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            group: None,
            remaining_percent: remaining,
            reset_at,
            detail: None,
        })
    };

    let mut windows = Vec::new();
    let mut parsed_usage_count = 0usize;
    if let Some(usages) = obj.get("usages").and_then(Value::as_object) {
        for (id, label, key) in [
            ("kimi_5h", "5 小时额度", "limit_5h"),
            ("kimi_7d", "7 天额度", "limit_7d"),
            ("kimi_month_total", "月度总额度", "limit_month_total"),
            ("kimi_month_code", "月度 Code 额度", "limit_month_code"),
        ] {
            if let Some(window) = entry_window(id, label, usages.get(key)) {
                windows.push(window);
                parsed_usage_count += 1;
            }
        }
    }

    // Fallback: legacy top-level limits[] when the usages map yields nothing.
    if parsed_usage_count == 0 {
        if let Some(limits) = obj.get("limits").and_then(Value::as_array) {
            for (idx, item) in limits.iter().enumerate() {
                let Some(entry) = item.as_object() else {
                    continue;
                };
                let used = kimi_ratio_value(entry.get("used_ratio"))
                    .or_else(|| kimi_ratio_value(entry.get("usedRatio")))
                    .or_else(|| kimi_ratio_value(entry.get("remaining")))
                    .or_else(|| kimi_ratio_value(entry.get("remainingFraction")));
                let Some(used) = used else {
                    continue;
                };
                let id = entry
                    .get("window")
                    .or_else(|| entry.get("type"))
                    .or_else(|| entry.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!("kimi_{s}"))
                    .unwrap_or_else(|| format!("kimi_limit_{}", idx + 1));
                let label = entry
                    .get("label")
                    .or_else(|| entry.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Kimi 额度 #{}", idx + 1));
                let remaining = ((1.0 - used) * 100.0).round().clamp(0.0, 100.0) as i32;
                let reset_at = entry
                    .get("reset_time")
                    .or_else(|| entry.get("resetAt"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                windows.push(QuotaWindow {
                    id,
                    label,
                    group: None,
                    remaining_percent: remaining,
                    reset_at,
                    detail: None,
                });
            }
        }
    }

    // Booster wallet (加油包): mirrors the official parseBoosterWallet — only
    // BOOSTER-type balances with a positive amount become a window.
    if let Some(wallet) = obj.get("boosterWallet").and_then(Value::as_object) {
        let balance = wallet.get("balance").and_then(Value::as_object).filter(|b| {
            b.get("type").and_then(Value::as_str) == Some("BOOSTER")
        });
        if let Some(balance) = balance {
            let amount_raw = kimi_int_value(balance.get("amount")).filter(|v| *v > 0);
            if let Some(amount_raw) = amount_raw {
                let total_cents = kimi_fixed_point_to_cents(amount_raw);
                let balance_cents = kimi_int_value(balance.get("amountLeft"))
                    .map(kimi_fixed_point_to_cents)
                    .unwrap_or(0);
                let currency = wallet
                    .get("monthlyChargeLimit")
                    .and_then(|m| m.get("currency"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        wallet
                            .get("monthlyUsed")
                            .and_then(|m| m.get("currency"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or("USD");
                let mut detail = format!(
                    "剩余 {} / {}",
                    kimi_format_money(balance_cents, currency),
                    kimi_format_money(total_cents, currency)
                );
                if wallet.get("monthlyChargeLimitEnabled").and_then(Value::as_bool) == Some(true)
                {
                    let limit_cents = kimi_int_value(
                        wallet
                            .get("monthlyChargeLimit")
                            .and_then(|m| m.get("priceInCents")),
                    )
                    .unwrap_or(0);
                    let used_cents = kimi_int_value(
                        wallet.get("monthlyUsed").and_then(|m| m.get("priceInCents")),
                    )
                    .unwrap_or(0);
                    detail.push_str(&format!(
                        " · 月充值上限已启用 {}（已用 {}）",
                        kimi_format_money(limit_cents, currency),
                        kimi_format_money(used_cents, currency)
                    ));
                }
                let remaining_percent = if total_cents > 0 {
                    ((balance_cents as f64 / total_cents as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as i32
                } else {
                    0
                };
                windows.push(QuotaWindow {
                    id: "kimi_booster".to_string(),
                    label: "加油包余额".to_string(),
                    group: None,
                    remaining_percent,
                    reset_at: None,
                    detail: Some(detail),
                });
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}


/// 阶段 040 S1：五家套餐等级统一归一化（Codex/Claude/BigModel/Z.AI/ZCode，
/// Copilot/Grok 同函数共用）。先 `trim()`（空返空），循环剥厂商/内部前缀
/// （忽略大小写），剩余部分小写归一后按契约 S1-① 表映射规范短名；未命中
/// 显式映射表的其余非空值走 `title_case` 兑底（C018 规则 1）。
pub(crate) fn format_plan_tier(raw: &str) -> String {
    const STRIP_PREFIXES: [&str; 11] = [
        "google one ai ",
        "google ai ",
        "bigmodel ",
        "z.ai ",
        "zai ",
        "zcode ",
        "coding plan ",
        "default_claude_",
        "claude_",
        "chatgpt_",
        "level_",
    ];
    let mut rest = raw.trim().to_string();
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(prefix) = STRIP_PREFIXES.iter().find(|p| lower.starts_with(**p)) else {
            break;
        };
        rest = rest[prefix.len()..].trim().to_string();
    }
    if rest.is_empty() {
        return String::new();
    }
    let lower = rest.to_ascii_lowercase();
    match lower.as_str() {
        "free" => "Free".to_string(),
        "go" => "Go".to_string(),
        "lite" => "Lite".to_string(),
        "plus" => "Plus".to_string(),
        "pro" => "Pro".to_string(),
        "pro100" | "pro_100" | "pro-100" | "pro 100" => "Pro 100".to_string(),
        "pro200" | "pro_200" | "pro-200" | "pro 200" => "Pro 200".to_string(),
        "pro500" | "pro_500" | "pro-500" | "pro 500" => "Pro 500".to_string(),
        "max" => "Max".to_string(),
        "max_5x" | "max-5x" | "max5x" | "max 5x" => "Max 5x".to_string(),
        "max_20x" | "max-20x" | "max20x" | "max 20x" => "Max 20x".to_string(),
        "ultra" => "Ultra".to_string(),
        "team" => "Team".to_string(),
        "business" => "Business".to_string(),
        "enterprise" => "Enterprise".to_string(),
        "edu" => "Edu".to_string(),
        other if other.starts_with("ultra ") => {
            // `ultra ` 开头：尾缀保留大写容量单位（ultra 10tb → Ultra 10TB）。
            let suffix = rest["ultra ".len()..].trim().to_ascii_uppercase();
            format!("Ultra {suffix}")
        }
        _ => title_case(&rest),
    }
}


/// C018 规则 1 的 Title Case 兑底（与前端 `normalizePlanTierLabel` 一致）：
/// `_` 转空格并折叠空白；仅当单词为全小写或全大写时转首字母大写
/// （`individual` → Individual、`ALLEGRETTO` → Allegretto），混合大小写词
/// （`SuperGrok`）原样保留不降格。
pub(crate) fn title_case(raw: &str) -> String {
    raw.replace('_', " ")
        .split_whitespace()
        .map(|word| {
            match (
                word.chars().any(char::is_uppercase),
                word.chars().any(char::is_lowercase),
            ) {
                // 混合大小写：保留原词。
                (true, true) => word.to_string(),
                // 全大写：首字母大写、其余转小写。
                (true, false) => {
                    let lower = word.to_ascii_lowercase();
                    let mut chars = lower.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => String::new(),
                    }
                }
                // 全小写（含无字母词）：仅首字符转大写。
                (false, _) => {
                    let mut chars = word.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => String::new(),
                    }
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}


pub(crate) fn json_number(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        Some(Value::Object(obj)) => obj.get("val").and_then(|v| json_number(Some(v))),
        _ => None,
    }
}


pub(crate) fn format_units(v: f64) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{}", v.round() as i64)
    } else {
        format!("{v:.1}")
    }
}


pub fn parse_bigmodel_coding_plan_quota(
    val: &Value,
    provider: &str,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let ok = val
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| val.get("code").and_then(Value::as_i64) == Some(200));
    if !ok {
        let msg = val
            .get("msg")
            .or_else(|| val.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("BigModel Coding Plan 配额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let data = val.get("data").unwrap_or(val);
    let provider_label = if provider.eq_ignore_ascii_case("zai") {
        "Z.AI"
    } else {
        "BigModel"
    };
    // 阶段 040 S1：level 直接过统一归一化，不再拼 `BigModel `/`Z.AI ` 前缀
    // （provider_label 仅保留给额度窗口的 group 标签）。
    let plan_tier = data
        .get("level")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for (idx, item) in limits.iter().enumerate() {
            let limit_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            let unit = item.get("unit").and_then(Value::as_i64).unwrap_or(0);
            let number = item.get("number").and_then(Value::as_i64).unwrap_or(0);
            let used_pct = json_number(item.get("percentage"));
            let usage = json_number(item.get("usage"));
            let remaining = json_number(item.get("remaining"));

            let rem_pct = if let Some(u) = used_pct {
                (100.0 - u).round().clamp(0.0, 100.0) as i32
            } else if let (Some(rem), Some(tot)) = (remaining, usage) {
                if tot > 0.0 {
                    (rem / tot * 100.0).round().clamp(0.0, 100.0) as i32
                } else {
                    0
                }
            } else {
                continue;
            };

            let (id, label) = match (limit_type, unit, number) {
                ("TIME_LIMIT", 5, _) => (
                    "zcode_mcp_monthly".to_string(),
                    "MCP / 工具月额度".to_string(),
                ),
                (_, 3, n) if n > 0 => (format!("zcode_{n}h"), format!("{n} 小时额度")),
                (_, 6, 1) => ("zcode_weekly".to_string(), "每周额度".to_string()),
                (_, 6, n) if n > 0 => (format!("zcode_{n}w"), format!("{n} 周额度")),
                (_, 5, 1) => ("zcode_monthly".to_string(), "每月额度".to_string()),
                (_, 5, n) if n > 0 => (format!("zcode_{n}m"), format!("{n} 月额度")),
                _ => (
                    format!("zcode_limit_{idx}"),
                    format!("Coding Plan 额度 #{}", idx + 1),
                ),
            };

            let reset_at = json_number(item.get("nextResetTime"))
                .map(|ms| ms as i64)
                .filter(|ms| *ms > 0)
                .and_then(|ms| {
                    DateTime::<Utc>::from_timestamp_millis(ms).map(|dt| dt.to_rfc3339())
                });

            let detail = match (remaining, usage) {
                (Some(rem), Some(tot)) if tot > 0.0 => {
                    Some(format!("{}/{}", format_units(rem), format_units(tot)))
                }
                _ => None,
            };

            windows.push(QuotaWindow {
                id,
                label,
                group: Some(provider_label.to_string()),
                remaining_percent: rem_pct,
                reset_at,
                detail,
            });
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}


pub(crate) fn balance_amount_raw(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}


pub(crate) fn currency_symbol(currency: &str) -> &'static str {
    match currency.to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => "¥",
        "USD" => "$",
        _ => "",
    }
}


pub fn parse_deepseek_balance_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    if let Some(err) = val.get("error").filter(|e| e.is_object()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("DeepSeek 余额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let Some(infos) = val
        .get("balance_infos")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("DeepSeek 余额响应缺少 balance_infos".to_string()),
            updated_at,
        };
    };

    let is_available = val
        .get("is_available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut windows = Vec::new();
    for (idx, info) in infos.iter().enumerate() {
        let currency = info
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("CNY")
            .to_ascii_uppercase();
        let sym = currency_symbol(&currency);
        let fmt_amount = |raw: &str| {
            if sym.is_empty() {
                format!("{currency} {raw}")
            } else {
                format!("{sym}{raw}")
            }
        };

        let total_raw =
            balance_amount_raw(info.get("total_balance")).unwrap_or_else(|| "0.00".to_string());
        let total = total_raw.parse::<f64>().unwrap_or(0.0);
        let mut detail = format!("总 {}", fmt_amount(&total_raw));
        let mut extras: Vec<String> = Vec::new();
        if let Some(top) = balance_amount_raw(info.get("topped_up_balance")) {
            extras.push(format!("充值 {}", fmt_amount(&top)));
        }
        if let Some(grant) = balance_amount_raw(info.get("granted_balance")) {
            extras.push(format!("赠送 {}", fmt_amount(&grant)));
        }
        if !extras.is_empty() {
            detail = format!("{detail}（{}）", extras.join(" + "));
        }

        windows.push(QuotaWindow {
            id: if idx == 0 {
                "deepseek_balance".to_string()
            } else {
                format!("deepseek_balance_{currency}")
            },
            label: format!("余额 ({currency})"),
            group: None,
            remaining_percent: if is_available && total > 0.0 { 100 } else { 0 },
            reset_at: None,
            detail: Some(detail),
        });
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("DeepSeek 余额".to_string()),
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}


pub fn parse_moonshot_balance_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    if let Some(err) = val.get("error").filter(|e| e.is_object()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Moonshot 余额接口返回错误");
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(msg.to_string()),
            updated_at,
        };
    }

    let Some(data) = val.get("data").filter(|d| d.is_object()) else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Moonshot 余额响应缺少 data 字段".to_string()),
            updated_at,
        };
    };

    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CNY")
        .to_ascii_uppercase();
    let sym = currency_symbol(&currency);
    let fmt_amount = |raw: &str| {
        if sym.is_empty() {
            format!("{currency} {raw}")
        } else {
            format!("{sym}{raw}")
        }
    };

    let available_raw = balance_amount_raw(data.get("available_balance"))
        .or_else(|| balance_amount_raw(data.get("cash_balance")));
    let Some(available_raw) = available_raw else {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("Moonshot 余额响应缺少 available_balance".to_string()),
            updated_at,
        };
    };
    let available = available_raw.parse::<f64>().unwrap_or(0.0);

    let mut parts = vec![format!("可用 {}", fmt_amount(&available_raw))];
    if let Some(cash) = balance_amount_raw(data.get("cash_balance")) {
        parts.push(format!("现金 {}", fmt_amount(&cash)));
    }
    if let Some(voucher) = balance_amount_raw(data.get("voucher_balance")) {
        parts.push(format!("代金券 {}", fmt_amount(&voucher)));
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: Some("Moonshot 余额".to_string()),
        account_email: None,
        windows: vec![QuotaWindow {
            id: "moonshot_balance".to_string(),
            label: format!("余额 ({currency})"),
            group: None,
            remaining_percent: if available > 0.0 { 100 } else { 0 },
            reset_at: None,
            detail: Some(parts.join(" · ")),
        }],
        is_forbidden: false,
        error: None,
        updated_at,
    }
}
