use super::*;


pub(super) const COPILOT_USER_URL: &str = "https://api.github.com/copilot_internal/user";


pub(super) async fn fetch_copilot_quota(
    http: &reqwest::Client,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    let mut email = None;
    let token = if let Some(raw) = payload.files.get(COPILOT_OAUTH_KEY) {
        let bytes = decode_snapshot_bytes(raw)?;
        let val: Value =
            serde_json::from_slice(&bytes).context("Copilot oauth_token.json 解析失败")?;
        email = val
            .get("email")
            .or_else(|| val.get("login"))
            .and_then(Value::as_str)
            .map(str::to_string);
        CopilotProvider::extract_token_from_oauth(&val)
    } else if let Some(raw) = payload.files.get(COPILOT_CONFIG_KEY) {
        let bytes = decode_snapshot_bytes(raw)?;
        let val: Value = serde_json::from_slice(&bytes).context("Copilot config.json 解析失败")?;
        CopilotProvider::extract_token_from_config(&val)
    } else {
        payload
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    if email.is_none() {
        email = row.summary.credential_hint.clone();
    }

    let Some(token) = token else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("配置快照".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("当前 Profile 不含 GitHub Copilot OAuth Token，无法查询配额".to_string()),
            updated_at,
        });
    };

    let resp = match http
        .get(COPILOT_USER_URL)
        .header(reqwest::header::AUTHORIZATION, format!("token {token}"))
        .header(reqwest::header::ACCEPT, "application/json")
        .header("Editor-Version", "vscode/1.99.0")
        .header("Editor-Plugin-Version", "copilot-chat/0.26.7")
        .header(reqwest::header::USER_AGENT, "GitHubCopilotChat/0.26.7")
        .header("X-Github-Api-Version", "2025-04-01")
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
                    "Copilot 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token)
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
        let safe_body = sanitize_vendor_error_text(&body, &token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!(
                "Copilot 配额查询失败 ({status}): {safe_body}"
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
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Copilot 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &token)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_copilot_quota_response(&val, email, updated_at))
}


pub fn parse_copilot_quota_response(
    val: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let plan_tier = val
        .get("copilot_plan")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let reset_at = val
        .get("quota_reset_date")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut windows = Vec::new();
    if let Some(snapshots) = val.get("quota_snapshots").and_then(Value::as_object) {
        let mappings = [
            (
                "premium_interactions",
                "premium_interactions",
                "Premium 请求",
            ),
            ("premium_models", "premium_models", "Premium 模型"),
            ("chat", "chat", "Chat 对话"),
            ("completions", "completions", "代码补全"),
        ];

        for (field, id, label) in mappings {
            let Some(entry) = snapshots.get(field).and_then(Value::as_object) else {
                continue;
            };
            let unlimited = entry
                .get("unlimited")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if unlimited {
                windows.push(QuotaWindow {
                    id: id.to_string(),
                    label: label.to_string(),
                    group: None,
                    remaining_percent: 100,
                    reset_at: reset_at.clone(),
                    detail: Some("无限额度".to_string()),
                });
                continue;
            }

            let entitlement = json_number(entry.get("entitlement"));
            let remaining = json_number(entry.get("remaining"));
            let pct_opt = json_number(entry.get("percent_remaining")).or_else(|| {
                match (remaining, entitlement) {
                    (Some(rem), Some(ent)) if ent > 0.0 => Some((rem / ent) * 100.0),
                    _ => None,
                }
            });

            let Some(pct) = pct_opt else {
                continue;
            };
            let detail = match (remaining, entitlement) {
                (Some(rem), Some(ent)) => {
                    Some(format!("{}/{}", format_units(rem), format_units(ent)))
                }
                _ => None,
            };

            windows.push(QuotaWindow {
                id: id.to_string(),
                label: label.to_string(),
                group: None,
                remaining_percent: pct.round().clamp(0.0, 100.0) as i32,
                reset_at: reset_at.clone(),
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
