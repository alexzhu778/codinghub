use super::*;

pub(super) const KIMI_USAGE_DEFAULT_BASE_URL: &str = "https://api.kimi.com/coding/v1";

/// Refresh a Kimi managed OAuth token when `expires_at` is within this
/// horizon of expiry (or the caller forces a refresh).
pub(super) const KIMI_REFRESH_THRESHOLD_SECS: i64 = 120;


/// Pick the Kimi OAuth credentials file carried by a payload: the v2 managed
/// file first, then the legacy flat snapshot. Returns the payload file key.
pub(super) fn pick_kimi_credentials_key(payload: &SecretPayload) -> Option<&'static str> {
    if payload.files.contains_key(KIMI_CODE_CREDENTIALS_KEY) {
        Some(KIMI_CODE_CREDENTIALS_KEY)
    } else if payload.files.contains_key(KIMI_CREDENTIALS_KEY) {
        Some(KIMI_CREDENTIALS_KEY)
    } else {
        None
    }
}


/// D-017 zero-copy Kimi: credentials in the bound directory, preferring
/// the v2 managed file at `credentials/kimi-code.json` and falling back
/// to the legacy flat `credentials.json` in the same bound directory.
/// Returns the parsed value plus the path it was read from so refresh
/// write-back lands in the same file.
pub(super) fn zero_copy_kimi_credentials(
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<(Value, PathBuf)> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    for relative in [KIMI_CODE_CREDENTIALS_KEY, KIMI_CREDENTIALS_KEY] {
        let path = dir.join(relative);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            return Some((value, path));
        }
        // Corrupt candidate: keep looking at the fallback file instead
        // of silently treating the bound directory as credential-free.
    }
    None
}


/// D-017 zero-copy Kimi: `device_id` from the bound directory when the
/// sub-account directory carries its own identity file.
pub(super) fn zero_copy_kimi_device_id(payload: &SecretPayload, user_home: &Path) -> Option<String> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    read_trimmed_nonempty_text_file(&dir.join(KIMI_DEVICE_ID_KEY))
}


/// D-017 zero-copy Kimi: managed `base_url` from the bound directory's
/// own `config.toml` when present.
pub(super) fn zero_copy_kimi_base_url(payload: &SecretPayload, user_home: &Path) -> Option<String> {
    let dir = zero_copy_target_dir(AgentKind::Kimi, payload, user_home)?;
    let toml_text = std::fs::read_to_string(dir.join(KIMI_CONFIG_KEY)).ok()?;
    kimi_managed_base_url_from_config(&toml_text)
}


/// Kimi Code managed credentials 三元组提取（access_token / refresh_token /
/// expires_at，秒级时间戳）。
pub(super) fn kimi_creds_triplet(val: &Value) -> (Option<String>, Option<String>, Option<i64>) {
    let access_token = val
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let refresh_token = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let expires_at = val.get("expires_at").and_then(Value::as_i64);
    (access_token, refresh_token, expires_at)
}


/// 把 Kimi refresh 响应合并进凭据 JSON（响应缺 refresh_token 时沿用旧 RT）。
pub(super) fn kimi_apply_refresh(val: &mut Value, refreshed: &Value, old_rt: &str) {
    let expires_in = refreshed
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|secs| *secs > 0)
        .unwrap_or(3600);
    if let Some(obj) = val.as_object_mut() {
        if let Some(at) = refreshed.get("access_token").and_then(Value::as_str) {
            obj.insert("access_token".to_string(), Value::String(at.to_string()));
        }
        let new_rt = refreshed
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(old_rt);
        obj.insert("refresh_token".to_string(), Value::String(new_rt.to_string()));
        obj.insert(
            "expires_at".to_string(),
            json!(Utc::now().timestamp() + expires_in),
        );
        if let Some(scope) = refreshed
            .get("scope")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("scope".to_string(), Value::String(scope.to_string()));
        }
        if let Some(token_type) = refreshed
            .get("token_type")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            obj.insert("token_type".to_string(), Value::String(token_type.to_string()));
        }
    }
}


/// Refresh Kimi Code managed OAuth credentials (auth.kimi.com) when the
/// stored `access_token` is missing or within [`KIMI_REFRESH_THRESHOLD_SECS`]
/// of `expires_at`, or when the caller forces a refresh.
///
/// D-017 零拷贝卡（带 `PANEL_ACCOUNT_DIR`）：`accountDir/credentials/kimi-code.json`
/// 是唯一权威源——续期判断与刷新全部针对盘上活文件，刷新成功后仅原子回写
/// 该文件，轮换 RT 永不落 SQLite。
///
/// 存量旧快照卡：`is_active_default` 时在判断续期之前先经
/// `sync_kimi_live_oauth` 从宿主活目录回采原生 CLI 轮换出的最新 token
/// （I-089 止血：绝不拿库里旧 RT 撞 `400 invalid_grant`）；回采后未过期直接
/// 返回，仍需刷新则用盘上最新 RT 刷并双向原子写回 DB 与宿主活文件。
pub(super) async fn ensure_fresh_kimi(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
) -> Result<bool> {
    ensure_fresh_kimi_at(
        state,
        row,
        payload,
        force_refresh,
        KIMI_OAUTH_TOKEN_ENDPOINT,
    )
    .await
}


