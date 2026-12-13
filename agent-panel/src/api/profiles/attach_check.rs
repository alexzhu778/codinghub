use super::*;


/// `POST /profiles/{id}/pi-detach` — I-064 detach (stage-049 Pi family: the
/// route serves Pi and Omp cards; each card operates strictly on its own
/// `pi_family_dir`): only when this card is currently THE live key of its
/// provider (single shared annotate judgment, so a same-provider sibling
/// card's key is never removed from disk) is the `remove_pi_provider_in`
/// deletion performed. When the card is the active default its flag is
/// cleared. Rotate snapshot refreshed either way.
pub async fn pi_detach_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    // D4（088 S2）：omp 退出配置体系，pi-detach 仅保留 Pi 卡。
    guard_omp_config_entry(agent)?;
    if agent != AgentKind::Pi || row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 {} API Key 卡，无法移出",
            family_display_name(agent)
        )));
    }
    ensure_agent_installed_for_activate(
        agent,
        crate::config::is_agent_cli_installed(agent),
        !cfg!(test),
    )?;

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // Stage 138 R1 #1 + R2（C641）：取锁后重读当前行并重新校验卡类型
    // （is_active_default / 卡类型均以库内现值为准，绝不使用锁前旧行快照）。
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    let agent = row.summary.agent;
    guard_omp_config_entry(agent)?;
    if agent != AgentKind::Pi || row.summary.auth_kind != AuthKind::ApiKey {
        return Err(ApiError::bad_request(format!(
            "profile {id} 不是 {} API Key 卡，无法移出",
            family_display_name(agent)
        )));
    }

    // Single shared judgment (C026): the card may delete its provider key
    // from disk only when annotate marks it as the live winner for its
    // provider id — otherwise another same-provider card owns the disk key.
    let mut summaries = state.db.list_profiles(Some(agent))?;
    annotate_pi_live_status_with(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        &mut summaries,
    );
    let is_live = summaries
        .iter()
        .find(|p| p.id == row.summary.id)
        .and_then(|p| p.pi_live_enabled)
        == Some(true);

    let mut backup_id: Option<String> = None;
    if is_live {
        let profile_name = row.summary.name.clone();
        let provider_id = summaries
            .iter()
            .find(|p| p.id == row.summary.id)
            .and_then(|p| p.pi_provider_id.clone());
        let Some(provider_id) = provider_id else {
            return Err(ApiError::internal("无法解析该卡的 provider_id"));
        };
        let data_dir = state.config.data_dir.clone();
        let user_home = state.config.user_home.clone();
        let record =
            tokio::task::spawn_blocking(move || -> anyhow::Result<crate::models::BackupRecord> {
                let provider = provider_for(agent);
                let targets = provider.backup_targets(&user_home);
                let record = backup::create_backup(
                    &data_dir,
                    agent,
                    &format!("pi-detach:{profile_name}"),
                    &targets,
                    &user_home,
                )?;
                // I-081: 撤卡级联 —— 除 auth.json[pid] / models.json.providers[pid]
                // 外，同步 prune 全局运行配置与 <agent_dir>/settings.json 中的
                // <pid>/* 条目（归属的默认/子代理模型留空交 CLI 自选）。
                prune_pi_family_provider_cascade(&user_home, &data_dir, agent, &provider_id)?;
                Ok(record)
            })
            .await
            .map_err(|e| ApiError::internal(format!("pi-detach task failed: {e}")))??;
        state.db.insert_backup(&record)?;
        backup_id = Some(record.id);
    }

    // Detaching the active default clears its flag (rows are never deleted).
    if row.summary.is_active_default {
        let _ = state.db.clear_active_default_for_agent(agent);
    }

    refresh_rotate_snapshot_best_effort(&state);

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    annotate_pi_live_status_one(&state, &mut updated);
    Ok(Json(json!({
        "detached": true,
        "backupId": backup_id,
        "profile": updated,
    })))
}


