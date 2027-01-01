//! Stage 213: Pay-as-you-go balance parsers (DeepSeek / Moonshot) extracted from `quota.rs`.

use crate::models::{QuotaSnapshot, QuotaWindow};
use crate::oauth::{read_response_text_limited, ERROR_RESPONSE_MAX_BYTES};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

const COMMANDCODE_BASE_URL: &str = "https://api.commandcode.ai";
const COMMANDCODE_USER_AGENT: &str = "agent-panel";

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

pub(crate) fn balance_amount_f64(v: Option<&Value>) -> Option<f64> {
    let raw = balance_amount_raw(v)?;
    let n = raw.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

pub(crate) fn currency_symbol(currency: &str) -> &'static str {
    match currency.to_ascii_uppercase().as_str() {
        "CNY" | "RMB" => "¥",
        "USD" => "$",
        _ => "",
    }
}

pub(crate) fn format_balance_amount(currency: &str, amount: f64) -> String {
    let sym = currency_symbol(currency);
    let neg = amount < 0.0;
    let abs = if neg { -amount } else { amount };
    // Avoid "-0.00" when a tiny negative rounds to zero at 2 decimals.
    let num = if abs < 0.005 { 0.0 } else { abs };
    let sign = if neg && num > 0.0 { "-" } else { "" };
    if sym.is_empty() {
        format!("{sign}{currency} {num:.2}")
    } else {
        format!("{sign}{sym}{num:.2}")
    }
}

fn format_optional_part(currency: &str, v: Option<&Value>) -> Option<String> {
    if let Some(n) = balance_amount_f64(v) {
        return Some(format_balance_amount(currency, n));
    }
    let raw = balance_amount_raw(v)?;
    let sym = currency_symbol(currency);
    if sym.is_empty() {
        Some(format!("{currency} {raw}"))
    } else {
        Some(format!("{sym}{raw}"))
    }
}

fn unreadable_balance_snapshot(msg: &str, updated_at: String) -> QuotaSnapshot {
    QuotaSnapshot {
        supported: false,
        plan_tier: None,
        account_email: None,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some(msg.to_string()),
        updated_at,
    }
}

pub fn parse_deepseek_balance_quota(val: &Value, updated_at: String) -> QuotaSnapshot {
    if val.get("error").is_some_and(Value::is_object) {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("余额接口返回错误".to_string()),
            updated_at,
        };
    }

    let Some(infos) = val
        .get("balance_infos")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return unreadable_balance_snapshot(
            "读不到余额（DeepSeek 余额响应缺少 balance_infos）",
            updated_at,
        );
    };

    let is_available = val
        .get("is_available")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut windows = Vec::new();
    for (idx, info) in infos.iter().enumerate() {
        let Some(total) = balance_amount_f64(info.get("total_balance")) else {
            continue;
        };
        let currency = info
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("CNY")
            .to_ascii_uppercase();
        let balance_text = format_balance_amount(&currency, total);
        let mut detail = format!("总 {balance_text}");
        let mut extras: Vec<String> = Vec::new();
        if let Some(top) = format_optional_part(&currency, info.get("topped_up_balance")) {
            extras.push(format!("充值 {top}"));
        }
        if let Some(grant) = format_optional_part(&currency, info.get("granted_balance")) {
            extras.push(format!("赠送 {grant}"));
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
            balance_text: Some(balance_text),
        });
    }

    if windows.is_empty() {
        return unreadable_balance_snapshot(
            "读不到余额（DeepSeek 余额响应缺少有效 total_balance）",
            updated_at,
        );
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
    if val.get("error").is_some_and(Value::is_object) {
        return QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("余额接口返回错误".to_string()),
            updated_at,
        };
    }

    let Some(data) = val.get("data").filter(|d| d.is_object()) else {
        return unreadable_balance_snapshot(
            "读不到余额（Moonshot 余额响应缺少 data 字段）",
            updated_at,
        );
    };

    let currency = data
        .get("currency")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("CNY")
        .to_ascii_uppercase();

    let available = balance_amount_f64(data.get("available_balance"))
        .or_else(|| balance_amount_f64(data.get("cash_balance")));
    let Some(available) = available else {
        return unreadable_balance_snapshot(
            "读不到余额（Moonshot 余额响应缺少有效 available_balance）",
            updated_at,
        );
    };

    let balance_text = format_balance_amount(&currency, available);
    let mut parts = vec![format!("可用 {balance_text}")];
    if let Some(cash) = format_optional_part(&currency, data.get("cash_balance")) {
        parts.push(format!("现金 {cash}"));
    }
    if let Some(voucher) = format_optional_part(&currency, data.get("voucher_balance")) {
        parts.push(format!("代金券 {voucher}"));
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
            balance_text: Some(balance_text),
        }],
        is_forbidden: false,
        error: None,
        updated_at,
    }
}