/// Loopback-injectable variant of [`ensure_fresh_kimi`]: same request contract
/// against an explicit token endpoint so tests never touch `auth.kimi.com`.
pub(super) async fn ensure_fresh_kimi_at(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    force_refresh: bool,
    token_endpoint: &str,
) -> Result<bool> {
    let device_id = payload
        .files
        .get(KIMI_DEVICE_ID_KEY)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|text| text.trim().to_string())
        .filter(|s| !s.is_empty());

    // ---- D-017 zero-copy card: the on-disk account dir is authoritative ----
    // `zero_copy_target_dir` 同时覆盖 isolated 具体路径与 `__HOST_DEFAULT__`
    // 哨兵（解析为宿主默认目录）：host_default 卡与 isolated 卡同等磁盘权威
    // ——续期判断/刷新全部针对盘上活文件，轮换 RT 永不落 SQLite；仅完全未
    // 携带 `PANEL_ACCOUNT_DIR` 的存量旧快照卡才走下方 legacy 回采分支。
    if zero_copy_target_dir(AgentKind::Kimi, payload, &state.config.user_home).is_some() {
        // Bound-directory identity wins over any stale snapshot copy:
        // a zero-copy sub-account carries its own `device_id` file.
        let effective_device_id =
            zero_copy_kimi_device_id(payload, &state.config.user_home).or_else(|| device_id.clone());
        let Some((mut val, creds_path)) =
            zero_copy_kimi_credentials(payload, &state.config.user_home)
        else {
            if force_refresh {
                bail!("该账号未存储长期 Refresh Token，无法自动续期");
            }
            return Ok(false);
        };
        let (access_token, refresh_token, expires_at) = kimi_creds_triplet(&val);
        let needs_refresh = force_refresh
            || access_token.is_none()
            || match expires_at {
                Some(exp) => exp <= Utc::now().timestamp() + KIMI_REFRESH_THRESHOLD_SECS,
                None => true,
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
        let refreshed = refresh_kimi_token_with_client(
            state.oauth.http_client(),
            token_endpoint,
            &rt,
            effective_device_id.as_deref(),
        )
        .await?;
        kimi_apply_refresh(&mut val, &refreshed, &rt);
        let updated_json = serde_json::to_string_pretty(&val)?;
        crate::backup::atomic_write_file(&creds_path, updated_json.as_bytes(), true)?;
        return Ok(true);
    }

    // ---- Legacy snapshot card ----
    let Some(creds_key) = pick_kimi_credentials_key(payload) else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    // I-089：活跃默认卡在判断续期之前，先从宿主活目录回采原生 CLI 轮换出
    // 的最新 access_token / refresh_token（单调更新，绝不以旧覆新）。
    if row.summary.is_active_default {
        let (changed, hint) = sync_kimi_live_oauth(payload, &state.config.user_home, false)?;
        if changed {
            let encrypted = state.crypto.encrypt_json(payload)?;
            let now = Utc::now().to_rfc3339();
            state.db.update_payload(
                &row.summary.id,
                encrypted.as_bytes(),
                hint.as_deref(),
                &now,
            )?;
        }
    }

    let creds_raw = payload
        .files
        .get(creds_key)
        .cloned()
        .context("Kimi credentials snapshot missing")?;
    let bytes = decode_snapshot_bytes(&creds_raw)?;
    let mut val: Value = serde_json::from_slice(&bytes).context("Kimi 凭据解析失败")?;

    let (access_token, refresh_token, expires_at) = kimi_creds_triplet(&val);

    let needs_refresh = if force_refresh || access_token.is_none() {
        true
    } else {
        match expires_at {
            Some(exp) => exp <= Utc::now().timestamp() + KIMI_REFRESH_THRESHOLD_SECS,
            None => true,
        }
    };
    if !needs_refresh {
        // 盘上回采的新 token 未过期：同步已完成，免掉无谓刷新（零网络）。
        return Ok(false);
    }

    let Some(rt) = refresh_token else {
        if force_refresh {
            bail!("该账号未存储长期 Refresh Token，无法自动续期");
        }
        return Ok(false);
    };

    let refreshed = refresh_kimi_token_with_client(
        state.oauth.http_client(),
        token_endpoint,
        &rt,
        device_id.as_deref(),
    )
    .await?;
    kimi_apply_refresh(&mut val, &refreshed, &rt);

    let updated_json = serde_json::to_string_pretty(&val)?;
    payload
        .files
        .insert(creds_key.to_string(), updated_json.clone());

    let encrypted = state.crypto.encrypt_json(payload)?;
    let now = Utc::now().to_rfc3339();
    state
        .db
        .update_payload(&row.summary.id, encrypted.as_bytes(), None, &now)?;

    // Active default card: mirror the rotated credentials into the host file
    // so the live Kimi CLI (and isolated shells) keep a valid token on disk.
    // Before mirroring, re-harvest the host file: a native CLI rotation
    // that landed while the panel refresh was in flight is strictly
    // newer, and the stale panel result must never overwrite it.
    if row.summary.is_active_default {
        let (changed_after, hint_after) =
            sync_kimi_live_oauth(payload, &state.config.user_home, false)?;
        let mirror_json = payload
            .files
            .get(creds_key)
            .cloned()
            .unwrap_or_else(|| updated_json.clone());
        if changed_after {
            let encrypted_after = state.crypto.encrypt_json(payload)?;
            let now_after = Utc::now().to_rfc3339();
            state.db.update_payload(
                &row.summary.id,
                encrypted_after.as_bytes(),
                hint_after.as_deref(),
                &now_after,
            )?;
        }
        let target = KimiProvider::resolve_live_dir(&state.config.user_home).join(creds_key);
        crate::backup::atomic_write_file(&target, mirror_json.as_bytes(), true)?;
    }

    Ok(true)
}