/// D-017 S3 返工：四平台零拷贝卡的宿主默认哨兵需要面板 user_home 才能可靠
/// 解析（绝不猜进程真实 HOME）；持有 AppState 的调用层统一经此接线，让
/// host_default 与 isolated 都能只读检查绑定 account_dir 活凭据（零网络）。
pub(crate) fn check_payload_with_panel_home(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &FsPath,
) -> ProfileCheckResult {
    match agent {
        AgentKind::Claude => {
            crate::providers::claude::ClaudeProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Codex => {
            crate::providers::codex::CodexProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Kimi => {
            crate::providers::kimi::KimiProvider.check_payload_with_home(payload, user_home)
        }
        AgentKind::Grok => {
            crate::providers::grok::GrokProvider.check_payload_with_home(payload, user_home)
        }
        _ => provider_for(agent).check_payload(payload),
    }
}


// ========== 076 S1 (T262/T263/I-107)：五平台零拷贝检测/刷新重缓存与登出清残留 ==========

/// 五家零拷贝 OAuth 平台统一「检测/刷新重检」纯本地零网络辅助（076 S1）。
/// 仅对 `auth_kind == OAuth && ZERO_COPY_AGENTS` 的真零拷贝指针卡生效：
/// `Antigravity` 经 `resolve_account_home` 为 `Ok` 时走 `inspect_account_home`；
/// 其余四家经 `resolve_account_dir` 为 `Some(Ok)` 时走
/// `check_payload_with_panel_home`；旧快照卡（agy 无 `AGY_ACCOUNT_HOME` /
/// 四家无 `PANEL_ACCOUNT_DIR`）一律返回 `Ok(None)`，调用层落回既有流程，
/// 行为 100% 不变。返回 `(检查结果, 新识别邮箱 hint, 是否宿主默认目录)`；
/// 邮箱 hint 统一从检查 details 的 `account` 字段提取（纯邮箱、无展示后缀；
/// 与 074 内置坑位初始回填同口径），绝不改写 `encrypted_payload`。
pub(crate) async fn run_zero_copy_oauth_check(
    state: &AppState,
    row: &ProfileRow,
) -> Result<Option<(ProfileCheckResult, Option<String>, bool)>, ApiError> {
    if row.summary.auth_kind != AuthKind::OAuth || !ZERO_COPY_AGENTS.contains(&row.summary.agent) {
        return Ok(None);
    }
    let payload = decrypt_row_payload(state, row)?;
    let user_home = state.config.user_home.clone();
    if row.summary.agent == AgentKind::Antigravity {
        let Ok((target_home, is_host_default)) = resolve_account_home(&payload, &user_home) else {
            // 旧版拷贝式卡（无 AGY_ACCOUNT_HOME 指针）：既有行为保持。
            return Ok(None);
        };
        let (result, _raw_hint) = tokio::task::spawn_blocking(move || {
            inspect_account_home(&target_home, is_host_default)
        })
        .await
        .map_err(|e| ApiError::internal(format!("check task failed: {e}")))?;
        let fresh_hint = zero_copy_check_email_hint(&result);
        return Ok(Some((result, fresh_hint, is_host_default)));
    }
    let Some(Ok((_, is_host_default))) =
        resolve_account_dir(row.summary.agent, &payload, &user_home)
    else {
        // 旧快照 / API 卡（无 PANEL_ACCOUNT_DIR 指针）：既有行为保持。
        return Ok(None);
    };
    let agent = row.summary.agent;
    let result = check_payload_with_panel_home(agent, &payload, &user_home);
    let fresh_hint = zero_copy_check_email_hint(&result);
    Ok(Some((result, fresh_hint, is_host_default)))
}


/// 从检查结果 details 提取新识别账号邮箱（`account` 字段；纯本地、零网络）。
pub(super) fn zero_copy_check_email_hint(result: &ProfileCheckResult) -> Option<String> {
    result
        .details
        .get("account")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}


/// 五家零拷贝 OAuth 平台统一缓存同步辅助（076 S1）：恒回写检查结果。
/// 分支 A · 检测到已登出/无有效凭证（`!result.ok`）：`Db::clear_quota` 清空
/// 旧额度缓存（旧邮箱/旧套餐名/旧 100% 额度条），`credential_hint` 重置为
/// 干净占位（宿主默认 ⇒ 「宿主主号（默认目录）」，独立副号 ⇒
/// 「独立账号目录（待登录）」；仅与现值不同时写库）。分支 B · 检测到已
/// 登录（`result.ok`）：同目录换登另一账号（库内既有 `quota.account_email`
/// 或含 `@` 的 `credential_hint` 与新邮箱不匹配）时清空上一账号旧额度缓存，
/// 并按需更新 `credential_hint`。全程只触碰非密文列，`encrypted_payload`
/// 绝不改写。
pub(crate) async fn sync_zero_copy_oauth_check_cache(
    state: &AppState,
    row: &ProfileRow,
    result: &ProfileCheckResult,
    fresh_hint: Option<String>,
    is_host_default: bool,
) -> Result<(), ApiError> {
    let id = &row.summary.id;
    state
        .db
        .update_check_result(id, &result.checked_at, &result.status, &result.message)?;

    if !result.ok {
        // 分支 A · 已登出/无有效凭证：彻底抹掉旧额度缓存与旧邮箱痕迹。
        state.db.clear_quota(id)?;
        let placeholder = if is_host_default {
            "宿主主号（默认目录）"
        } else {
            "独立账号目录（待登录）"
        };
        if row.summary.credential_hint.as_deref() != Some(placeholder) {
            // I-309：只窄写 credential_hint（锁后重读最新行再判）。
            if let Some(fresh) = state.db.get_profile(id)? {
                if fresh.summary.credential_hint.as_deref() != Some(placeholder) {
                    state.db.update_profile_credential_hint(
                        id,
                        Some(placeholder),
                        &Utc::now().to_rfc3339(),
                    )?;
                }
            }
        }
        return Ok(());
    }

    // 分支 B · 已登录：同目录换登另一账号 ⇒ 清掉上一账号的旧额度缓存。
    if let Some(new_hint) = fresh_hint {
        let old_email = row
            .summary
            .quota
            .as_ref()
            .and_then(|q| q.account_email.as_deref());
        let old_hint = row.summary.credential_hint.as_deref();
        let email_switched = old_email.is_some_and(|old| !old.eq_ignore_ascii_case(&new_hint));
        let hint_switched =
            old_hint.is_some_and(|old| old.contains('@') && !old.eq_ignore_ascii_case(&new_hint));
        if email_switched || hint_switched {
            state.db.clear_quota(id)?;
        }
        if row.summary.credential_hint.as_deref() != Some(new_hint.as_str()) {
            // I-309：只窄写 credential_hint（锁后重读最新行再判）。
            if let Some(fresh) = state.db.get_profile(id)? {
                if fresh.summary.credential_hint.as_deref() != Some(new_hint.as_str()) {
                    state.db.update_profile_credential_hint(
                        id,
                        Some(new_hint.as_str()),
                        &Utc::now().to_rfc3339(),
                    )?;
                }
            }
        }
    }
    Ok(())
}


pub async fn check_profile(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileCheckResult>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D-015 既有语义保持：旧版拷贝式 Antigravity 卡（无 AGY_ACCOUNT_HOME）
    // 检查恒 400 引导重建（antigravity_legacy_copy_card_activation_is_rejected）。
    // 076 S1 起 helper 对旧快照卡统一返回 Ok(None)，此处显式保住 400 语义。
    if row.summary.agent == AgentKind::Antigravity {
        let payload = decrypt_row_payload(&state, &row)?;
        if let Err(e) = resolve_account_home(&payload, &state.config.user_home) {
            return Err(ApiError::bad_request(e.to_string()));
        }
    }

    // 076 S1 (I-107)：五家零拷贝 OAuth 真指针卡统一「重检 + 重缓存 + 登出
    // 清残留」：恒回写检查结果；已登出 ⇒ 清旧额度缓存 + 重置干净
    // credential_hint；同目录换登 ⇒
    // 清旧账号额度缓存并更新 hint（全程绝不改写 encrypted_payload）。
    // 旧快照卡（helper 返回 None）落回下方泛化既有路径，行为 100% 不变。
    if let Some((result, fresh_hint, is_host_default)) =
        run_zero_copy_oauth_check(&state, &row).await?
    {
        sync_zero_copy_oauth_check_cache(&state, &row, &result, fresh_hint, is_host_default)
            .await?;
        // I-309 核查结论：`is_host_default` / `host_api_remnants` 是派生字段，
        // profiles 表无对应列、`map_profile_row` 恒置 None、`update_profile`
        // 的 SET 亦不写这两列——旧「同步派生元数据」整行写回纯属无效写入
        // （标注值读路径恒由 annotate_host_default_metadata_one 实时重算），
        // 已整段去掉这两处无效写，不再触碰任何列。
        return Ok(Json(result));
    }

    let payload = decrypt_row_payload(&state, &row)?;
    let result =
        check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);

    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    // I-309 核查结论同上：派生字段（is_host_default / host_api_remnants）
    // 不落任何表列，旧整行写回为无效写入，已去掉；读路径实时重算不变。

    Ok(Json(result))
}


/// 阶段 137 契约 5：单卡查额核心结果。`LoggedOut` 表示零拷贝重检判定已
/// 退出登录，旧额度缓存已按既有规则清空（保旧合并的例外，绝不误保旧值），
/// 调用方不得再写回任何旧快照。
#[allow(dead_code)]
pub(crate) enum ProfileQuotaCoreOutcome {
    Updated(QuotaSnapshot),
    LoggedOut,
}


/// 阶段 137 契约 5：单卡查额核心（调用方须已持有该卡的 `in_flight` 守卫，
/// 与批量刷新共享同一去重集合）。统一承载三件事：
/// 1. 零拷贝 OAuth 刷新前重检 + 缓存同步（已登出非 Claude ⇒ 清旧额度并短路，
///    返回 [`ProfileQuotaCoreOutcome::LoggedOut`]；Claude 清旧后继续读盘重建，
///    同目录换登清旧后旧值基线同步重置，保证保旧合并绝不误保已登出/换登旧值）；
/// 2. 以 `allow_oauth_refresh` 查额（手动 `true` 维持既有续期行为，自动
///    刷新 `false` 绝不触发任何官方登录续期请求）；
/// 3. 两种失败形态（`Err` 与 `Ok{error, windows:[]}`）统一经
///    [`crate::quota::merge_quota_result_preserving_old`] 保旧后落盘。
pub(crate) async fn refresh_profile_quota_locked(
    state: &AppState,
    row: &ProfileRow,
    allow_oauth_refresh: bool,
) -> Result<ProfileQuotaCoreOutcome, ApiError> {
    let mut current_row = row.clone();

    // 076 S1 (I-107)：五家零拷贝 OAuth 卡刷新额度前先重检本地目录并同步
    // 缓存（已登出 ⇒ 清旧额度缓存 + 重置干净 credential_hint，绝不残留）。
    // C065 裁 A：!result.ok 时仅 Antigravity/Codex/Kimi/Grok 严格短路
    // fetch_profile_quota 回干净 200 卡；Claude 的 fetch 是零网络纯本地
    // statusline 读盘，清旧后继续以磁盘实时真值重建 quota（062 兼容）。
    if let Some((result, fresh_hint, is_host_default)) =
        run_zero_copy_oauth_check(state, &current_row).await?
    {
        sync_zero_copy_oauth_check_cache(
            state,
            &current_row,
            &result,
            fresh_hint,
            is_host_default,
        )
        .await?;
        if !result.ok && current_row.summary.agent != AgentKind::Claude {
            return Ok(ProfileQuotaCoreOutcome::LoggedOut);
        }
        // 同步可能已清空旧快照（Claude 已登出 / 同目录换登）——重读行，
        // 让保旧基线与库内现态一致（例外情形不误保旧值）。
        if let Some(fresh) = state.db.get_profile(&current_row.summary.id)? {
            current_row = fresh;
        }
    }

    let previous = current_row.summary.quota.clone();
    let result =
        crate::quota::fetch_profile_quota_with_oauth_refresh(state, &current_row, allow_oauth_refresh)
            .await;
    let snap = crate::quota::merge_quota_result_preserving_old(previous.as_ref(), result);
    state.db.update_quota(&current_row.summary.id, &snap)?;
    Ok(ProfileQuotaCoreOutcome::Updated(snap))
}


pub async fn refresh_profile_quota(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 退出配置体系，单卡额度刷新入口拒止（批量刷新仍只
    // 返回不支持状态，不阻断其他平台）。
    guard_omp_config_entry(row.summary.agent)?;

    // 阶段 137 契约 5：与批量刷新共享 `in_flight` 去重——同一条目正在被批量
    // 或单项查询时，单项不再重复发外部请求，等在途轮次落盘后直接回读现态卡。
    let runtime = super::usage::usage_runtime_for(&state);
    let in_flight_key = format!("profile:{id}");
    let Some(_in_flight_guard) = runtime.try_acquire_in_flight_guard(&in_flight_key) else {
        super::usage::wait_for_in_flight_release(&runtime, &in_flight_key).await;
        let mut updated = state
            .db
            .get_profile(&id)?
            .map(|r| r.summary)
            .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
        annotate_pi_live_status_one(&state, &mut updated);
        annotate_host_default_metadata_one(&state, &mut updated);
        return Ok(Json(updated));
    };
    // 单项尝试同样计入上次尝试时间（不论成败）：紧随其后的自动刷新据此跳过。
    runtime.record_attempt(&in_flight_key);

    let _ = refresh_profile_quota_locked(&state, &row, true).await?;

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：查额度回卡前补运行态派生标注（用户点「查额度」后
    // isHostDefault 瞬间被洗掉、默认目录徽章/隐藏删除钮/专属区失效的直接诱因）。
    annotate_pi_live_status_one(&state, &mut updated);
    annotate_host_default_metadata_one(&state, &mut updated);
    Ok(Json(updated))
}


pub async fn refresh_profile_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ProfileSummary>, ApiError> {
    let row = state
        .db
        .get_profile(&id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;

    // D4（088 S2）：omp 已退出配置体系，token 刷新鉴权入口一并拒止。
    guard_omp_config_entry(row.summary.agent)?;

    let mut payload = decrypt_row_payload(&state, &row)?;
    crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, true)
        .await
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let result =
        check_payload_with_panel_home(row.summary.agent, &payload, &state.config.user_home);
    state
        .db
        .update_check_result(&id, &result.checked_at, &result.status, &result.message)?;

    let mut updated = state
        .db
        .get_profile(&id)?
        .map(|r| r.summary)
        .ok_or_else(|| ApiError::not_found(format!("profile {id} not found")))?;
    // 075 S1 (T260/I-106)：刷新 token 回卡前补运行态派生标注。
    annotate_pi_live_status_one(&state, &mut updated);
    annotate_host_default_metadata_one(&state, &mut updated);
    Ok(Json(updated))
}


pub async fn refresh_quotas_batch(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<Vec<ProfileSummary>>, ApiError> {
    let req: RefreshQuotasRequest = if body.iter().all(|b| b.is_ascii_whitespace()) {
        RefreshQuotasRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("请求体 JSON 格式无效: {e}")))?
    };

    let summaries = state.db.list_profiles(req.agent)?;
    let filter_ids = req.profile_ids;
    let mut updated_profiles = Vec::new();

    for summary in summaries {
        if let Some(ref ids) = filter_ids {
            if !ids.iter().any(|id| id == &summary.id) {
                continue;
            }
        }
        // 035 C014 补轮（撤销 027 S2 的「未点名跳过 Antigravity」）：D1 起
        // `fetch_profile_quota` 在入口把 Antigravity 短路到官方
        // `agy usage --json` CLI；确定性前置检查（legacy 卡 / 未登录 / 缺 agy）
        // 全离线返回 `supported=false` 安全形态，依然零 Google 内部接口、
        // 零 OAuth 刷新。
        let Some(row) = state.db.get_profile(&summary.id)? else {
            continue;
        };
        // 076 S1 (I-107)：零拷贝 OAuth 卡先重检 + 同步缓存（已登出 ⇒ 清旧
        // 额度缓存 + 重置干净 hint）。C065 裁 A：!result.ok 时仅
        // Antigravity/Codex/Kimi/Grok 严格短路 fetch_profile_quota 直接收进
        // 干净回卡；Claude 清旧后继续纯本地 statusline 读盘重建（062 兼容）。
        // 末尾仍统一批量 annotate_pi_live_status + annotate_host_default_metadata。
        if let Some((result, fresh_hint, is_host_default)) =
            run_zero_copy_oauth_check(&state, &row).await?
        {
            sync_zero_copy_oauth_check_cache(&state, &row, &result, fresh_hint, is_host_default)
                .await?;
            if !result.ok && row.summary.agent != AgentKind::Claude {
                if let Some(fresh) = state.db.get_profile(&row.summary.id)? {
                    updated_profiles.push(fresh.summary);
                }
                continue;
            }
        }
        // 阶段 137 契约 5：旧批量端点与整体/单项统一保旧——重读现态快照作基线
        // （零拷贝同步已清旧的登出/换登情形基线为 None，绝不误保旧值），
        // 两种失败形态经同一合并 helper 保留旧 windows 与旧 updatedAt。
        let previous = match state.db.get_profile(&row.summary.id) {
            Ok(Some(fresh)) => fresh.summary.quota.clone(),
            _ => row.summary.quota.clone(),
        };
        let result = crate::quota::fetch_profile_quota(&state, &row).await;
        let snap = crate::quota::merge_quota_result_preserving_old(previous.as_ref(), result);
        let _ = state.db.update_quota(&row.summary.id, &snap);
        if let Some(fresh) = state.db.get_profile(&row.summary.id)? {
            updated_profiles.push(fresh.summary);
        }
    }

    // 075 S1 (T260/I-106)：批量刷额度回卡前补运行态派生标注。
    annotate_pi_live_status(&state, &mut updated_profiles);
    annotate_host_default_metadata(&state, &mut updated_profiles);
    Ok(Json(updated_profiles))
}


// ===================== Runtime settings (stage-026 S2) =====================
// Pure-config channel: these handlers only ever persist into
// `profiles.runtime_settings_json` via `Db::update_runtime_settings` and write
// agent config files through the providers' `apply_runtime_settings_*` path.
// The write path below never decrypts `encrypted_payload` and never touches
// `.credentials.json` / `auth.json` / `.claude.json` / Pi `models.json`.

/// Canonical Codex reasoning-effort ladder (must match
/// `codex::CODEX_REASONING_LEVEL_DESCRIPTIONS`).
pub(super) const CODEX_RUNTIME_EFFORT_LEVELS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];
