use super::*;

pub(super) const GROK_USER_URL: &str = "https://cli-chat-proxy.grok.com/v1/user?include=subscription";

pub(super) const GROK_BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";


pub(super) fn sync_grok_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let auth_path = if is_isolated_dir {
        source_dir.join("auth.json")
    } else {
        source_dir.join(".grok").join("auth.json")
    };
    if !auth_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&auth_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let live_access = GrokProvider::extract_access_token(&live_val);
    let live_refresh = GrokProvider::extract_refresh_token(&live_val);
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }
    let live_exp = GrokProvider::find_auth_entry(&live_val)
        .and_then(|e| e.get("expires_at"))
        .and_then(parse_rfc3339_or_ms_ts)
        .or_else(|| live_access.as_deref().and_then(jwt_exp_ms));

    if let Some(saved_raw) = payload.files.get(GROK_AUTH_KEY) {
        if let Ok(saved_bytes) = decode_snapshot_bytes(saved_raw) {
            if let Ok(saved_val) = serde_json::from_slice::<Value>(&saved_bytes) {
                let saved_access = GrokProvider::extract_access_token(&saved_val);
                let saved_refresh = GrokProvider::extract_refresh_token(&saved_val);
                if saved_refresh.is_some() && live_refresh.is_none() {
                    return Ok((false, None));
                }
                if saved_access == live_access && saved_refresh == live_refresh {
                    return Ok((false, None));
                }
                let saved_exp = GrokProvider::find_auth_entry(&saved_val)
                    .and_then(|e| e.get("expires_at"))
                    .and_then(parse_rfc3339_or_ms_ts)
                    .or_else(|| saved_access.as_deref().and_then(jwt_exp_ms));
                match (saved_exp, live_exp) {
                    (Some(s), Some(l)) if l <= s => return Ok((false, None)),
                    (Some(_), None) => return Ok((false, None)),
                    _ => {}
                }
            }
        }
    }

    let pretty = serde_json::to_string_pretty(&live_val)?;
    let hint = GrokProvider::extract_hint_from_auth(pretty.as_bytes());
    payload.files.insert(GROK_AUTH_KEY.to_string(), pretty);
    Ok((true, hint))
}


/// 把 Grok refresh 结果写回 auth.json（嵌套 auth.x.ai 注册表项或平铺对象）。
pub(super) fn grok_apply_refresh(
    val: &mut Value,
    new_access: &str,
    new_refresh: &str,
    new_expires_at: Option<String>,
) {
    let target_obj = if let Some(root_obj) = val.as_object_mut() {
        let registry_key = root_obj.keys().find(|k| k.contains("auth.x.ai")).cloned();
        if let Some(rk) = registry_key {
            root_obj.get_mut(&rk).and_then(Value::as_object_mut)
        } else {
            Some(root_obj)
        }
    } else {
        None
    };

    if let Some(entry) = target_obj {
        if entry.contains_key("key") {
            entry.insert("key".to_string(), Value::String(new_access.to_string()));
        }
        if entry.contains_key("access_token") || !entry.contains_key("key") {
            entry.insert("access_token".to_string(), Value::String(new_access.to_string()));
        }
        entry.insert("refresh_token".to_string(), Value::String(new_refresh.to_string()));
        if let Some(exp_s) = new_expires_at {
            entry.insert("expires_at".to_string(), Value::String(exp_s));
        }
    }
}