pub(crate) fn is_commandcode_base_url(raw: &str) -> bool {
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
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.commandcode.ai"))
}

/// Command Code 月额度表（美元）。
/// 出处：来自官方程序 `pi-command-code` 内置表，非接口返回。
/// 仅在去掉 `individual-` 前缀后精确匹配 goat/max/ultra；Pro 因 30/80 两版不一致故不画 30d，其余未知套餐不猜测。
pub(crate) fn commandcode_monthly_cap(plan_id: &str) -> Option<f64> {
    let lower = plan_id.trim().to_ascii_lowercase();
    let tier = lower.strip_prefix("individual-").unwrap_or(&lower);
    match tier {
        "goat" => Some(70.0),
        "max" => Some(150.0),
        "ultra" => Some(300.0),
        _ => None,
    }
}

pub(crate) fn parse_commandcode_reset_at(v: Option<&Value>) -> Option<String> {
    let v = v?;
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = s.parse::<i64>() {
            return unix_ts_to_rfc3339(n);
        }
        return Some(s.to_string());
    }
    let n = v.as_i64().or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))?;
    unix_ts_to_rfc3339(n)
}

fn unix_ts_to_rfc3339(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    // 13-digit ms (>= 1e12) or 10-digit sec (>= 1e9); smaller values ignored so 1970 is never shown.
    let dt: DateTime<Utc> = if ts >= 1_000_000_000_000 {
        DateTime::from_timestamp_millis(ts)?
    } else if ts >= 1_000_000_000 {
        DateTime::from_timestamp(ts, 0)?
    } else {
        return None;
    };
    Some(dt.to_rfc3339())
}

