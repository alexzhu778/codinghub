use super::*;


pub async fn list_sessions(
    State(state): State<AppState>,
    Query(query): Query<ListSessionsQuery>,
) -> Result<Json<Vec<DiscoveredSession>>, ApiError> {
    let filter_agent = match query
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(
            AgentKind::from_str(raw)
                .map_err(|e| ApiError::bad_request(format!("无效的 agent 参数: {e}")))?,
        ),
        None => None,
    };
    let limit = query.limit.unwrap_or(40).clamp(1, 200);

    let user_home = state.config.user_home.clone();
    let account_roots = build_zero_copy_account_roots(&state);
    let account_roots_match = account_roots.clone();
    let mut sessions = tokio::task::spawn_blocking(move || {
        crate::sessions::discover_sessions_with_accounts(
            &user_home,
            &account_roots,
            filter_agent,
            limit,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("会话扫描任务失败: {e}")))?;

    let terminals = state.herdr.list_terminals(true).await.unwrap_or_default();
    if !sessions.is_empty() && !terminals.is_empty() {
        let terminals = enrich_live_terminals(&state.herdr, terminals).await;
        let stored = state.db.list_instances().unwrap_or_default();
        let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
        let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
        for rec in stored {
            by_name.insert(rec.name.clone(), rec.clone());
            if let Some(ref addr) = rec.herdr_address {
                by_addr.insert(addr.clone(), rec);
            }
        }

        let live_terms: Vec<(HerdrTerminal, Option<AgentKind>, String, Option<String>)> = terminals
            .into_iter()
            .filter(|t| t.state.eq_ignore_ascii_case("live") && !is_idle_shell_terminal(t))
            .map(|t| {
                let db_rec = match_indexed_instance_for_terminal(&t, &by_addr, &by_name);
                let ag = resolve_terminal_agent(&t, db_rec);
                let binding_valid = is_terminal_binding_valid(&t, db_rec, ag);
                let effective_db = if binding_valid { db_rec } else { None };
                let inst_profile_name = if binding_valid {
                    // C622：按 profile_id 实时读卡名；卡已删才回落记录/标签旧名。
                    let fallback = effective_db
                        .map(|r| r.profile_name.clone())
                        .or_else(|| t.labels.get("agent_panel.profile_name").cloned())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let pid = effective_db
                        .map(|r| r.profile_id.clone())
                        .or_else(|| t.labels.get("agent_panel.profile_id").cloned());
                    resolve_live_profile_name(Some(&state.db), pid.as_deref(), fallback)
                } else {
                    None
                };
                let display_name = t
                    .name
                    .clone()
                    .or_else(|| effective_db.map(|r| r.name.clone()))
                    .unwrap_or_else(|| t.address.clone());
                (t, ag, display_name, inst_profile_name)
            })
            .collect();

        struct RunningSessionMatch {
            display_name: String,
            address: String,
            lifecycle: Option<String>,
            profile_state: crate::sessions::ProfileMergeState,
        }

        fn record_running_match<K: Eq + std::hash::Hash>(
            map: &mut HashMap<K, RunningSessionMatch>,
            key: K,
            display_name: String,
            address: String,
            lifecycle: Option<String>,
            inst_profile_name: Option<String>,
        ) {
            let incoming = crate::sessions::ProfileMergeState::from_profile_name(
                inst_profile_name.as_deref(),
            );
            match map.get_mut(&key) {
                None => {
                    map.insert(
                        key,
                        RunningSessionMatch {
                            display_name,
                            address,
                            lifecycle,
                            profile_state: incoming,
                        },
                    );
                }
                Some(entry) => {
                    entry.profile_state.merge_state(&incoming);
                }
            }
        }

        let user_home_match = state.config.user_home.clone();
        let (running_by_agent_sid, running_by_sid) = tokio::task::spawn_blocking(move || {
            let mut by_agent_sid: HashMap<(AgentKind, String), RunningSessionMatch> =
                HashMap::new();
            let mut by_sid: HashMap<String, RunningSessionMatch> = HashMap::new();
            // Session ids bound via labels on *other* live terminals: the
            // cwd fallback in per-terminal lookup must exclude them (B6-06).
            let label_sids: Vec<(String, String)> = live_terms
                .iter()
                .filter_map(|(term, _, _, _)| {
                    term.labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                        .map(|sid| (term.address.clone(), sid))
                })
                .collect();
            for (term, ag_opt, display_name, inst_profile_name) in live_terms {
                let lifecycle = extract_codinghub_lifecycle(&term.labels);
                if let Some(ag) = ag_opt {
                    // I-181: hc/revive/rotate launches (or zero-copy isolated HOME) carry
                    // no panel DB/label profile; resolve the owning account from the live
                    // process tree instead of leaving the host-default guess.
                    let inst_profile_name = match inst_profile_name {
                        Some(name) => Some(name),
                        None => crate::sessions::resolve_running_profile_from_proc(
                            FsPath::new("/proc"),
                            &user_home_match,
                            ag,
                            &term,
                            &account_roots_match,
                        ),
                    };
                    let occupied: HashSet<String> = label_sids
                        .iter()
                        .filter(|(addr, _)| addr != &term.address)
                        .map(|(_, sid)| sid.clone())
                        .collect();
                    let sid_opt = resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal_excluding(
                            &user_home_match,
                            ag,
                            &term,
                            &occupied,
                        )
                    });
                    if let Some(sid) = sid_opt {
                        record_running_match(
                            &mut by_agent_sid,
                            (ag, sid),
                            display_name,
                            term.address,
                            lifecycle,
                            inst_profile_name,
                        );
                    }
                } else if !is_shell_binary(&term.argv) {
                    if let Some(sid) = term
                        .labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                    {
                        record_running_match(
                            &mut by_sid,
                            sid,
                            display_name,
                            term.address,
                            lifecycle,
                            inst_profile_name,
                        );
                    }
                }
            }
            (by_agent_sid, by_sid)
        })
        .await
        .map_err(|e| ApiError::internal(format!("匹配运行中会话失败: {e}")))?;

        for s in &mut sessions {
            let agent_match = running_by_agent_sid.get(&(s.agent, s.session_id.clone()));
            let sid_match = running_by_sid.get(&s.session_id);
            if let Some(primary) = agent_match.or(sid_match) {
                s.running_instance_name = Some(primary.display_name.clone());
                s.running_instance_address = Some(primary.address.clone());
                s.lifecycle = primary.lifecycle.clone();

                let mut combined_profile = primary.profile_state.clone();
                if let (Some(_), Some(fallback)) = (agent_match, sid_match) {
                    combined_profile.merge_state(&fallback.profile_state);
                }
                match combined_profile {
                    crate::sessions::ProfileMergeState::Unknown => {}
                    crate::sessions::ProfileMergeState::Single(pname) => {
                        s.profile_name = Some(pname);
                    }
                    crate::sessions::ProfileMergeState::Conflicted => {
                        s.profile_name = None;
                    }
                }
            }
        }
    }

    // D-112 (D-103 修订)：Claude 历史会话归属 `account-api` 或 ApiKey 账号卡时，
    // 同样标记 `resume_uses_native_account = true`（前端点击恢复前提示将改用原生账号额度）。
    for s in &mut sessions {
        if s.agent == AgentKind::Claude && !s.resume_uses_native_account {
            if let Some(pid) = s.profile_id.as_deref() {
                if pid.eq_ignore_ascii_case("account-api")
                    || state
                        .db
                        .get_profile(pid)
                        .ok()
                        .flatten()
                        .is_some_and(|row| row.summary.auth_kind == AuthKind::ApiKey)
                {
                    s.resume_uses_native_account = true;
                }
            }
        }
    }

    // 阶段 134 S2b：与宿主进程判活取并集（与 delete_sessions / restore 共用同一扫描函数）。
    let liveness_home = state.config.user_home.clone();
    let liveness_data_dir = state.config.data_dir.clone();
    let liveness_accounts = build_zero_copy_account_roots(&state);
    let liveness_instances = collect_known_instance_dirs(&state);
    let liveness_proc_root = resolve_liveness_proc_root();
    let host_liveness = tokio::task::spawn_blocking(move || {
        let cfg = crate::liveness::load_trash_config(&liveness_data_dir);
        let report = crate::liveness::scan_host_liveness(
            &liveness_proc_root,
            &liveness_home,
            &liveness_accounts,
            &liveness_instances,
        );
        (cfg, report)
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行宿主进程判活失败: {e}")))?;

    let (trash_cfg, report_res) = host_liveness;
    let now = Utc::now();
    match report_res {
        Ok(report) => {
            for s in &mut sessions {
                if s.running_instance_name.is_some() || s.running_instance_address.is_some() {
                    continue;
                }
                if let Some(hit) = report.check_session_live(
                    s.agent,
                    &s.session_id,
                    Some(&s.cwd),
                    Some(&s.updated_at),
                    now,
                    trash_cfg.fallback_recent_write_minutes,
                ) {
                    s.running_instance_name = Some(format!("host-pid-{}", hit.pid));
                    s.running_instance_address = Some(hit.basis);
                }
            }
        }
        Err(_) => {
            // Fail-Closed：宿主进程判活不可用时保守标活，避免前端误允许删除。
            for s in &mut sessions {
                if s.running_instance_name.is_none() && s.running_instance_address.is_none() {
                    s.running_instance_name = Some("host-liveness-unavailable".to_string());
                    s.running_instance_address = Some("fail-closed".to_string());
                }
            }
        }
    }

    // C622：历史/运行会话按 profile_id 实时刷新卡名（卡已删保留旧名）；
    // 纯读后处理，绝不回写会话/实例记录。
    refresh_session_profile_names_live(&mut sessions, &state.db);

    Ok(Json(sessions))
}

pub(super) fn ensure_host_liveness_safe_for_mutation(
    report: &crate::liveness::HostLivenessReport,
    action: &str,
) -> std::result::Result<(), ApiError> {
    if report.has_scan_warnings() {
        return Err(ApiError::service_unavailable(format!(
            "宿主进程判活存在不可读进程告警，已拒绝{action}（Fail-Closed）: {}",
            report.scan_warnings.join("; ")
        )));
    }
    Ok(())
}

pub(super) fn resolve_liveness_proc_root() -> PathBuf {
    std::env::var_os("CODINGHUB_LIVENESS_PROC_ROOT")
        .and_then(|v| {
            let s = v.to_string_lossy();
            let t = s.trim();
            (!t.is_empty()).then(|| PathBuf::from(t))
        })
        .unwrap_or_else(|| PathBuf::from("/proc"))
}

pub(super) fn collect_known_instance_dirs(state: &AppState) -> Vec<PathBuf> {
    let mut instance_dirs: Vec<PathBuf> = state
        .db
        .list_instances()
        .unwrap_or_default()
        .iter()
        .map(|rec| rec.profile_dir.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if let Ok(entries) = std::fs::read_dir(state.config.instances_dir()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                instance_dirs.push(path);
            }
        }
    }
    instance_dirs
}

