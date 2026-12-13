use super::*;

pub(super) const ZCODE_BILLING_URL: &str =
    "https://zcode.z.ai/api/v1/zcode-plan/billing/balance?app_version=4.0.0";


pub(super) async fn fetch_zcode_quota(
    http: &reqwest::Client,
    user_home: &std::path::Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let secret_bytes = ZcodeProvider::decode_secret_from_payload(payload).or_else(|| {
        std::fs::read(
            user_home
                .join(".zcode")
                .join("v2")
                .join("credential-secret"),
        )
        .ok()
    });

    let mut decrypted_val: Option<Value> = None;
    let mut email: Option<String> = row
        .summary
        .credential_hint
        .clone()
        .filter(|h| !h.contains("加密凭据快照"));

    if let Some(creds_raw) = payload.files.get(ZCODE_CREDENTIALS_KEY) {
        let bytes = decode_snapshot_bytes(creds_raw)?;
        let raw_val: Value =
            serde_json::from_slice(&bytes).context("ZCode credentials.json 解析失败")?;
        if let Some(hint) = ZcodeProvider::extract_hint_from_credentials_with_secret(
            &bytes,
            secret_bytes.as_deref(),
        )
        .filter(|h| !h.contains("加密凭据快照"))
        {
            email = Some(hint);
        }
        decrypted_val = Some(ZcodeProvider::decrypt_credentials_value(
            &raw_val,
            secret_bytes.as_deref(),
        ));
    }

    // 1. Prefer BigModel / Z.AI Coding Plan quota endpoint (/api/monitor/usage/quota/limit)
    //    using decrypted OAuth access token or configured BigModel/Z.AI API key.
    let coding_plan_auth: Option<(String, String, bool)> = decrypted_val
        .as_ref()
        .and_then(ZcodeProvider::extract_oauth_access_token)
        .map(|(provider, tok)| (provider, tok, true))
        .or_else(|| {
            payload
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|k| {
                    let provider = if payload
                        .base_url
                        .as_deref()
                        .is_some_and(|u| u.contains("api.z.ai"))
                    {
                        "zai".to_string()
                    } else {
                        "bigmodel".to_string()
                    };
                    (provider, k.to_string(), false)
                })
        });

    let mut coding_plan_err: Option<String> = None;
    if let Some((provider, token, use_bearer)) = coding_plan_auth {
        let url = if provider == "zai" {
            ZAI_QUOTA_URL
        } else {
            BIGMODEL_QUOTA_URL
        };
        let token_for_error = token.clone();
        let auth_hdr = if use_bearer {
            format!("Bearer {token}")
        } else {
            token
        };
        match http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, auth_hdr)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                let response_text =
                    read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
                        .await
                        .unwrap_or_default();
                if let Ok(quota_json) = serde_json::from_str::<Value>(&response_text) {
                    let snap = parse_bigmodel_coding_plan_quota(
                        &quota_json,
                        &provider,
                        email.clone(),
                        updated_at.clone(),
                    );
                    if snap.error.is_none()
                        && (!snap.windows.is_empty() || snap.plan_tier.is_some())
                    {
                        return Ok(snap);
                    }
                    coding_plan_err = snap.error;
                }
            }
            Ok(resp) => {
                let st = resp.status();
                let body = read_response_text_limited(resp, ERROR_RESPONSE_MAX_BYTES)
                    .await
                    .unwrap_or_default();
                let safe_body = sanitize_vendor_error_text(&body, &token_for_error);
                coding_plan_err =
                    Some(format!("Coding Plan 配额查询失败 ({st}): {safe_body}"));
            }
            Err(e) => {
                coding_plan_err = Some(format!(
                    "Coding Plan 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token_for_error)
                ));
            }
        }
    }

    // 2. Fall back to ZCode Start Plan billing/balance (requires X-Device-Mid header).
    let Some(val) = decrypted_val else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: coding_plan_err.or_else(|| {
                Some(
                    "当前 Profile 不含 ZCode OAuth 凭据（v2/credentials.json），无法查询远程配额"
                        .to_string(),
                )
            }),
            updated_at,
        });
    };

    let Some(jwt) = ZcodeProvider::extract_plaintext_jwt(&val) else {
        if ZcodeProvider::has_encrypted_credentials(&val) {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: Some("ZCode 加密快照".to_string()),
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some("本机 ZCode 快照为加密格式且未找到对应 v2/credential-secret 密钥，无法解密查询远程配额".to_string()),
                updated_at,
            });
        }
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: coding_plan_err.or_else(|| {
                Some("ZCode 凭据缺少有效 OAuth Token / JWT，无法查询远程配额".to_string())
            }),
            updated_at,
        });
    };

    let device_mid = ZcodeProvider::extract_device_mid(payload, Some(user_home));
    let resp = match http
        .get(ZCODE_BILLING_URL)
        .bearer_auth(&jwt)
        .header("X-Device-Mid", device_mid)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "ZCode 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &jwt)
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
        let safe_body = sanitize_vendor_error_text(&body, &jwt);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("ZCode 配额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let balance_json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "ZCode 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &jwt)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_zcode_quota_response(&balance_json, email, updated_at))
}