pub fn parse_commandcode_quota(
    credits: Option<&Value>,
    subs: Option<&Value>,
    fallback_err: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let mut windows = Vec::new();
    if let Some(wl) = credits.and_then(|c| c.get("windowLimits")).and_then(Value::as_object) {
        for (id, label, key) in [
            ("five_hour", "5 小时窗口", "fiveHour"),
            ("seven_day", "7 天窗口", "weekly"),
        ] {
            let Some(item) = wl.get(key).and_then(Value::as_object) else { continue };
            let (Some(used), Some(cap)) = (balance_amount_f64(item.get("used")), balance_amount_f64(item.get("cap"))) else {
                continue;
            };
            if cap <= 0.0 {
                continue;
            }
            let remaining_percent = ((1.0 - used / cap) * 100.0).round().clamp(0.0, 100.0) as i32;
            windows.push(QuotaWindow {
                id: id.to_string(),
                label: label.to_string(),
                group: None,
                remaining_percent,
                reset_at: parse_commandcode_reset_at(item.get("resetAt")),
                detail: None,
                balance_text: None,
            });
        }
    }

    let sub_data = subs.and_then(|s| s.get("data")).and_then(Value::as_object);
    let plan_id = sub_data
        .and_then(|d| d.get("planId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let (Some(pid), Some(monthly_credits)) = (
        plan_id.as_deref(),
        credits
            .and_then(|c| c.get("credits"))
            .and_then(|c| balance_amount_f64(c.get("monthlyCredits"))),
    ) {
        if let Some(cap) = commandcode_monthly_cap(pid) {
            let remaining_percent = ((monthly_credits / cap) * 100.0).round().clamp(0.0, 100.0) as i32;
            let reset_at = parse_commandcode_reset_at(sub_data.and_then(|d| d.get("currentPeriodEnd")));
            windows.push(QuotaWindow {
                id: "monthly".to_string(),
                label: "30 天额度".to_string(),
                group: None,
                remaining_percent,
                reset_at,
                detail: None,
                balance_text: None,
            });
        }
    }

    if windows.is_empty() {
        let reason = fallback_err.unwrap_or_else(|| "Command Code 接口未返回有效额度字段".to_string());
        return unreadable_balance_snapshot(&format!("读不到额度（{reason}）"), updated_at);
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: plan_id,
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}

async fn fetch_cc_json(http: &reqwest::Client, url: &str, api_key: &str) -> std::result::Result<Value, String> {
    let resp = http
        .get(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("User-Agent", COMMANDCODE_USER_AGENT)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| {
            tracing::warn!(vendor = "commandcode", reason = "connect", "quota query failed");
            "连不上".to_string()
        })?;
    let status = resp.status();
    let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
        .await
        .map_err(|_| {
            tracing::warn!(vendor = "commandcode", reason = "connect", "quota query failed");
            "连不上".to_string()
        })?;
    if !status.is_success() {
        tracing::warn!(vendor = "commandcode", status = status.as_u16(), "quota query failed");
        return Err(format!("HTTP {}", status.as_u16()));
    }
    serde_json::from_str::<Value>(&body).map_err(|_| {
        tracing::warn!(vendor = "commandcode", reason = "parse", "quota query failed");
        "返回看不懂".to_string()
    })
}

pub(crate) async fn fetch_commandcode_vendor_quota(
    http: &reqwest::Client,
    api_key: &str,
    base_override: Option<&str>,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let raw_base = base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(COMMANDCODE_BASE_URL)
        .trim_end_matches('/');
    let base = raw_base
        .strip_suffix("/v1/billing/credits")
        .unwrap_or(raw_base);
    let credits_url = format!("{base}/v1/billing/credits");
    let subs_url = format!("{base}/v1/billing/subscriptions");
    let (credits_res, subs_res) = tokio::join!(
        fetch_cc_json(http, &credits_url, api_key),
        fetch_cc_json(http, &subs_url, api_key),
    );
    let fallback_err = credits_res.as_ref().err().or_else(|| subs_res.as_ref().err()).cloned();
    Ok(parse_commandcode_quota(
        credits_res.ok().as_ref(),
        subs_res.ok().as_ref(),
        fallback_err,
        updated_at,
    ))
}

/// Stage 213 (I-666): Kimi singular top-level `usage` (`{limit, remaining, resetTime}`).
/// 周期未知，标签固定为「当前额度」加重置时间，不标成 5h 或 7d。
pub(crate) fn parse_kimi_singular_usage_window(
    obj: &serde_json::Map<String, Value>,
) -> Option<QuotaWindow> {
    let usage = obj.get("usage").and_then(Value::as_object)?;
    let limit = balance_amount_f64(usage.get("limit"))?;
    if limit <= 0.0 {
        return None;
    }
    let remaining = balance_amount_f64(usage.get("remaining"))
        .or_else(|| balance_amount_f64(usage.get("used")).map(|u| (limit - u).max(0.0)))?;
    let remaining_percent = ((remaining / limit) * 100.0).round().clamp(0.0, 100.0) as i32;
    let reset_at = usage
        .get("resetTime")
        .or_else(|| usage.get("reset_time"))
        .or_else(|| usage.get("resetAt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(QuotaWindow {
        id: "kimi_current".to_string(),
        label: "当前额度".to_string(),
        group: None,
        remaining_percent,
        reset_at,
        detail: None,
        balance_text: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepseek_single_and_dual_currency_format_balance_text() {
        let val = json!({
            "is_available": true,
            "balance_infos": [
                { "currency": "CNY", "total_balance": "10.00", "topped_up_balance": "8.00", "granted_balance": "2.00" },
                { "currency": "USD", "total_balance": 5.6, "granted_balance": "5.6" }
            ]
        });
        let snap = parse_deepseek_balance_quota(&val, "2026-12-29T00:00:00Z".to_string());
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].balance_text.as_deref(), Some("¥10.00"));
        assert_eq!(snap.windows[0].remaining_percent, 100);
        assert_eq!(snap.windows[1].balance_text.as_deref(), Some("$5.60"));
        assert_eq!(snap.windows[1].remaining_percent, 100);
        let wire = serde_json::to_value(&snap.windows[0]).unwrap();
        assert_eq!(wire["balanceText"], "¥10.00");
    }

    #[test]
    fn deepseek_unknown_currency_and_zero_balance() {
        let val = json!({
            "is_available": false,
            "balance_infos": [
                { "currency": "EUR", "total_balance": "10.5" },
                { "currency": "CNY", "total_balance": "0.00" }
            ]
        });
        let snap = parse_deepseek_balance_quota(&val, "2026-12-29T00:00:00Z".to_string());
        assert_eq!(snap.windows[0].balance_text.as_deref(), Some("EUR 10.50"));
        assert_eq!(snap.windows[1].balance_text.as_deref(), Some("¥0.00"));
        assert_eq!(snap.windows[1].remaining_percent, 0);
    }

    #[test]
    fn deepseek_missing_or_unparseable_balance_is_unreadable_not_zero() {
        let missing = json!({
            "is_available": true,
            "balance_infos": [{ "currency": "CNY" }]
        });
        let s1 = parse_deepseek_balance_quota(&missing, "2026-12-29T00:00:00Z".to_string());
        assert!(!s1.supported);
        assert!(s1.windows.is_empty());
        assert!(s1.error.as_deref().unwrap_or("").contains("读不到"));

        let bad = json!({
            "is_available": true,
            "balance_infos": [{ "currency": "CNY", "total_balance": "not-a-number" }]
        });
        let s2 = parse_deepseek_balance_quota(&bad, "2026-12-29T00:00:00Z".to_string());
        assert!(!s2.supported);
        assert!(s2.windows.is_empty());
        assert!(s2.error.as_deref().unwrap_or("").contains("读不到"));
    }

    #[test]
    fn moonshot_balance_text_zero_and_unreadable() {
        let ok = json!({
            "data": { "available_balance": 10.0, "cash_balance": "10.00", "voucher_balance": "0.00", "currency": "CNY" }
        });
        let s_ok = parse_moonshot_balance_quota(&ok, "2026-12-29T00:00:00Z".to_string());
        assert_eq!(s_ok.windows[0].balance_text.as_deref(), Some("¥10.00"));
        assert_eq!(s_ok.windows[0].remaining_percent, 100);

        let zero = json!({
            "data": { "available_balance": "0.00", "currency": "USD" }
        });
        let s_zero = parse_moonshot_balance_quota(&zero, "2026-12-29T00:00:00Z".to_string());
        assert_eq!(s_zero.windows[0].balance_text.as_deref(), Some("$0.00"));
        assert_eq!(s_zero.windows[0].remaining_percent, 0);

        let bad = json!({ "data": { "available_balance": "N/A", "currency": "CNY" } });
        let s_bad = parse_moonshot_balance_quota(&bad, "2026-12-29T00:00:00Z".to_string());
        assert!(!s_bad.supported);
        assert!(s_bad.windows.is_empty());
        assert!(s_bad.error.as_deref().unwrap_or("").contains("读不到"));
    }

    #[test]
    fn commandcode_host_and_parse_edge_cases() {
        assert!(is_commandcode_base_url("https://api.commandcode.ai/v1"));
        assert!(!is_commandcode_base_url("https://relay.example.com/api.commandcode.ai"));
        assert_eq!(commandcode_monthly_cap("individual-goat"), Some(70.0));
        assert_eq!(commandcode_monthly_cap("individual-max"), Some(150.0));
        assert_eq!(commandcode_monthly_cap("individual-ultra"), Some(300.0));
        assert_eq!(commandcode_monthly_cap("individual-pro"), None);
        assert_eq!(commandcode_monthly_cap("unknown-tier"), None);

        let credits = json!({
            "credits": { "monthlyCredits": 35.0 },
            "windowLimits": {
                "fiveHour": { "used": 120.0, "cap": 100.0, "resetAt": 0 },
                "weekly": { "used": 25.0, "cap": 100.0, "resetAt": 1798500000000_i64 }
            }
        });
        let subs = json!({ "data": { "planId": "individual-goat", "currentPeriodEnd": "2027-01-01T00:00:00.000Z" } });
        let snap = parse_commandcode_quota(Some(&credits), Some(&subs), None, "2026-12-29T00:00:00Z".into());
        assert!(snap.supported);
        assert_eq!(snap.windows.len(), 3);
        assert_eq!(snap.windows[0].remaining_percent, 0); // used > cap clamps to 0
        assert!(snap.windows[0].reset_at.is_none()); // resetAt=0 never 1970
        assert!(snap.windows[1].reset_at.as_deref().unwrap().starts_with("2026-"));
        assert_eq!(snap.windows[2].id, "monthly");
        assert_eq!(snap.windows[2].remaining_percent, 50);

        // cap=0 skipped, sec-level resetAt recognized, unknown/pro plan skips 30d
        let c2 = json!({
            "credits": { "monthlyCredits": 10.0 },
            "windowLimits": {
                "fiveHour": { "used": 5.0, "cap": 0.0, "resetAt": 0 },
                "weekly": { "used": 20.0, "cap": 100.0, "resetAt": 1798500000_i64 }
            }
        });
        let s2 = json!({ "data": { "planId": "individual-pro", "currentPeriodEnd": "2027-01-01T00:00:00.000Z" } });
        let snap2 = parse_commandcode_quota(Some(&c2), Some(&s2), None, "2026-12-29T00:00:00Z".into());
        assert_eq!(snap2.windows.len(), 1);
        assert_eq!(snap2.windows[0].id, "seven_day");
        assert!(snap2.windows[0].reset_at.as_deref().unwrap().starts_with("2026-"));
    }

    #[test]
    fn kimi_singular_usage_and_plural_precedence() {
        let singular = json!({ "usage": { "limit": "25.00", "remaining": "10.00", "resetTime": "2026-12-30T00:00:00.000Z" } });
        let s1 = crate::vendor_query::parse_kimi_code_usage_quota(&singular, None, "2026-12-29T00:00:00Z".into());
        assert_eq!(s1.windows.len(), 1);
        assert_eq!(s1.windows[0].id, "kimi_current");
        assert_eq!(s1.windows[0].label, "当前额度");
        assert_eq!(s1.windows[0].remaining_percent, 40);

        let zero_lim = json!({ "usage": { "limit": "0", "remaining": "5", "resetTime": "2026-12-30T00:00:00.000Z" } });
        let s2 = crate::vendor_query::parse_kimi_code_usage_quota(&zero_lim, None, "2026-12-29T00:00:00Z".into());
        assert!(s2.windows.is_empty());

        let both = json!({
            "usages": { "limit_5h": { "used_ratio": 0.2, "reset_time": "2026-12-30T00:00:00.000Z" } },
            "usage": { "limit": "25.00", "remaining": "5.00", "resetTime": "2026-12-30T00:00:00.000Z" }
        });
        let s3 = crate::vendor_query::parse_kimi_code_usage_quota(&both, None, "2026-12-29T00:00:00Z".into());
        assert_eq!(s3.windows.len(), 1);
        assert_eq!(s3.windows[0].id, "kimi_5h");
    }

    #[tokio::test]
    async fn commandcode_fetch_loopback_partial_401_500_non_json_and_no_key_leak() {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;
        let dummy_key = "user_test_dummy_secret_key_999";
        let app = Router::new()
            .route("/ok/v1/billing/credits", get(|| async { r#"{"windowLimits":{"fiveHour":{"used":25,"cap":100,"resetAt":0}}}"# }))
            .route("/ok/v1/billing/subscriptions", get(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }))
            .route("/fail401/v1/billing/credits", get(|| async { (axum::http::StatusCode::UNAUTHORIZED, "bad key user_test_dummy_secret_key_999") }))
            .route("/fail401/v1/billing/subscriptions", get(|| async { (axum::http::StatusCode::UNAUTHORIZED, "unauthorized") }))
            .route("/badjson/v1/billing/credits", get(|| async { "<html>oops</html>" }))
            .route("/badjson/v1/billing/subscriptions", get(|| async { "not-json" }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let http = reqwest::Client::new();

        // Partial success: credits ok, subscriptions 500 -> still renders 5h window
        let partial = fetch_commandcode_vendor_quota(&http, dummy_key, Some(&format!("http://{addr}/ok")), "2026-12-29T00:00:00Z".into()).await.unwrap();
        assert!(partial.supported);
        assert_eq!(partial.windows.len(), 1);
        assert_eq!(partial.windows[0].remaining_percent, 75);

        // 401 -> unreadable, never 0%, never leaks dummy_key
        let err401 = fetch_commandcode_vendor_quota(&http, dummy_key, Some(&format!("http://{addr}/fail401")), "2026-12-29T00:00:00Z".into()).await.unwrap();
        assert!(!err401.supported);
        assert!(err401.windows.is_empty());
        let msg401 = err401.error.as_deref().unwrap_or("");
        assert!(msg401.contains("读不到"));
        assert!(!msg401.contains(dummy_key));

        // Non-JSON -> unreadable, never 0%
        let badjson = fetch_commandcode_vendor_quota(&http, dummy_key, Some(&format!("http://{addr}/badjson")), "2026-12-29T00:00:00Z".into()).await.unwrap();
        assert!(!badjson.supported);
        assert!(badjson.windows.is_empty());
        assert!(badjson.error.as_deref().unwrap_or("").contains("读不到"));
        srv.abort();
    }
}