pub async fn delete_sessions(
    State(state): State<AppState>,
    Json(req): Json<DeleteSessionsRequest>,
) -> Result<Json<DeleteSessionsResponse>, ApiError> {
    if req.items.is_empty() {
        return Err(ApiError::bad_request("请选择至少一条要删除的历史会话"));
    }
    if req.items.len() > 100 {
        return Err(ApiError::bad_request("单次最多批量删除 100 条历史会话"));
    }

    let mut deduped: Vec<(AgentKind, String)> = Vec::with_capacity(req.items.len());
    for item in req.items {
        if !crate::sessions::supports_session_resume(item.agent) {
            return Err(ApiError::bad_request(format!(
                "平台 {} 暂不支持历史会话删除",
                item.agent
            )));
        }
        let sid = crate::sessions::validate_session_id(&item.session_id)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;
        let key = (item.agent, sid);
        if !deduped.contains(&key) {
            deduped.push(key);
        }
    }

    // Build live running session map to guard against deleting active conversations
    let mut running_by_agent_sid: HashMap<
        (AgentKind, String),
        (String, String, BTreeMap<String, String>),
    > = HashMap::new();
    // B5-10 fail-closed: when the live-terminal listing cannot be obtained
    // we cannot prove a target session is not running, so refuse with 503
    // instead of deleting blind.
    let terminals = state
        .herdr
        .list_terminals(true)
        .await
        .map_err(|e| {
            ApiError::service_unavailable(format!(
                "无法查询活跃终端列表，已拒绝删除（Fail-Closed）: {e}"
            ))
        })?;
    if !terminals.is_empty() {
        let terminals = enrich_live_terminals(&state.herdr, terminals).await;
        let stored = state.db.list_instances().unwrap_or_default();
        let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
        let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
        for rec in stored {
            by_name.insert(rec.name.clone(), rec.clone());
            if let Some(ref addr) = rec.herdr_address {
                by_addr.insert(addr.clone(), rec);
            }
        }
        let user_home_match = state.config.user_home.clone();
        running_by_agent_sid = tokio::task::spawn_blocking(move || {
            let mut map: HashMap<(AgentKind, String), (String, String, BTreeMap<String, String>)> =
                HashMap::new();
            // Label-bound session ids of other terminals, excluded from the
            // cwd fallback of each per-terminal lookup (B6-06).
            let label_sids: Vec<(String, String)> = terminals
                .iter()
                .filter_map(|term| {
                    term.labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                        .map(|sid| (term.address.clone(), sid))
                })
                .collect();
            for term in terminals {
                if !term.state.eq_ignore_ascii_case("live") {
                    continue;
                }
                let db_rec = match_indexed_instance_for_terminal(&term, &by_addr, &by_name);
                let label_sid = term
                    .labels
                    .get("agent_panel.session_id")
                    .and_then(|s| crate::sessions::validate_session_id(s).ok());
                let idle = is_idle_shell_terminal(&term);
                if idle && label_sid.is_none() {
                    continue;
                }
                // B5-10 fallback protection: a live terminal carrying an
                // explicit `agent_panel.session_id` label protects that
                // session even when agent resolution via argv/status fails.
                let ag_opt = resolve_terminal_agent(&term, db_rec).or_else(|| {
                    term.labels
                        .get("agent_panel.agent")
                        .and_then(|s| AgentKind::from_str(s).ok())
                        .or_else(|| db_rec.map(|r| r.agent))
                });
                let Some(ag) = ag_opt else {
                    continue;
                };
                let occupied: HashSet<String> = label_sids
                    .iter()
                    .filter(|(addr, _)| addr != &term.address)
                    .map(|(_, sid)| sid.clone())
                    .collect();
                let sid_opt = if idle {
                    label_sid.clone()
                } else {
                    resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal_excluding(
                            &user_home_match,
                            ag,
                            &term,
                            &occupied,
                        )
                    })
                };
                if let Some(sid) = sid_opt {
                    let display_name = term
                        .name
                        .clone()
                        .or_else(|| db_rec.map(|r| r.name.clone()))
                        .unwrap_or_else(|| term.address.clone());
                    map.entry((ag, sid)).or_insert((
                        display_name,
                        term.address,
                        term.labels.clone(),
                    ));
                }
            }
            map
        })
        .await
        .map_err(|e| ApiError::internal(format!("检查运行中会话失败: {e}")))?;
    }

    // 会话新生防撞硬门禁：命中正在 rotating / rotating_blocked 的会话一律 409 拒删
    for (agent, sid) in &deduped {
        if let Some((name, addr, labels)) = running_by_agent_sid.get(&(*agent, sid.clone())) {
            if let Err(err) = guard_lifecycle(labels, false) {
                return Err(ApiError::conflict(format!(
                    "会话「{sid}」正在终端「{name} ({addr})」中：{}",
                    err.message
                )));
            }
        }
    }

    // For single-item delete, fail fast with 409 Conflict if the target is live
    if deduped.len() == 1 {
        let (agent, sid) = &deduped[0];
        if let Some((name, addr, _)) = running_by_agent_sid.get(&(*agent, sid.clone())) {
            return Err(ApiError::conflict(format!(
                "会话「{sid}」当前正在终端「{name} ({addr})」中运行，请先终止对应终端后再彻底删除"
            )));
        }
    }

    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    // B6-03: sweep zero-copy secondary roots and isolated instance dirs in
    // addition to the host roots when deleting on disk.
    let account_roots = build_zero_copy_account_roots(&state);
    let instance_dirs = collect_known_instance_dirs(&state);

    // 阶段 134 S2b：宿主进程判活（Fail-Closed，与 herdr 判活取并集）
    let proc_root = resolve_liveness_proc_root();
    let liveness_home = user_home.clone();
    let liveness_data_dir = data_dir.clone();
    let liveness_accounts = account_roots.clone();
    let liveness_instances = instance_dirs.clone();
    let (trash_cfg, host_liveness, discovered_meta) = tokio::task::spawn_blocking(move || {
        let cfg = crate::liveness::load_trash_config(&liveness_data_dir);
        let report = crate::liveness::scan_host_liveness(
            &proc_root,
            &liveness_home,
            &liveness_accounts,
            &liveness_instances,
        )?;
        let discovered = crate::sessions::discover_sessions_with_accounts(
            &liveness_home,
            &liveness_accounts,
            None,
            500,
        );
        let mut meta_map: HashMap<(AgentKind, String), (String, String, String)> = HashMap::new();
        for s in discovered {
            meta_map.insert((s.agent, s.session_id), (s.title, s.cwd, s.updated_at));
        }
        Ok::<_, anyhow::Error>((cfg, report, meta_map))
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行宿主进程判活任务失败: {e}")))?
    .map_err(|e| {
        ApiError::service_unavailable(format!("宿主进程判活失败，已拒绝删除（Fail-Closed）: {e}"))
    })?;

    ensure_host_liveness_safe_for_mutation(&host_liveness, "删除")?;

    let now = Utc::now();
    for (agent, sid) in &deduped {
        if running_by_agent_sid.contains_key(&(*agent, sid.clone())) {
            continue;
        }
        let meta = discovered_meta.get(&(*agent, sid.clone()));
        let cwd_opt = meta.map(|(_, c, _)| c.as_str());
        let upd_opt = meta.map(|(_, _, u)| u.as_str());
        if let Some(hit) = host_liveness.check_session_live(
            *agent,
            sid,
            cwd_opt,
            upd_opt,
            now,
            trash_cfg.fallback_recent_write_minutes,
        ) {
            running_by_agent_sid.insert(
                (*agent, sid.clone()),
                (
                    format!("host-pid-{}", hit.pid),
                    hit.basis,
                    BTreeMap::new(),
                ),
            );
        }
    }

    // For single-item delete, re-check 409 Conflict after host liveness union
    if deduped.len() == 1 {
        let (agent, sid) = &deduped[0];
        if let Some((name, addr, _)) = running_by_agent_sid.get(&(*agent, sid.clone())) {
            return Err(ApiError::conflict(format!(
                "会话「{sid}」当前正在终端「{name} ({addr})」中运行，请先终止对应终端后再删除"
            )));
        }
    }

    let trash_root = crate::sessions::resolve_trash_sessions_root(&data_dir, &user_home);
    let results = tokio::task::spawn_blocking(move || {
        let _ = crate::sessions::purge_expired_trash(&trash_root, now);
        let mut out = Vec::with_capacity(deduped.len());
        for (agent, sid) in deduped {
            if let Some((name, addr, _)) = running_by_agent_sid.get(&(agent, sid.clone())) {
                out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: false,
                    removed_count: 0,
                    skipped_running: true,
                    error: Some(format!("正在终端 {name} ({addr}) 中运行，已跳过保护")),
                });
                continue;
            }
            let (title, cwd) = discovered_meta
                .get(&(agent, sid.clone()))
                .map(|(t, c, _)| (t.as_str(), c.as_str()))
                .unwrap_or(("", ""));
            match crate::sessions::move_session_to_trash_with_roots(
                &trash_root,
                &trash_cfg,
                &user_home,
                agent,
                &sid,
                title,
                cwd,
                &account_roots,
                &instance_dirs,
                now,
            ) {
                Ok(removed_count) => out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: true,
                    removed_count,
                    skipped_running: false,
                    error: None,
                }),
                Err(err) => out.push(DeleteSessionItemResult {
                    agent,
                    session_id: sid,
                    deleted: false,
                    removed_count: 0,
                    skipped_running: false,
                    error: Some(err.to_string()),
                }),
            }
        }
        out
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行会话删除任务失败: {e}")))?;

    let deleted_count = results.iter().filter(|r| r.deleted).count();
    let skipped_running_count = results.iter().filter(|r| r.skipped_running).count();
    let failed_count = results
        .iter()
        .filter(|r| !r.deleted && !r.skipped_running)
        .count();

    Ok(Json(DeleteSessionsResponse {
        deleted_count,
        failed_count,
        skipped_running_count,
        results,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashActionRequest {
    pub agent: AgentKind,
    pub session_id: String,
    #[serde(default)]
    pub trash_id: Option<String>,
}

/// 阶段 134 S2b：`GET /api/v1/sessions/trash` —— 顺带清理到期项并列出回收站会话。
pub async fn list_trashed_sessions(
    State(state): State<AppState>,
) -> Result<Json<Vec<crate::sessions::TrashEntryManifest>>, ApiError> {
    let trash_root =
        crate::sessions::resolve_trash_sessions_root(&state.config.data_dir, &state.config.user_home);
    let now = Utc::now();
    let entries = tokio::task::spawn_blocking(move || {
        let _ = crate::sessions::purge_expired_trash(&trash_root, now);
        crate::sessions::list_trashed_sessions(&trash_root)
    })
    .await
    .map_err(|e| ApiError::internal(format!("读取回收站失败: {e}")))?;
    Ok(Json(entries))
}

/// 阶段 134 S2b：`POST /api/v1/sessions/trash/restore` —— 恢复前先判活（herdr ∪ 宿主进程，Fail-Closed），
/// 原路径已存在同名文件同样 409 拒绝。
pub async fn restore_trashed_session(
    State(state): State<AppState>,
    Json(req): Json<TrashActionRequest>,
) -> Result<Json<crate::sessions::TrashEntryManifest>, ApiError> {
    let sid = crate::sessions::validate_session_id(&req.session_id)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    // 恢复前判活 1：herdr 终端检查（Fail-Closed）
    let terminals = state.herdr.list_terminals(true).await.map_err(|e| {
        ApiError::service_unavailable(format!("无法查询活跃终端列表，已拒绝恢复（Fail-Closed）: {e}"))
    })?;
    if !terminals.is_empty() {
        let terminals = enrich_live_terminals(&state.herdr, terminals).await;
        let stored = state.db.list_instances().unwrap_or_default();
        let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
        let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
        for rec in stored {
            by_name.insert(rec.name.clone(), rec.clone());
            if let Some(ref addr) = rec.herdr_address {
                by_addr.insert(addr.clone(), rec);
            }
        }
        let user_home_match = state.config.user_home.clone();
        let target_agent = req.agent;
        let target_sid = sid.clone();
        let herdr_hit = tokio::task::spawn_blocking(move || {
            for term in terminals {
                if !term.state.eq_ignore_ascii_case("live") {
                    continue;
                }
                let db_rec = match_indexed_instance_for_terminal(&term, &by_addr, &by_name);
                let label_sid = term
                    .labels
                    .get("agent_panel.session_id")
                    .and_then(|s| crate::sessions::validate_session_id(s).ok());
                let idle = is_idle_shell_terminal(&term);
                if idle && label_sid.is_none() {
                    continue;
                }
                let ag_opt = resolve_terminal_agent(&term, db_rec).or_else(|| {
                    term.labels
                        .get("agent_panel.agent")
                        .and_then(|s| AgentKind::from_str(s).ok())
                        .or_else(|| db_rec.map(|r| r.agent))
                });
                let Some(ag) = ag_opt else { continue; };
                if ag != target_agent {
                    continue;
                }
                let matched_sid = if idle {
                    label_sid
                } else {
                    resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal_excluding(
                            &user_home_match,
                            ag,
                            &term,
                            &HashSet::new(),
                        )
                    })
                };
                if matched_sid.as_deref() == Some(target_sid.as_str()) {
                    return Some((
                        term.name.unwrap_or_else(|| term.address.clone()),
                        term.address,
                    ));
                }
            }
            None
        })
        .await
        .map_err(|e| ApiError::internal(format!("检查活跃终端失败: {e}")))?;
        if let Some((name, addr)) = herdr_hit {
            return Err(ApiError::conflict(format!(
                "会话「{sid}」当前正在终端「{name} ({addr})」中运行，已拒绝从回收站恢复"
            )));
        }
    }

    // 恢复前判活 2：宿主进程判活（Fail-Closed）
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    let account_roots = build_zero_copy_account_roots(&state);
    let instance_dirs = collect_known_instance_dirs(&state);
    let proc_root = resolve_liveness_proc_root();
    let trash_root = crate::sessions::resolve_trash_sessions_root(&data_dir, &user_home);
    let trash_id = req.trash_id.clone();
    let agent = req.agent;
    let now = Utc::now();

    let restored = tokio::task::spawn_blocking(move || {
        let cfg = crate::liveness::load_trash_config(&data_dir);
        let report = crate::liveness::scan_host_liveness(
            &proc_root,
            &user_home,
            &account_roots,
            &instance_dirs,
        )
        .map_err(|e| {
            ApiError::service_unavailable(format!(
                "宿主进程判活失败，已拒绝恢复（Fail-Closed）: {e}"
            ))
        })?;
        ensure_host_liveness_safe_for_mutation(&report, "恢复")?;
        // 查该回收站条目以获取原 cwd（供 Fail-Closed 不可读 fd 检查使用）
        let listed = crate::sessions::list_trashed_sessions(&trash_root);
        let entry_cwd = listed
            .iter()
            .find(|m| m.agent == agent && m.session_id == sid)
            .map(|m| m.cwd.clone());
        if let Some(hit) = report.check_session_live(
            agent,
            &sid,
            entry_cwd.as_deref(),
            None,
            now,
            cfg.fallback_recent_write_minutes,
        ) {
            return Err(ApiError::conflict(format!(
                "会话「{sid}」当前已有宿主活进程（pid={}，{}），已拒绝从回收站恢复",
                hit.pid, hit.basis
            )));
        }
        crate::sessions::restore_trashed_session(&trash_root, agent, &sid, trash_id.as_deref())
            .map_err(|err| match err {
                crate::sessions::TrashRestoreError::NotFound(m) => ApiError::not_found(m),
                crate::sessions::TrashRestoreError::Conflict(m) => ApiError::conflict(m),
                crate::sessions::TrashRestoreError::Internal(e) => {
                    ApiError::internal(format!("恢复回收站会话失败: {e}"))
                }
            })
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行回收站恢复任务失败: {e}")))??;

    Ok(Json(restored))
}

/// 阶段 134 S2b：`POST /api/v1/sessions/trash/purge` —— 彻底删除回收站中的单条会话。
pub async fn purge_trashed_session(
    State(state): State<AppState>,
    Json(req): Json<TrashActionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = crate::sessions::validate_session_id(&req.session_id)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let trash_root =
        crate::sessions::resolve_trash_sessions_root(&state.config.data_dir, &state.config.user_home);
    let agent = req.agent;
    let trash_id = req.trash_id.clone();
    let purged = tokio::task::spawn_blocking(move || {
        crate::sessions::purge_trashed_session(&trash_root, agent, &sid, trash_id.as_deref())
    })
    .await
    .map_err(|e| ApiError::internal(format!("执行回收站彻底删除失败: {e}")))?
    .map_err(|e| ApiError::internal(format!("回收站彻底删除失败: {e}")))?;

    if !purged {
        return Err(ApiError::not_found(format!(
            "回收站中未找到会话 {} ({})",
            req.session_id, req.agent
        )));
    }
    Ok(Json(serde_json::json!({ "ok": true, "purged": true })))
}

pub async fn resume_session(
    State(state): State<AppState>,
    Json(req): Json<ResumeSessionRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    if !crate::sessions::supports_session_resume_from_config(&state.config, req.agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 暂不支持原生会话恢复",
            req.agent
        )));
    }
    let session_id = crate::sessions::validate_session_id(&req.session_id)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let cwd_trimmed = req.cwd.trim();
    if cwd_trimmed.is_empty() {
        return Err(ApiError::bad_request("工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(cwd_trimmed);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    let profile_id_opt = req
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // D-112：已彻底取消历史会话「选鉴权恢复」，非空且非宿主原生的 profileId 一律 400 拒绝。
    if let Some(pid) = profile_id_opt {
        if !is_native_profile_id(req.agent, pid) {
            return Err(ApiError::bad_request(
                "已取消选鉴权恢复，历史会话统一以原生环境恢复",
            ));
        }
    }

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, req.agent, &session_id, None).await
    {
        // 会话新生防撞硬门禁：目标会话正在新生中（rotating/rotating_blocked）一律拒止恢复
        guard_lifecycle(&running_labels, false)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在终端「{running_name} ({running_addr})」中运行，请直接在该终端上操作，避免双终端同时打开同一会话"
        )));
    }

    let raw_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let short_id: String = session_id.chars().take(8).collect();
            format!("{}-r-{}", req.agent.as_str(), short_id)
        });
    let instance_name =
        sanitize_instance_name(&raw_name).map_err(|e| ApiError::bad_request(e.to_string()))?;

    // D-112：历史死会话恢复一律只传宿主原生环境，剥离任何模型/思考等级/effort 覆盖参数。
    let user_extra_args = strip_model_and_effort_extra_args(&req.extra_args.unwrap_or_default());

    // T140/C656 #1 + R1 #2：无 profileId 恢复旧副本门禁
    let mut resume_old_copy_dirs: Vec<PathBuf> = Vec::new();
    if let Some(rec) = state.db.get_instance(&instance_name).ok().flatten() {
        let trimmed = rec.profile_dir.trim().to_string();
        if !trimmed.is_empty() {
            resume_old_copy_dirs.push(PathBuf::from(trimmed));
        }
    }
    let instances_dir_candidate = state.config.instances_dir().join(&instance_name);
    if !resume_old_copy_dirs.contains(&instances_dir_candidate) {
        resume_old_copy_dirs.push(instances_dir_candidate);
    }
    let instances_root = state.config.instances_dir();
    check_native_old_copy_sessions_conflict_for_dirs(
        req.agent,
        &state.config.user_home,
        &resume_old_copy_dirs,
        Some(&instances_root),
        &session_id,
    )?;

    // D-112 (H02 / AT-D112-V5-05)：Codex 第三方 API 历史会话一律零写盘返回 409 Conflict
    // （取消 host_default_exempt 例外，严格一刀切）。
    if req.agent == AgentKind::Codex {
        let roots = [
            state.config.instances_dir().join(&instance_name),
            state.config.agent_api_shared_dir(AgentKind::Codex),
            state.config.user_home.join(".codex"),
        ];
        if let Some(provider) = read_codex_session_model_provider_in_roots(&session_id, &roots) {
            if !provider.eq_ignore_ascii_case("openai") {
                return Err(ApiError::conflict(
                    "Codex 第三方 API 历史会话不支持恢复",
                ));
            }
        }
    }

    let mut resume_argv = crate::sessions::wrap_pane_launch_argv_from_config(
        &state.config,
        req.agent,
        crate::sessions::build_resume_argv_from_config(
            &state.config,
            req.agent,
            &session_id,
            req.full_access,
            &user_extra_args,
        )
        .map_err(|e| ApiError::bad_request(e.to_string()))?,
    );
    let custom_name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_instance_name)
        .transpose()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;

    let mut pane_env = crate::sessions::codex_pane_env_from_config(&state.config, req.agent);
    // I-188：宿主默认恢复走 shell 命令路径，Antigravity 显式剥 ssh 变量。
    append_antigravity_host_default_ssh_strip(req.agent, &mut pane_env);
    // 092 S8 panel 路径：宿主默认恢复接入邮局基础通道注入。
    apply_panel_mail_inject_to_launch_env_list(
        &state.config,
        req.agent,
        &instance_name,
        &cwd_path,
        &mut resume_argv,
        &mut pane_env,
    )
    .await;
    let cmd = build_host_default_shell_cmd_for_agent(
        &state.config.user_home,
        req.agent,
        &cwd_path,
        &pane_env,
        &resume_argv,
    );
    // T140/C656 #3：四家原生恢复命令前追加条件剥离（其他 agent 逐字节不变）。
    let cmd = prepend_native_conditional_strip(cmd, req.agent, &state.config.data_dir);

    let mut labels = BTreeMap::new();
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());
    sync_antigravity_preserved_home_label(
        req.agent,
        Some(&state.config.user_home),
        &mut labels,
    );
    let user_home = &state.config.user_home;
    if let Some(space) = find_herdr_space_for_cwd(&state.herdr, &cwd_path, user_home).await {
        labels.insert("herdr.space".to_string(), space);
    }

    let term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec!["/bin/bash".to_string()],
            cwd: cwd_path.display().to_string(),
            name: custom_name,
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    wait_for_fresh_bash_ready(&state.herdr, &term.address).await;
    if let Err(err) = state
        .herdr
        .send_text(&term.address, &wrap_shell_reset_command(&cmd))
        .await
    {
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &term.address, true).await;
        if cleanup_failed {
            return Err(ApiError::internal(format!(
                "向新建空壳终端 {} 注入宿主默认启动命令失败，清理失败，终端 {} 仍残留，请手动清理: {err}",
                term.address, term.address
            )));
        }
        return Err(ApiError::internal(format!(
            "向新建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端: {err}",
            term.address
        )));
    }

    // I-137: briefly check post-launch status to catch immediate crashes / bad CLI flags
    // while gracefully tolerating mocked or unavailable `terminal.get` in unit tests.
    let fast_exit_details = if term.state.eq_ignore_ascii_case("finished") {
        state
            .herdr
            .get_terminal_details(&term.address)
            .await
            .ok()
            .or_else(|| {
                Some(crate::herdr::HerdrTerminalDetails {
                    terminal: term.clone(),
                    exit_code: None,
                    signal: None,
                    reason: None,
                })
            })
    } else {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        match state.herdr.get_terminal_details(&term.address).await {
            Ok(details) if details.terminal.state.eq_ignore_ascii_case("finished") => {
                Some(details)
            }
            _ => None,
        }
    };
    if let Some(details) = fast_exit_details {
        let screen_text = state
            .herdr
            .read_screen(&term.address, 40)
            .await
            .ok()
            .map(|r| r.text);
        let cleanup_failed =
            terminal_cleanup_failed(&state.herdr, &term.address, false).await;
        let _ = state.db.delete_instance(&instance_name);
        return Err(ApiError::bad_request(append_cleanup_failure_note(
            format_fast_exit_error(req.agent, &details, screen_text.as_deref()),
            &term.address,
            cleanup_failed,
        )));
    }

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        wait_for_agent_before_initial_prompt(&state.herdr, &term.address).await;
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let db_cleanup_res = state
        .db
        .delete_stale_instance_by_name(&instance_name, &term.address)
        .and_then(|_| {
            if let Some(ref tname) = term.name {
                if tname != &instance_name {
                    state
                        .db
                        .delete_stale_instance_by_name(tname, &term.address)?;
                }
            }
            Ok(())
        });
    if let Err(err) = db_cleanup_res {
        return Err(cleanup_new_terminal_and_format_db_error(
            &state.herdr,
            &term.address,
            "清理同名旧实例记录失败",
            &err,
        )
        .await);
    }

    let mut view = build_instance_view(&term, None, Some(&state.db));
    view.agent = Some(req.agent);
    view.session_id = Some(session_id);
    view.managed_by_panel = false;
    view.reused_shell = Some(false);
    Ok((StatusCode::CREATED, Json(view)))
}