pub(super) async fn ensure_fresh_grok(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，刷新仅原子回写盘上文件，
    // 轮换 RT 不进 SQLite。
    if let Some(target_dir) =
        zero_copy_target_dir(AgentKind::Grok, payload, &state.config.user_home)
    {
        // A live native Grok CLI using this directory owns refresh-token
        // rotation; panel custody would race it into a revocation.
        if panel_refresh_skip_for_live_native(
            Path::new("/proc"),
            AgentKind::Grok,
            &target_dir,
            force_refresh,
        )? {
            return Ok(false);
        }
        let Some(mut val) = zero_copy_live_json(AgentKind::Grok, payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let refresh_token = GrokProvider::extract_refresh_token(&val);
        let access_token = GrokProvider::extract_access_token(&val);
        let entry_expires_at = GrokProvider::find_auth_entry(&val)
            .and_then(|e| e.get("expires_at"))
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let needs_refresh = if force_refresh || access_token.is_none() {
            true
        } else if let Some(exp_dt) = entry_expires_at {
            exp_dt <= Utc::now() + ChronoDuration::minutes(5)
        } else if let Some(ref at) = access_token {
            match inspect_jwt(at).and_then(|(exp, _)| exp) {
                Some(exp) => {
                    let exp_secs = if exp > 10_000_000_000 {
                        exp / 1000
                    } else {
                        exp
                    };
                    exp_secs <= Utc::now().timestamp() + 300
                }
                None => false,
            }
        } else {
            false
        };
        if !needs_refresh {
            return Ok(false);
        }
        let Some(rt) = refresh_token else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let refreshed = state.oauth.refresh_grok_token(&rt).await?;
        let new_access = refreshed
            .get("access_token")
            .and_then(Value::as_str)
            .context("Grok 刷新响应缺少 access_token")?
            .to_string();
        let new_refresh = refreshed
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(rt);
        let new_expires_at = refreshed
            .get("expires_in")
            .and_then(Value::as_i64)
            .filter(|s| *s > 0)
            .map(|secs| (Utc::now() + ChronoDuration::seconds(secs)).to_rfc3339());
        grok_apply_refresh(&mut val, &new_access, &new_refresh, new_expires_at);
        let updated_json = serde_json::to_string_pretty(&val)?;
        if let Some(path) = zero_copy_live_file(AgentKind::Grok, payload, &state.config.user_home)
        {
            crate::backup::atomic_write_file(&path, updated_json.as_bytes(), true)?;
        }
        return Ok(true);
    }

    // Legacy snapshot card: for the active default, harvest any native
    // CLI rotation from the host file before judging refresh, and skip
    // panel custody entirely while a live native CLI owns the host dir.
    if row.summary.is_active_default {
        let host_dir = state.config.user_home.join(".grok");
        let live_owned = should_skip_panel_oauth_refresh(
            Path::new("/proc"),
            AgentKind::Grok,
            &host_dir,
        );
        let (changed, hint) =
            sync_grok_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            persist_synced_payload(state, row, payload, hint)?;
        }
        if live_owned {
            if force_refresh {
                bail!("{}", live_native_cli_skip_message(AgentKind::Grok, &host_dir));
            }
            return Ok(false);
        }
    }

    let Some(auth_raw) = payload.files.get(GROK_AUTH_KEY).cloned() else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let bytes = decode_snapshot_bytes(&auth_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Grok auth.json 解析失败")?;

    let refresh_token = GrokProvider::extract_refresh_token(&val);
    let access_token = GrokProvider::extract_access_token(&val);
    let entry_expires_at = GrokProvider::find_auth_entry(&val)
        .and_then(|e| e.get("expires_at"))
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc));

    let needs_refresh = if force_refresh || access_token.is_none() {
        true
    } else if let Some(exp_dt) = entry_expires_at {
        exp_dt <= Utc::now() + ChronoDuration::minutes(5)
    } else if let Some(ref at) = access_token {
        match inspect_jwt(at).and_then(|(exp, _)| exp) {
            Some(exp) => {
                let exp_secs = if exp > 10_000_000_000 {
                    exp / 1000
                } else {
                    exp
                };
                exp_secs <= Utc::now().timestamp() + 300
            }
            None => false,
        }
    } else {
        false
    };

    if !needs_refresh {
        return Ok(false);
    }

    let Some(rt) = refresh_token else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let refreshed = state.oauth.refresh_grok_token(&rt).await?;
    let new_access = refreshed
        .get("access_token")
        .and_then(Value::as_str)
        .context("Grok 刷新响应缺少 access_token")?
        .to_string();
    let new_refresh = refreshed
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or(rt);
    let new_expires_at = refreshed
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|s| *s > 0)
        .map(|secs| (Utc::now() + ChronoDuration::seconds(secs)).to_rfc3339());

    grok_apply_refresh(&mut val, &new_access, &new_refresh, new_expires_at);

    let updated_json = serde_json::to_string_pretty(&val)?;
    let hint = GrokProvider::extract_hint_from_auth(updated_json.as_bytes());
    payload
        .files
        .insert(GROK_AUTH_KEY.to_string(), updated_json);

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;

    // After-refresh harvest: a native rotation newer than the panel
    // result wins the vault record back from the host file.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_grok_live_oauth(payload, &state.config.user_home, false)?;
        if changed_after {
            persist_synced_payload(state, row, payload, hint_after)?;
        }
    }

    Ok(true)
}