pub fn parse_zcode_quota_response(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    if let Some(code) = val.get("code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = val
                .get("msg")
                .or_else(|| val.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("ZCode 配额接口返回错误");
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
    }

    let data = val.get("data").unwrap_or(val);
    let mut windows = Vec::new();
    let mut plan_tier: Option<String> = None;

    if let Some(usage) = data.get("total_usage").filter(|v| v.is_object()) {
        plan_tier = data
            .get("level")
            .and_then(Value::as_str)
            .map(format_plan_tier);
        if let (Some(limit), Some(remaining)) = (
            json_number(usage.get("limit")),
            json_number(usage.get("remaining")),
        ) {
            let pct = if limit > 0.0 {
                (remaining / limit * 100.0).round().clamp(0.0, 100.0) as i32
            } else {
                0
            };
            let reset_at = json_number(data.get("next_refresh_at"))
                .map(|ts| ts as i64)
                .filter(|ts| *ts > 0)
                .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339()));
            windows.push(QuotaWindow {
                id: "zcode_team".to_string(),
                label: "团队配额".to_string(),
                group: None,
                remaining_percent: pct,
                reset_at,
                detail: Some(format!(
                    "{}/{}",
                    format_units(remaining),
                    format_units(limit)
                )),
            });
        }
    } else {
        if let Some(plans) = data.get("plans").and_then(Value::as_array) {
            plan_tier = plans
                .iter()
                .find(|p| p.get("status").and_then(Value::as_str) == Some("active"))
                .or_else(|| plans.first())
                .and_then(|p| p.get("name").or_else(|| p.get("plan_id")))
                .and_then(Value::as_str)
                .map(format_plan_tier);
        }

        if let Some(balances) = data.get("balances").and_then(Value::as_array) {
            for (idx, item) in balances.iter().enumerate() {
                let total = json_number(item.get("total_units")).unwrap_or(0.0);
                let remaining = json_number(
                    item.get("remaining_units")
                        .or_else(|| item.get("available_units")),
                )
                .unwrap_or_else(|| {
                    let used = json_number(item.get("used_units")).unwrap_or(0.0);
                    (total - used).max(0.0)
                });
                if total <= 0.0 && remaining <= 0.0 {
                    continue;
                }
                let pct = if total > 0.0 {
                    (remaining / total * 100.0).round().clamp(0.0, 100.0) as i32
                } else {
                    0
                };
                let label = item
                    .get("show_name")
                    .or_else(|| item.get("entitlement_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("ZCode 额度")
                    .to_string();
                let id = item
                    .get("entitlement_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("zcode_balance_{idx}"));
                let reset_at =
                    json_number(item.get("period_end").or_else(|| item.get("expires_at")))
                        .map(|ts| ts as i64)
                        .filter(|ts| *ts > 0)
                        .and_then(|ts| {
                            DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
                        });
                windows.push(QuotaWindow {
                    id,
                    label,
                    group: None,
                    remaining_percent: pct,
                    reset_at,
                    detail: Some(format!(
                        "{}/{}",
                        format_units(remaining),
                        format_units(total)
                    )),
                });
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier: plan_tier.filter(|s| !s.is_empty()),
        account_email: email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}
