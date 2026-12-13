use super::*;


// D-015 方案 A1：Antigravity 远程配额探测（Google 内部接口 + 伪造 UA）连同其
// token 刷新/回写链路已整体移除；D1（T307）起 `fetch_profile_quota` 在入口把
// Antigravity 短路到官方 `agy usage --json` CLI 查询（`agy_usage`），依然绝不
// 触碰 OAuth 刷新链路。

pub(super) const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";


pub(super) fn sync_codex_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let auth_path = if is_isolated_dir {
        source_dir.join("auth.json")
    } else {
        source_dir.join(".codex").join("auth.json")
    };
    if !auth_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&auth_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let Some(live_tokens) = live_val.get("tokens").and_then(Value::as_object) else {
        return Ok((false, None));
    };
    let live_access = live_tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    let live_refresh = live_tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }
    let live_ts = live_val
        .get("last_refresh")
        .and_then(parse_rfc3339_or_ms_ts)
        .into_iter()
        .chain(live_access.and_then(jwt_exp_ms))
        .max();

    let saved_val = payload
        .files
        .get(CODEX_AUTH_KEY)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());

    let codex_val_identity = |val: &Value| -> (Option<String>, Option<String>) {
        let id_tok = val
            .pointer("/tokens/id_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let acc_tok = val
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (jwt_email, jwt_acct) = extract_codex_identity(id_tok, acc_tok);
        let email = jwt_email.or_else(|| {
            val.pointer("/account/email")
                .or_else(|| val.get("primaryEmail"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let acct_id = jwt_acct.or_else(|| {
            val.pointer("/tokens/account_id")
                .or_else(|| val.get("account_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        (email, acct_id)
    };

    if let Some(ref saved) = saved_val {
        let (saved_email, saved_acct_id) = codex_val_identity(saved);
        let (live_email, live_acct_id) = codex_val_identity(&live_val);
        if let (Some(a), Some(b)) = (saved_email, live_email) {
            if !a.eq_ignore_ascii_case(&b) {
                return Ok((false, None));
            }
        }
        if let (Some(a), Some(b)) = (saved_acct_id, live_acct_id) {
            if a != b {
                return Ok((false, None));
            }
        }
        if let Some(saved_tokens) = saved.get("tokens").and_then(Value::as_object) {
            let saved_access = saved_tokens.get("access_token").and_then(Value::as_str);
            let saved_refresh = saved_tokens.get("refresh_token").and_then(Value::as_str);
            if saved_refresh.is_some() && live_refresh.is_none() {
                return Ok((false, None));
            }
            if saved_access == live_access && saved_refresh == live_refresh {
                return Ok((false, None));
            }
            let saved_ts = saved
                .get("last_refresh")
                .and_then(parse_rfc3339_or_ms_ts)
                .into_iter()
                .chain(saved_access.and_then(jwt_exp_ms))
                .max();
            match (saved_ts, live_ts) {
                (Some(s), Some(l)) if l <= s => return Ok((false, None)),
                (Some(_), None) => return Ok((false, None)),
                _ => {}
            }
        }
    }

    let pretty = serde_json::to_string_pretty(&live_val)?;
    let hint = CodexProvider::extract_hint_from_auth(pretty.as_bytes());
    payload.files.insert(CODEX_AUTH_KEY.to_string(), pretty);
    Ok((true, hint))
}


/// 调用 Codex refresh 并把轮换结果合并进 auth.json（tokens 对象 + last_refresh）。
pub(super) async fn codex_refresh_token_and_update(
    state: &AppState,
    val: &mut Value,
    rt: &str,
) -> Result<()> {
    let refreshed = state.oauth.refresh_codex_token(rt).await?;

    if !val.get("tokens").is_some_and(Value::is_object) {
        val["tokens"] = json!({});
    }
    if let Some(tokens_obj) = val.get_mut("tokens").and_then(Value::as_object_mut) {
        if let Some(at) = refreshed.get("access_token").and_then(Value::as_str) {
            tokens_obj.insert("access_token".to_string(), Value::String(at.to_string()));
        }
        if let Some(new_rt) = refreshed.get("refresh_token").and_then(Value::as_str) {
            tokens_obj.insert(
                "refresh_token".to_string(),
                Value::String(new_rt.to_string()),
            );
        }
        if let Some(id_tok) = refreshed
            .get("id_token")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            tokens_obj.insert("id_token".to_string(), Value::String(id_tok.to_string()));
        }
    }
    val["last_refresh"] = Value::String(Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string());
    Ok(())
}


pub(super) async fn ensure_fresh_codex(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，刷新仅原子回写盘上文件，
    // 轮换 RT 不进 SQLite。
    if let Some(target_dir) =
        zero_copy_target_dir(AgentKind::Codex, payload, &state.config.user_home)
    {
        if panel_refresh_skip_for_live_native(
            Path::new("/proc"),
            AgentKind::Codex,
            &target_dir,
            force_refresh,
        )? {
            return Ok(false);
        }
        let Some(mut val) = zero_copy_live_json(AgentKind::Codex, payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let has_api_key = val
            .get("OPENAI_API_KEY")
            .or_else(|| val.get("token"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_api_key && val.get("tokens").is_none() {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        }
        let refresh_token = val
            .pointer("/tokens/refresh_token")
            .or_else(|| val.get("refreshToken"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let access_token = val
            .pointer("/tokens/access_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let needs_refresh = if force_refresh {
            true
        } else if let Some(at) = access_token {
            match inspect_jwt(at).and_then(|(exp, _)| exp) {
                Some(exp) => {
                    let exp_secs = if exp > 10_000_000_000 {
                        exp / 1000
                    } else {
                        exp
                    };
                    exp_secs <= Utc::now().timestamp() + 300
                }
                None => true,
            }
        } else {
            true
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
        codex_refresh_token_and_update(state, &mut val, &rt).await?;
        let updated_json = serde_json::to_string_pretty(&val)?;
        if let Some(path) = zero_copy_live_file(AgentKind::Codex, payload, &state.config.user_home)
        {
            crate::backup::atomic_write_file(&path, updated_json.as_bytes(), true)?;
        }
        return Ok(true);
    }

    // Legacy snapshot card: for the active default, harvest any native
    // CLI rotation from the host file before judging refresh, and skip
    // panel custody entirely while a live native CLI owns the host dir.
    if row.summary.is_active_default {
        let host_dir = state.config.user_home.join(".codex");
        let live_owned = should_skip_panel_oauth_refresh(
            Path::new("/proc"),
            AgentKind::Codex,
            &host_dir,
        );
        let (changed, hint) =
            sync_codex_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            persist_synced_payload(state, row, payload, hint)?;
        }
        if live_owned {
            if force_refresh {
                bail!("{}", live_native_cli_skip_message(AgentKind::Codex, &host_dir));
            }
            return Ok(false);
        }
    }

    let Some(auth_raw) = payload.files.get(CODEX_AUTH_KEY).cloned() else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let bytes = decode_snapshot_bytes(&auth_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Codex auth.json 解析失败")?;

    let has_api_key = val
        .get("OPENAI_API_KEY")
        .or_else(|| val.get("token"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if has_api_key && val.get("tokens").is_none() {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    }

    let refresh_token = val
        .pointer("/tokens/refresh_token")
        .or_else(|| val.get("refreshToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let access_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let needs_refresh = if force_refresh {
        true
    } else if let Some(at) = access_token {
        match inspect_jwt(at).and_then(|(exp, _)| exp) {
            Some(exp) => {
                let exp_secs = if exp > 10_000_000_000 {
                    exp / 1000
                } else {
                    exp
                };
                exp_secs <= Utc::now().timestamp() + 300
            }
            None => true,
        }
    } else {
        true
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

    codex_refresh_token_and_update(state, &mut val, &rt).await?;

    let updated_json = serde_json::to_string_pretty(&val)?;
    let hint = CodexProvider::extract_hint_from_auth(updated_json.as_bytes());
    payload
        .files
        .insert(CODEX_AUTH_KEY.to_string(), updated_json);

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), hint.as_deref(), &now)?;

    // After-refresh harvest: a native rotation newer than the panel
    // result wins the vault record back from the host file.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_codex_live_oauth(payload, &state.config.user_home, false)?;
        if changed_after {
            persist_synced_payload(state, row, payload, hint_after)?;
        }
    }

    Ok(true)
}


/// 本地 base64url 解码 JWT payload（复刻 oauth.rs `decode_jwt_payload_json`
/// 的解码路径：恰好三段、payload 兼容带/不带 padding；零网络、零验签）。
pub(super) fn decode_codex_jwt_payload_json(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}


/// Codex JWT 计划等级兜底（阶段 040 S1）：纯本地解码 JWT payload，读取
/// `["https://api.openai.com/auth"]["chatgpt_plan_type"]` 或顶层
/// `chatgpt_plan_type` / `plan_type`，经 `format_plan_tier` 归一化。
/// 解码顺序 access_token 先、id_token 后，与 `extract_codex_identity`
/// 读取 auth claim 的顺序一致。
pub(super) fn extract_codex_jwt_plan_tier(id_token: &str, access_token: &str) -> Option<String> {
    let payload = decode_codex_jwt_payload_json(access_token)
        .or_else(|| decode_codex_jwt_payload_json(id_token))?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_plan_type"))
        .or_else(|| payload.get("chatgpt_plan_type"))
        .or_else(|| payload.get("plan_type"))
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty())
}


pub(super) async fn fetch_codex_quota(
    http: &reqwest::Client,
    user_home: &Path,
    row: &ProfileRow,
    payload: &SecretPayload,
    updated_at: String,
) -> Result<QuotaSnapshot> {
    if row.summary.auth_kind == AuthKind::ApiKey {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
            updated_at,
        });
    }

    // D-017 零拷贝卡：账号目录磁盘直读最新活凭据，零依赖 SQLite 陈旧副本。
    let disk_bytes = zero_copy_live_file(AgentKind::Codex, payload, user_home)
        .and_then(|path| std::fs::read(path).ok())
        .filter(|bytes| !bytes.is_empty());
    let bytes: Vec<u8> = match disk_bytes {
        Some(bytes) => bytes,
        None => {
            let Some(auth_raw) = payload.files.get(CODEX_AUTH_KEY) else {
                return Ok(QuotaSnapshot {
                    supported: false,
                    plan_tier: Some("API Key".to_string()),
                    account_email: None,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
                    updated_at,
                });
            };
            decode_snapshot_bytes(auth_raw)?
        }
    };

    let val: Value = serde_json::from_slice(&bytes).context("Codex auth.json 解析失败")?;
    let access_token = val
        .pointer("/tokens/access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(access_token) = access_token else {
        return Ok(QuotaSnapshot {
            supported: false,
            plan_tier: Some("API Key".to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("API Key 模式不支持查询 ChatGPT 订阅额度".to_string()),
            updated_at,
        });
    };

    let id_token = val
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    let (jwt_email, jwt_account_id) = extract_codex_identity(id_token, access_token);
    let email = jwt_email.or_else(|| CodexProvider::extract_hint_from_auth(&bytes));
    let account_id = val
        .pointer("/tokens/account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(jwt_account_id);

    let mut req = http
        .get(CODEX_USAGE_URL)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(ref acc_id) = account_id {
        req = req.header("ChatGPT-Account-Id", acc_id);
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Codex 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), access_token)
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
        let safe_body = sanitize_vendor_error_text(&body, access_token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Codex 配额查询失败 ({status}): {safe_body}")),
            updated_at,
        });
    }

    let usage_json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Codex 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), access_token)
                )),
                updated_at,
            });
        }
    };

    let mut snap = parse_codex_usage(&usage_json, email, updated_at);
    if snap.plan_tier.is_none() {
        // 阶段 040 S1：usage 接口缺 plan_type 时，本地解 JWT 兜底，零网络。
        snap.plan_tier = extract_codex_jwt_plan_tier(id_token, access_token);
    }
    Ok(snap)
}


pub fn parse_codex_usage(
    usage_json: &Value,
    email: Option<String>,
    updated_at: String,
) -> QuotaSnapshot {
    let plan_tier = usage_json
        .get("plan_type")
        .and_then(Value::as_str)
        .map(format_plan_tier)
        .filter(|s| !s.is_empty());

    let mut windows = Vec::new();

    if let Some(primary) = usage_json.pointer("/rate_limit/primary_window") {
        if let Some(win) = parse_codex_window(primary, "primary_5h", "5 小时窗口") {
            windows.push(win);
        }
    }
    if let Some(secondary) = usage_json.pointer("/rate_limit/secondary_window") {
        if let Some(win) = parse_codex_window(secondary, "secondary_weekly", "7 天周配额") {
            windows.push(win);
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


pub(super) fn parse_codex_window(w: &Value, id: &str, label: &str) -> Option<QuotaWindow> {
    if w.is_null() || !w.is_object() {
        return None;
    }
    let used_percent = w.get("used_percent").and_then(Value::as_f64)?;
    let remaining_percent = (100.0 - used_percent).round().clamp(0.0, 100.0) as i32;
    let reset_at = w.get("reset_at").and_then(|v| {
        v.as_i64()
            .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339()))
            .or_else(|| v.as_str().map(str::to_string))
    });

    Some(QuotaWindow {
        id: id.to_string(),
        label: label.to_string(),
        group: None,
        remaining_percent,
        reset_at,
        detail: None,
    })
}