/// I-089: harvest Kimi Code credentials rotated by the native CLI back into
/// the vault snapshot with strict monotonicity — the live file only wins when
/// it carries a strictly newer `expires_at` (or the vault has no timestamp);
/// stale, incomplete or identical live copies never overwrite a fresher vault
/// record (绝不以旧覆新).
pub(super) fn sync_kimi_live_oauth(
    payload: &mut SecretPayload,
    source_dir: &Path,
    is_isolated_dir: bool,
) -> Result<(bool, Option<String>)> {
    let creds_path = if is_isolated_dir {
        source_dir.join(KIMI_CODE_CREDENTIALS_KEY)
    } else {
        KimiProvider::resolve_live_dir(source_dir).join(KIMI_CODE_CREDENTIALS_KEY)
    };
    if !creds_path.exists() {
        return Ok((false, None));
    }
    let live_bytes = std::fs::read(&creds_path)?;
    let live_val: Value = match serde_json::from_slice(&live_bytes) {
        Ok(v) => v,
        Err(_) => return Ok((false, None)),
    };
    let (live_access, live_refresh, live_exp) = kimi_creds_triplet(&live_val);
    if live_access.is_none() && live_refresh.is_none() {
        return Ok((false, None));
    }

    let creds_key = match pick_kimi_credentials_key(payload) {
        Some(key) => key,
        None => KIMI_CODE_CREDENTIALS_KEY,
    };
    let saved_val = payload
        .files
        .get(creds_key)
        .and_then(|raw| decode_snapshot_bytes(raw).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());

    if let Some(ref saved) = saved_val {
        let (saved_access, saved_refresh, saved_exp) = kimi_creds_triplet(saved);
        if saved_refresh.is_some() && live_refresh.is_none() {
            return Ok((false, None));
        }
        if saved_access == live_access && saved_refresh == live_refresh {
            return Ok((false, None));
        }
        match (saved_exp, live_exp) {
            (Some(s), Some(l)) if l <= s => return Ok((false, None)),
            (Some(_), None) => return Ok((false, None)),
            _ => {}
        }
    }

    let hint = live_val
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let pretty = serde_json::to_string_pretty(&live_val)?;
    payload.files.insert(creds_key.to_string(), pretty);
    Ok((true, hint))
}


/// Kimi managed base_url override from a captured `config.toml`
/// (`[providers."managed:kimi-code"].base_url`). None falls back to the
/// official `https://api.kimi.com/coding/v1`.
pub(super) fn kimi_managed_base_url_from_config(toml_str: &str) -> Option<String> {
    let doc = toml_str
        .parse::<toml_edit::DocumentMut>()
        .ok()?;
    let base = doc
        .get("providers")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("managed:kimi-code"))
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("base_url"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    Some(base)
}