/// D-112：剥离 `extra_args` 中的模型与思考等级/effort 覆盖参数，保证历史恢复只传环境。
pub(super) fn strip_model_and_effort_extra_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let trimmed = arg.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "-m" | "--model"
                | "--effort"
                | "--thinking"
                | "--thinking-level"
                | "--reasoning-effort"
                | "--subagent-model"
        ) {
            skip_next = true;
            continue;
        }
        if lower.starts_with("--model=")
            || lower.starts_with("--effort=")
            || lower.starts_with("--thinking=")
            || lower.starts_with("--thinking-level=")
            || lower.starts_with("--reasoning-effort=")
            || lower.starts_with("--subagent-model=")
        {
            continue;
        }
        if lower == "-c" || lower == "--config" {
            // Check next token in a separate peek? Simpler: handle below via index loop.
            out.push(arg.clone());
            continue;
        }
        out.push(arg.clone());
    }
    // Second pass: remove `-c model=...` / `-c model_reasoning_effort=...` pairs
    let mut final_out = Vec::with_capacity(out.len());
    let mut i = 0;
    while i < out.len() {
        let lower = out[i].trim().to_ascii_lowercase();
        if (lower == "-c" || lower == "--config") && i + 1 < out.len() {
            let next_lower = out[i + 1].trim().to_ascii_lowercase();
            if next_lower.starts_with("model=")
                || next_lower.starts_with("model_reasoning_effort=")
                || next_lower.starts_with("reasoning_effort=")
            {
                i += 2;
                continue;
            }
        }
        final_out.push(out[i].clone());
        i += 1;
    }
    final_out
}