pub(super) async fn fetch_grok_quota(
    http: &reqwest::Client,
    user_home: &Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    if row.summary.auth_kind == AuthKind::ApiKey {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 Grok 订阅配额".to_string()),
            updated_at,
        });
    }

    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，零依赖 SQLite 陈旧副本。
    let disk_bytes = zero_copy_live_file(AgentKind::Grok, payload, user_home)
        .and_then(|path| std::fs::read(path).ok())
        .filter(|bytes| !bytes.is_empty());
    let bytes: Vec<u8> = match disk_bytes {
        Some(bytes) => bytes,
        None => {
            let Some(auth_raw) = payload.files.get(GROK_AUTH_KEY) else {
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("API 预设".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some("当前 Profile 不含 Grok OAuth auth.json，无法查询配额".to_string()),
                    updated_at,
                });
            };
            decode_snapshot_bytes(auth_raw)?
        }
    };

    let val: Value = serde_json::from_slice(&bytes).context("Grok auth.json 解析失败")?;
    let email = GrokProvider::find_auth_entry(&val)
        .and_then(|e| e.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| row.summary.credential_hint.clone());

    let Some(access_token) = GrokProvider::extract_access_token(&val) else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API 预设".to_string()),
            account_email: email,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some(
                "当前 Profile 不含 Grok OAuth access_token（API Key 模式不支持远程配额查询）"
                    .to_string(),
            ),
            updated_at,
        });
    };

    let billing_resp = http
        .get(GROK_BILLING_URL)
        .bearer_auth(&access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await;

    let user_resp = http
        .get(GROK_USER_URL)
        .bearer_auth(&access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await;

    let mut billing_json: Option<Value> = None;
    let mut user_json: Option<Value> = None;
    let mut first_err: Option<(bool, String)> = None;

    match billing_resp {
        Ok(r) if r.status().is_success() => {
            let text = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            billing_json = serde_json::from_str(&text).ok();
        }
        Ok(r) => {
            let st = r.status();
            let body = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            let safe_body = sanitize_vendor_error_text(&body, &access_token);
            first_err = Some((
                st.as_u16() == 403,
                format!("Grok 配额查询失败 ({st}): {safe_body}"),
            ));
        }
        Err(e) => {
            first_err = Some((
                false,
                format!(
                    "Grok 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                ),
            ));
        }
    }

    match user_resp {
        Ok(r) if r.status().is_success() => {
            let text = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            user_json = serde_json::from_str(&text).ok();
        }
        Ok(r) if first_err.is_none() => {
            let st = r.status();
            let body = read_response_text_limited(r, ERROR_RESPONSE_MAX_BYTES)
                .await
                .unwrap_or_default();
            let safe_body = sanitize_vendor_error_text(&body, &access_token);
            first_err = Some((
                st.as_u16() == 403,
                format!("Grok 用户信息查询失败 ({st}): {safe_body}"),
            ));
        }
        Err(e) if first_err.is_none() => {
            first_err = Some((
                false,
                format!(
                    "Grok 用户信息请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                ),
            ));
        }
        _ => {}
    }

    if billing_json.is_none() && user_json.is_none() {
        let (is_forbidden, err_msg) =
            first_err.unwrap_or_else(|| (false, "Grok 配额查询失败".to_string()));
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden,
            error: Some(err_msg),
            updated_at,
        });
    }

    Ok(parse_grok_quota_response(
        user_json.as_ref(),
        billing_json.as_ref(),
        email,
        updated_at,
    ))
}


pub(super) fn extract_credit_bag_usage_pct(bag: &Value) -> Option<(f64, Option<String>)> {
    let obj = bag.as_object()?;
    let total = json_number(
        obj.get("total")
            .or_else(|| obj.get("limit"))
            .or_else(|| obj.get("cap"))
            .or_else(|| obj.get("allocation"))
            .or_else(|| obj.get("amount")),
    );
    let used = json_number(
        obj.get("used")
            .or_else(|| obj.get("spent"))
            .or_else(|| obj.get("consumed"))
            .or_else(|| obj.get("usage")),
    );
    let remaining = json_number(
        obj.get("remaining")
            .or_else(|| obj.get("balance"))
            .or_else(|| obj.get("left")),
    );

    if let (Some(rem), Some(tot)) = (remaining, total) {
        if tot > 0.0 {
            let used_pct = ((tot - rem).max(0.0) / tot * 100.0).clamp(0.0, 100.0);
            let detail = Some(format!("{}/{}", format_units(rem), format_units(tot)));
            return Some((used_pct, detail));
        }
    }
    if let (Some(u), Some(tot)) = (used, total) {
        if tot > 0.0 {
            let used_pct = (u.max(0.0) / tot * 100.0).clamp(0.0, 100.0);
            let rem = (tot - u).max(0.0);
            let detail = Some(format!("{}/{}", format_units(rem), format_units(tot)));
            return Some((used_pct, detail));
        }
    }
    None
}


pub fn parse_grok_quota_response(
    user_json: Option<&Value>,
    billing_json: Option<&Value>,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let user_obj = user_json.and_then(|v| v.get("user").filter(|u| u.is_object()).or(Some(v)));

    let account_email = user_obj
        .and_then(|u| u.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(email);

    let config = billing_json.and_then(|b| b.get("config").filter(|c| c.is_object()).or(Some(b)));

    let plan_tier = user_obj
        .and_then(|u| {
            u.pointer("/subscription/subscriptionTier")
                .or_else(|| u.pointer("/subscription/subscription_tier"))
                .or_else(|| u.pointer("/subscription/tier"))
                .or_else(|| u.get("subscriptionTier"))
                .or_else(|| u.get("subscription_tier"))
                .or_else(|| u.get("tier"))
        })
        .or_else(|| {
            config.and_then(|c| {
                c.get("subscriptionTier")
                    .or_else(|| c.get("subscription_tier"))
                    .or_else(|| c.get("tier"))
            })
        })
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let reset_at = config
        .and_then(|c| {
            c.pointer("/currentPeriod/end")
                .or_else(|| c.pointer("/current_period/end"))
                .or_else(|| c.get("billingPeriodEnd"))
                .or_else(|| c.get("billing_period_end"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut windows = Vec::new();

    if let Some(cfg) = config {
        let explicit_pct = json_number(
            cfg.get("creditUsagePercent")
                .or_else(|| cfg.get("credit_usage_percent")),
        );

        let bag_match = [
            "sharedPool",
            "weeklyCredits",
            "subscriptionCredits",
            "includedCredits",
            "credits",
        ]
        .iter()
        .find_map(|k| cfg.get(*k).and_then(extract_credit_bag_usage_pct));

        let legacy_match = match (
            json_number(cfg.get("used")),
            json_number(cfg.get("monthlyLimit")),
        ) {
            (Some(used), Some(limit)) if limit > 0.0 => Some((
                (used.max(0.0) / limit * 100.0).clamp(0.0, 100.0),
                Some(format!(
                    "{}/{}",
                    format_units((limit - used).max(0.0)),
                    format_units(limit)
                )),
            )),
            _ => None,
        };

        if let Some((used_pct, detail)) = explicit_pct
            .map(|p| {
                (
                    p.clamp(0.0, 100.0),
                    bag_match.as_ref().and_then(|b| b.1.clone()),
                )
            })
            .or(bag_match)
            .or(legacy_match)
        {
            windows.push(QuotaWindow {
                id: "grok_credits".to_string(),
                label: "订阅配额".to_string(),
                group: None,
                remaining_percent: (100.0 - used_pct).round().clamp(0.0, 100.0) as i32,
                reset_at: reset_at.clone(),
                detail,
            });
        }

        if let Some(products) = cfg
            .get("productUsage")
            .or_else(|| cfg.get("product_usage"))
            .and_then(Value::as_array)
        {
            for item in products {
                let Some(name) = item
                    .get("product")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if let Some(used_pct) =
                    json_number(item.get("usagePercent").or_else(|| item.get("usedPercent")))
                {
                    windows.push(QuotaWindow {
                        id: format!("grok_{name}"),
                        label: name.to_string(),
                        group: Some("products".to_string()),
                        remaining_percent: (100.0 - used_pct).round().clamp(0.0, 100.0) as i32,
                        reset_at: reset_at.clone(),
                        detail: None,
                    });
                }
            }
        }
    }

    QuotaSnapshot {
        supported: true,
        plan_tier,
        account_email,
        windows,
        is_forbidden: false,
        error: None,
        updated_at,
    }
}