pub(super) async fn fetch_kimi_quota(
    state: &AppState,
    row: &ProfileRow,
    payload: &mut SecretPayload,
    updated_at: String,
    allow_oauth_refresh: bool,
) -> Result<QuotaSnapshot> {
    let unsupported = |updated_at: String| QuotaSnapshot {
        supported: false,
        plan_tier: Some("Kimi Code".to_string()),
        account_email: None,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some("该 Kimi 卡未包含 OAuth 凭据，无法查询官方配额".to_string()),
        updated_at,
    };

    // D-017 零拷贝卡：账号目录磁盘直读 `credentials/kimi-code.json` 为唯一
    // 权威源（access_token/refresh_token/expires_at），零依赖 SQLite 陈旧副本。
    let creds: Value = match zero_copy_kimi_credentials(payload, &state.config.user_home) {
        Some((live, _path)) => live,
        None => {
            let Some(creds_key) = pick_kimi_credentials_key(payload) else {
                return Ok(unsupported(updated_at));
            };
            let creds_raw = payload.files.get(creds_key).cloned().unwrap_or_default();
            let creds_bytes = decode_snapshot_bytes(&creds_raw)?;
            serde_json::from_slice(&creds_bytes).context("Kimi 凭据解析失败")?
        }
    };
    let email = creds
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let base_url = zero_copy_kimi_base_url(payload, &state.config.user_home)
        .or_else(|| {
            payload
                .files
                .get(KIMI_CONFIG_KEY)
                .and_then(|raw| kimi_managed_base_url_from_config(raw))
        })
        .unwrap_or_else(|| KIMI_USAGE_DEFAULT_BASE_URL.to_string());
    let usage_url = format!(
        "{}/usages",
        base_url.trim().trim_end_matches('/')
    );
    let http = state.oauth.http_client();
    let send_request = |token: String| {
        let usage_url = usage_url.clone();
        async move {
            http.get(&usage_url)
                .bearer_auth(token)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
        }
    };

    let Some(access_token) = creds
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    else {
        return Ok(unsupported(updated_at));
    };
    let mut resp = match send_request(access_token.clone()).await {
        Ok(r) => r,
        Err(e) => {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi 配额请求失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
    };

    // 401: force one OAuth refresh and retry exactly once with the new token.
    // 阶段 137 契约 5：自动刷新（`allow_oauth_refresh == false`）绝不触发官方
    // 登录续期——跳过强制续期，直接落入下方 401 错误快照（形态 B），由调用方
    // 的保旧合并保留旧 windows 与旧 updatedAt。手动刷新保持既有行为不变。
    if allow_oauth_refresh && resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        if let Err(e) = ensure_fresh_oauth_payload(state, row, payload, true).await {
            return Ok(QuotaSnapshot {
                supported: true,
                plan_tier: None,
                account_email: email,
                windows: Vec::new(),
                is_forbidden: false,
                error: Some(format!(
                    "Kimi token 已失效且自动刷新失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
        // D-017 零拷贝卡：刷新结果原子回写在账号目录文件里，重新磁盘直读；
        // 存量快照卡则从回写后的 payload 副本里取新 token。
        let refreshed_tok =
            zero_copy_live_json(AgentKind::Kimi, payload, &state.config.user_home).and_then(|v| {
                v.get("access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        let new_token = match refreshed_tok {
            Some(token) => Some(token),
            None => {
                let Some(creds_key) = pick_kimi_credentials_key(payload) else {
                    return Ok(unsupported(updated_at));
                };
                let refreshed_raw = payload.files.get(creds_key).cloned().unwrap_or_default();
                let Ok(refreshed_bytes) = decode_snapshot_bytes(&refreshed_raw) else {
                    return Ok(unsupported(updated_at));
                };
                let Ok(refreshed) = serde_json::from_slice::<Value>(&refreshed_bytes) else {
                    return Ok(unsupported(updated_at));
                };
                refreshed
                    .get("access_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }
        };
        let Some(new_token) = new_token else {
            return Ok(unsupported(updated_at));
        };
        resp = match send_request(new_token).await {
            Ok(r) => r,
            Err(e) => {
                return Ok(QuotaSnapshot {
                    supported: true,
                    plan_tier: None,
                    account_email: email,
                    windows: Vec::new(),
                    is_forbidden: false,
                    error: Some(format!(
                        "Kimi 配额请求失败: {}",
                        sanitize_vendor_error_text(&e.to_string(), &access_token)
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
        let safe_body = sanitize_vendor_error_text(&body, &access_token);
        return Ok(QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: email,
            windows: Vec::new(),
            is_forbidden: status.as_u16() == 403,
            error: Some(format!("Kimi 配额查询失败 ({status}): {safe_body}")),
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
                    "Kimi 配额响应解析失败: {}",
                    sanitize_vendor_error_text(&e.to_string(), &access_token)
                )),
                updated_at,
            });
        }
    };

    Ok(parse_kimi_code_usage_quota(&usage_json, email, updated_at))
}
