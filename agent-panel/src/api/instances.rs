use super::profiles::{apply_runtime_settings_overlay_to_api_view, decrypt_row_payload};
use super::{ApiError, AppState};
use crate::herdr::{
    encode_frame, env_to_btree, read_frame, sanitize_instance_name, HerdrClient, HerdrError,
    HerdrTerminal, RunTerminalParams, KIND_CLOSE, KIND_CREDIT, KIND_DATA, KIND_FOCUS, KIND_RESIZE,
};
use crate::models::{
    AgentKind, AuthKind, DiscoveredSession, InstanceView, LaunchInstanceRequest,
    RestartInstanceRequest, ResumeSessionRequest, StoredInstanceRecord,
    SwitchInstanceProfileRequest,
};
use crate::providers::provider_for;
use anyhow::{bail, Result};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    http::StatusCode,
    response::Response,
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::str::FromStr;
use tokio::io::AsyncWriteExt;

// D-015 / I-045：实例托管标记——启动时把实例目录注入进程环境，
// `env_bytes_match_profile_dir` 据此把换号后 HOME 指向账号目录的进程
// 仍可靠识别为该实例的托管进程。
pub(crate) const INSTANCE_DIR_MARKER_ENV: &str = "AGENT_PANEL_INSTANCE_DIR";

fn inject_instance_marker(env_map: &mut HashMap<String, String>, instance_dir: &FsPath) {
    env_map.insert(
        INSTANCE_DIR_MARKER_ENV.to_string(),
        instance_dir.display().to_string(),
    );
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListInstancesQuery {
    pub only_managed: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListSessionsQuery {
    pub agent: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct ScreenQuery {
    pub lines: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SendTextBody {
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct SendKeysBody {
    pub keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteInstanceQuery {
    #[serde(alias = "cleanup_dir")]
    pub cleanup_dir: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionTarget {
    pub agent: AgentKind,
    pub session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionsRequest {
    pub items: Vec<DeleteSessionTarget>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionItemResult {
    pub agent: AgentKind,
    pub session_id: String,
    pub deleted: bool,
    pub removed_count: usize,
    pub skipped_running: bool,
    pub error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteSessionsResponse {
    pub deleted_count: usize,
    pub failed_count: usize,
    pub skipped_running_count: usize,
    pub results: Vec<DeleteSessionItemResult>,
}

#[derive(Debug, Deserialize)]
pub struct WsTerminalQuery {
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

pub async fn ws_terminal(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<WsTerminalQuery>,
) -> Response {
    let cols = query.cols.unwrap_or(100).clamp(20, 400);
    let rows = query.rows.unwrap_or(30).clamp(8, 150);
    ws.on_upgrade(move |socket| handle_ws_terminal(socket, state, target, cols, rows))
}

async fn handle_ws_terminal(
    mut socket: WebSocket,
    state: AppState,
    target: String,
    cols: u16,
    rows: u16,
) {
    let mut attach = match state.herdr.attach_framed(&target, cols, rows, 2000).await {
        Ok(stream) => stream,
        Err(e) => {
            let _ = socket
                .send(Message::Text(
                    json!({ "type": "error", "message": e.to_string() })
                        .to_string()
                        .into(),
                ))
                .await;
            let _ = socket.send(Message::Close(None)).await;
            return;
        }
    };

    let channel = attach.channel;
    if socket
        .send(Message::Text(
            json!({ "type": "connected", "channel": channel, "target": target })
                .to_string()
                .into(),
        ))
        .await
        .is_err()
    {
        let _ = attach
            .writer
            .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
            .await;
        let _ = attach.writer.flush().await;
        return;
    }

    for (ch, kind, payload) in attach.early_frames {
        if ch != channel {
            continue;
        }
        match kind {
            KIND_DATA => {
                let len = payload.len() as u32;
                if socket.send(Message::Binary(payload.into())).await.is_err() {
                    let _ = attach
                        .writer
                        .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
                        .await;
                    let _ = attach.writer.flush().await;
                    return;
                }
                if attach
                    .writer
                    .write_all(&encode_frame(channel, KIND_CREDIT, &len.to_le_bytes()))
                    .await
                    .is_err()
                    || attach.writer.flush().await.is_err()
                {
                    return;
                }
            }
            KIND_CLOSE => {
                let reason = parse_close_reason(&payload);
                let _ = socket
                    .send(Message::Text(
                        json!({ "type": "closed", "reason": reason })
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = socket.send(Message::Close(None)).await;
                return;
            }
            _ => {}
        }
    }

    loop {
        tokio::select! {
            frame_res = read_frame(&mut attach.reader) => {
                match frame_res {
                    Ok(Some((ch, kind, payload))) if ch == channel => {
                        match kind {
                            KIND_DATA => {
                                let len = payload.len() as u32;
                                if socket.send(Message::Binary(payload.into())).await.is_err() {
                                    break;
                                }
                                if attach
                                    .writer
                                    .write_all(&encode_frame(channel, KIND_CREDIT, &len.to_le_bytes()))
                                    .await
                                    .is_err()
                                    || attach.writer.flush().await.is_err()
                                {
                                    break;
                                }
                            }
                            KIND_CLOSE => {
                                let reason = parse_close_reason(&payload);
                                let _ = socket
                                    .send(Message::Text(
                                        json!({ "type": "closed", "reason": reason })
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            ws_msg = socket.recv() => {
                match ws_msg {
                    Some(Ok(Message::Binary(data))) => {
                        if attach
                            .writer
                            .write_all(&encode_frame(channel, KIND_DATA, &data))
                            .await
                            .is_err()
                            || attach.writer.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        let frame_to_send = parse_ws_text_command(&text);
                        if let Some((kind, payload)) = frame_to_send {
                            if attach
                                .writer
                                .write_all(&encode_frame(channel, kind, &payload))
                                .await
                                .is_err()
                                || attach.writer.flush().await.is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(p))) => {
                        if socket.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }

    let _ = attach
        .writer
        .write_all(&encode_frame(channel, KIND_CLOSE, &[]))
        .await;
    let _ = attach.writer.flush().await;
}

fn parse_close_reason(payload: &[u8]) -> Value {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v.get("reason").cloned())
        .unwrap_or(Value::Null)
}

fn parse_ws_text_command(text: &str) -> Option<(u8, Vec<u8>)> {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(kind) = val.get("type").and_then(Value::as_str) {
            match kind {
                "input" => {
                    let data = val.get("data").and_then(Value::as_str).unwrap_or("");
                    return (!data.is_empty()).then(|| (KIND_DATA, data.as_bytes().to_vec()));
                }
                "resize" => {
                    if let (Some(c), Some(r)) = (
                        val.get("cols").and_then(Value::as_u64),
                        val.get("rows").and_then(Value::as_u64),
                    ) {
                        let cols = (c.clamp(20, 400)) as u16;
                        let rows = (r.clamp(8, 150)) as u16;
                        let mut buf = [0u8; 4];
                        buf[0..2].copy_from_slice(&cols.to_le_bytes());
                        buf[2..4].copy_from_slice(&rows.to_le_bytes());
                        return Some((KIND_RESIZE, buf.to_vec()));
                    }
                    return None;
                }
                "focus" => {
                    let focused = val.get("focused").and_then(Value::as_bool).unwrap_or(true);
                    return Some((KIND_FOCUS, vec![if focused { 1 } else { 0 }]));
                }
                _ => {}
            }
        }
    }
    Some((KIND_DATA, text.as_bytes().to_vec()))
}

/// 从 herdr 终端标签提取会话新生（rotate）对外状态：仅认可 `codinghub.lifecycle`
/// 的 `rotating` 与 `rotating_blocked` 两个值，其余取值一律视为无状态（正常态）。
pub(crate) fn extract_codinghub_lifecycle(labels: &BTreeMap<String, String>) -> Option<String> {
    let raw = labels
        .get("codinghub.lifecycle")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;
    (raw == "rotating" || raw == "rotating_blocked").then(|| raw.to_string())
}

/// 会话新生（rotate）并发防撞硬门禁：`rotating` 一律拒止；`rotating_blocked`
/// 仅在 `allow_blocked_restart == true`（「重启会话」拉活老进程）时放行，
/// 其余操作一律返回 HTTP 409 Conflict（清晰中文说明）。
fn guard_lifecycle(
    labels: &BTreeMap<String, String>,
    allow_blocked_restart: bool,
) -> Result<(), ApiError> {
    let Some(lifecycle) = extract_codinghub_lifecycle(labels) else {
        return Ok(());
    };
    if lifecycle == "rotating_blocked" && allow_blocked_restart {
        // rotating_blocked 放行「重启会话」：仅负责拉活老进程，不擅自篡改新生状态，
        // 交由 human 决策下一步
        return Ok(());
    }
    let msg = if lifecycle == "rotating" {
        "目标终端正处于会话新生（rotating）过程中，为防并发冲突已拒止换号/恢复/删除/重启等操作；请等待新会话接棒完成或由 human 解除后再试"
    } else {
        "目标终端处于会话新生阻塞（rotating_blocked）状态，已拒止换号/恢复/删除等操作；仅「重启会话」允许放行拉活老进程，请由 human/leader 介入解除后再试"
    };
    Err(ApiError::conflict(msg))
}

/// I-076：单卡隔离换号/选鉴权恢复不可用硬禁表（与前端
/// `web/src/constants/agents.ts` 的 ISOLATED_SWITCH_DENY_AGENTS 同源）：多厂商
/// 并存防呆，这些平台前端一律隐藏入口，后端在此 400 兜底拦截。
pub(crate) const ISOLATED_SWITCH_DENY_AGENTS: &[AgentKind] =
    &[AgentKind::Pi, AgentKind::Omp, AgentKind::Opencode];

/// I-076：允许单卡隔离换号/选鉴权恢复的平台白名单（AGENT_ORDER 中除 Deny 表外
/// 支持多账号隔离目录换号的平台，与前端 ALLOW 表同源；zcode 已按阶段 049 收口，
/// 不在任何可见列表/白名单中）。
pub(crate) const ISOLATED_SWITCH_ALLOW_AGENTS: &[AgentKind] = &[
    AgentKind::Antigravity,
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Gemini,
    AgentKind::Copilot,
    AgentKind::Grok,
    AgentKind::Kimi,
    AgentKind::Devin,
    AgentKind::Muse,
];

/// I-076：Deny 绝对优先于 Allow 的双表守卫——命中 Deny 表即使同时命中 Allow
/// 表也一律硬禁；两表皆不命中（如 zcode）同样硬禁。
pub(crate) fn supports_isolated_profile_switch(agent: AgentKind) -> bool {
    !ISOLATED_SWITCH_DENY_AGENTS.contains(&agent) && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent)
}

/// 「重启会话」重建终端时应继承的标签：原样保留 herdr.*/ovis.*/codinghub.* 等全部
/// 非隔离绑定标签（含 `codinghub.lifecycle=rotating_blocked`，不擅自抹掉），
/// 仅剥离面板托管与隔离目录绑定键。
fn restart_inherited_labels(term_labels: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut labels = term_labels.clone();
    labels.remove("agent_panel.managed");
    labels.remove("agent_panel.profile_id");
    labels.remove("agent_panel.profile_name");
    labels.remove("agent_panel.instance_dir");
    labels
}

pub async fn list_instances(
    State(state): State<AppState>,
    Query(query): Query<ListInstancesQuery>,
) -> Result<Json<Vec<InstanceView>>, ApiError> {
    let terminals = state.herdr.list_terminals(true).await?;
    let terminals = enrich_live_terminals(&state.herdr, terminals).await;
    let stored = state.db.list_instances()?;
    let only_managed = query.only_managed.unwrap_or(false);

    let mut by_name: HashMap<String, StoredInstanceRecord> = HashMap::new();
    let mut by_addr: HashMap<String, StoredInstanceRecord> = HashMap::new();
    for rec in stored {
        by_name.insert(rec.name.clone(), rec.clone());
        if let Some(ref addr) = rec.herdr_address {
            by_addr.insert(addr.clone(), rec);
        }
    }

    let mut views = Vec::with_capacity(terminals.len());
    for term in terminals {
        let db_rec = term
            .name
            .as_ref()
            .and_then(|n| by_name.get(n))
            .or_else(|| by_addr.get(&term.address));

        let view = build_instance_view(&term, db_rec);
        if only_managed && !view.managed_by_panel {
            continue;
        }
        views.push(view);
    }

    Ok(Json(views))
}

pub async fn launch_instance(
    State(state): State<AppState>,
    Json(req): Json<LaunchInstanceRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let instance_name =
        sanitize_instance_name(&req.name).map_err(|e| ApiError::bad_request(e.to_string()))?;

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

    let row = state
        .db
        .get_profile(&req.profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {} not found", req.profile_id)))?;

    if row.summary.agent != req.agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与请求的 agent {} 不匹配",
            row.summary.name, row.summary.agent, req.agent
        )));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(req.agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            req.agent,
            &payload,
            &state.config.user_home,
        );
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }
    let instance_dir = state.config.instances_dir().join(&instance_name);
    let dir_existed_before = instance_dir.exists();
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影——运行配置里
    // 清掉的参数（主模型 / 子代理槽位 / Codex 思考档位 / Compact 窗口）不会从旧
    // encrypted_payload 复活进隔离目录。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                req.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }
    let mut env_map =
        provider.prepare_isolated_dir(&instance_dir, &state.config.user_home, &payload)?;
    inject_instance_marker(&mut env_map, &instance_dir);
    // Layer this profile's own non-secret runtime settings on top of the
    // freshly prepared isolated dir (pure-config channel: never touches
    // credential files).
    if let Some(settings) = runtime_settings {
        let ctx = crate::api::profiles::runtime_apply_context(req.agent, &payload);
        provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
    }

    let extra_args = req.extra_args.unwrap_or_default();
    let mut argv = vec![req.agent.default_binary().to_string()];
    argv.extend(extra_args.iter().cloned());

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert(
        "agent_panel.instance_dir".to_string(),
        instance_dir.display().to_string(),
    );

    let term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: env_to_btree(env_map),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await
    {
        Ok(t) => t,
        Err(err) => {
            if !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
                let _ = std::fs::remove_dir_all(&instance_dir);
            }
            return Err(err.into());
        }
    };

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: instance_dir.display().to_string(),
        extra_args,
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let view = build_instance_view(&term, Some(&record));
    Ok((StatusCode::CREATED, Json(view)))
}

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
    let mut sessions = tokio::task::spawn_blocking(move || {
        crate::sessions::discover_sessions(&user_home, filter_agent, limit)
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

        let live_terms: Vec<(HerdrTerminal, Option<AgentKind>, String)> = terminals
            .into_iter()
            .filter(|t| t.state.eq_ignore_ascii_case("live") && !is_idle_shell_terminal(t))
            .map(|t| {
                let db_rec = t
                    .name
                    .as_ref()
                    .and_then(|n| by_name.get(n))
                    .or_else(|| by_addr.get(&t.address));
                let ag = resolve_terminal_agent(&t, db_rec);
                let display_name = t
                    .name
                    .clone()
                    .or_else(|| db_rec.map(|r| r.name.clone()))
                    .unwrap_or_else(|| t.address.clone());
                (t, ag, display_name)
            })
            .collect();

        let user_home_match = state.config.user_home.clone();
        let (running_by_agent_sid, running_by_sid) = tokio::task::spawn_blocking(move || {
            let mut by_agent_sid: HashMap<(AgentKind, String), (String, String, Option<String>)> =
                HashMap::new();
            let mut by_sid: HashMap<String, (String, String, Option<String>)> = HashMap::new();
            for (term, ag_opt, display_name) in live_terms {
                let lifecycle = extract_codinghub_lifecycle(&term.labels);
                if let Some(ag) = ag_opt {
                    let sid_opt = resolve_terminal_session_id(&term, ag).or_else(|| {
                        crate::sessions::lookup_session_id_for_terminal(&user_home_match, ag, &term)
                    });
                    if let Some(sid) = sid_opt {
                        by_agent_sid.entry((ag, sid)).or_insert((
                            display_name,
                            term.address,
                            lifecycle,
                        ));
                    }
                } else if !is_shell_binary(&term.argv) {
                    if let Some(sid) = term
                        .labels
                        .get("agent_panel.session_id")
                        .and_then(|s| crate::sessions::validate_session_id(s).ok())
                    {
                        by_sid
                            .entry(sid)
                            .or_insert((display_name, term.address, lifecycle));
                    }
                }
            }
            (by_agent_sid, by_sid)
        })
        .await
        .map_err(|e| ApiError::internal(format!("匹配运行中会话失败: {e}")))?;

        for s in &mut sessions {
            if let Some((name, addr, lifecycle)) = running_by_agent_sid
                .get(&(s.agent, s.session_id.clone()))
                .or_else(|| running_by_sid.get(&s.session_id))
            {
                s.running_instance_name = Some(name.clone());
                s.running_instance_address = Some(addr.clone());
                s.lifecycle = lifecycle.clone();
            }
        }
    }

    Ok(Json(sessions))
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
    let terminals = state.herdr.list_terminals(true).await.unwrap_or_default();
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
            for term in terminals {
                if !term.state.eq_ignore_ascii_case("live") || is_idle_shell_terminal(&term) {
                    continue;
                }
                let db_rec = term
                    .name
                    .as_ref()
                    .and_then(|n| by_name.get(n))
                    .or_else(|| by_addr.get(&term.address));
                let Some(ag) = resolve_terminal_agent(&term, db_rec) else {
                    continue;
                };
                let sid_opt = resolve_terminal_session_id(&term, ag).or_else(|| {
                    crate::sessions::lookup_session_id_for_terminal(&user_home_match, ag, &term)
                });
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
    let results = tokio::task::spawn_blocking(move || {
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
            match crate::sessions::delete_session_on_disk(&user_home, agent, &sid) {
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

pub async fn resume_session(
    State(state): State<AppState>,
    Json(req): Json<ResumeSessionRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    if !crate::sessions::supports_session_resume(req.agent) {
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

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, req.agent, &session_id, None).await
    {
        // 会话新生防撞硬门禁：目标会话正在新生中（rotating/rotating_blocked）一律拒止恢复
        guard_lifecycle(&running_labels, false)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在终端「{running_name} ({running_addr})」中运行，请直接在该终端上点击「原壳换号」或「重启会话」，避免双终端同时打开同一会话"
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

    let extra_args = req.extra_args.unwrap_or_default();
    let resume_argv =
        crate::sessions::build_resume_argv(req.agent, &session_id, req.full_access, &extra_args)
            .map_err(|e| ApiError::bad_request(e.to_string()))?;

    // Host-default mode: omit profileId to launch directly with host's current default auth
    // (no isolated directory created), inheriting herdr.space from any live terminal in same cwd.
    let Some(profile_id) = profile_id_opt else {
        let custom_name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_instance_name)
            .transpose()
            .map_err(|e| ApiError::bad_request(e.to_string()))?;

        let cmd = build_host_default_shell_cmd(&state.config.user_home, &cwd_path, &resume_argv);

        let mut labels = BTreeMap::new();
        labels.insert(
            "agent_panel.agent".to_string(),
            req.agent.as_str().to_string(),
        );
        labels.insert("agent_panel.session_id".to_string(), session_id.clone());
        let user_home = &state.config.user_home;
        if let Some(space) = find_herdr_space_for_cwd(&state.herdr, &cwd_path, user_home).await {
            labels.insert("herdr.space".to_string(), space);
        }

        // Launch a clean interactive /bin/bash shell (identical to Ovis native terminals)
        // so foreground PID tracking, job control, and future in-place restarts work seamlessly.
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

        // I-077：空壳就绪等待取代裸 sleep(150ms)，注入前套 PTY 复位前缀
        wait_for_fresh_bash_ready(&state.herdr, &term.address).await;
        if let Err(err) = state
            .herdr
            .send_text(&term.address, &wrap_shell_reset_command(&cmd))
            .await
        {
            // I-077：发送失败清理刚建空壳（kill + rm），不留孤儿 bash 终端
            let _ = state.herdr.kill(&term.address).await;
            let _ = state.herdr.rm(&term.address).await;
            return Err(ApiError::internal(format!(
                "向新建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端: {err}",
                term.address
            )));
        }

        if let Some(prompt) = req
            .initial_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            // I-077：等 Agent 前台进程启动后再投递（至少 1500ms 缓冲，绝不 0ms 写进 bash）
            wait_for_agent_before_initial_prompt(&state.herdr, &term.address).await;
            let _ = state.herdr.send_text(&term.address, prompt).await;
        }

        let mut view = build_instance_view(&term, None);
        view.agent = Some(req.agent);
        view.session_id = Some(session_id);
        view.managed_by_panel = false;
        view.reused_shell = Some(false);
        return Ok((StatusCode::CREATED, Json(view)));
    };

    // I-076：选鉴权恢复（带 profileId）双表硬禁（Deny 绝对优先于 Allow）——
    // 命中不可用表一律 400，仅保留宿主默认鉴权「恢复会话」
    if !supports_isolated_profile_switch(req.agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {} 已被单卡隔离换号/选鉴权恢复防呆双表硬禁（不可用平台）：请去掉 profileId 改用宿主默认鉴权「恢复会话」",
            req.agent
        )));
    }

    let row = state
        .db
        .get_profile(profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {profile_id} not found")))?;

    if row.summary.agent != req.agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与请求的 agent {} 不匹配",
            row.summary.name, row.summary.agent, req.agent
        )));
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(req.agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            req.agent,
            &payload,
            &state.config.user_home,
        );
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }

    let instance_dir = state.config.instances_dir().join(&instance_name);
    let dir_existed_before = instance_dir.exists();
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影（清掉的参数
    // 不会从旧 encrypted_payload 复活进隔离目录）。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                req.agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }
    let mut env_map =
        provider.prepare_isolated_dir(&instance_dir, &state.config.user_home, &payload)?;
    inject_instance_marker(&mut env_map, &instance_dir);
    // Layer this profile's own non-secret runtime settings on top of the
    // freshly prepared isolated dir (pure-config channel: never touches
    // credential files).
    if let Some(settings) = runtime_settings {
        let ctx = crate::api::profiles::runtime_apply_context(req.agent, &payload);
        provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
    }

    let script_path = write_launch_script(&instance_dir, &cwd_path, &env_map, &resume_argv)?;
    let argv = build_shell_wrapper_argv(&script_path);

    let mut labels = BTreeMap::new();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert(
        "agent_panel.agent".to_string(),
        req.agent.as_str().to_string(),
    );
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());
    labels.insert(
        "agent_panel.instance_dir".to_string(),
        instance_dir.display().to_string(),
    );
    let user_home = &state.config.user_home;
    if let Some(space) = find_herdr_space_for_cwd(&state.herdr, &cwd_path, user_home).await {
        labels.insert("herdr.space".to_string(), space);
    }

    let term = match state
        .herdr
        .run_terminal(RunTerminalParams {
            argv,
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: env_to_btree(env_map),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await
    {
        Ok(t) => t,
        Err(err) => {
            if !dir_existed_before && !is_dir_in_use_by_live_process(&instance_dir) {
                let _ = std::fs::remove_dir_all(&instance_dir);
            }
            return Err(err.into());
        }
    };

    if let Some(prompt) = req
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = state.herdr.send_text(&term.address, prompt).await;
    }

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(term.address.clone()),
        agent: req.agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: instance_dir.display().to_string(),
        extra_args,
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let view = build_instance_view(&term, Some(&record));
    Ok((StatusCode::CREATED, Json(view)))
}

pub async fn switch_instance_profile(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(req): Json<SwitchInstanceProfileRequest>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let term = state.herdr.get_terminal(&target).await?;
    // 会话新生防撞硬门禁：目标终端正在新生中（rotating/rotating_blocked）一律拒止原壳换号
    guard_lifecycle(&term.labels, false)?;
    let db_rec = state.db.get_instance(&target)?.or_else(|| {
        term.name
            .as_deref()
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

    let agent = resolve_terminal_agent(&term, db_rec.as_ref())
        .ok_or_else(|| ApiError::bad_request("无法识别该运行中终端的 Agent 类型"))?;
    if !crate::sessions::supports_session_resume(agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 暂不支持原生会话恢复，无法无感切换账号"
        )));
    }
    // I-076：单卡隔离换号双表硬禁（Deny 绝对优先于 Allow）——命中不可用表
    // 一律 400，仅保留运行中「重启会话」
    if !supports_isolated_profile_switch(agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 已被单卡隔离换号/选鉴权恢复防呆双表硬禁（不可用平台）：请改用运行中「重启会话」以宿主默认鉴权按原会话 ID 拉起"
        )));
    }

    let row = state
        .db
        .get_profile(&req.profile_id)?
        .ok_or_else(|| ApiError::not_found(format!("profile {} not found", req.profile_id)))?;
    if row.summary.agent != agent {
        return Err(ApiError::bad_request(format!(
            "Profile '{}' 属于 {}，与当前实例 {} 不匹配",
            row.summary.name, row.summary.agent, agent
        )));
    }

    let session_id = match req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => crate::sessions::validate_session_id(raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        None => {
            let user_home = state.config.user_home.clone();
            let term_clone = term.clone();
            tokio::task::spawn_blocking(move || {
                crate::sessions::lookup_session_id_for_terminal(&user_home, agent, &term_clone)
            })
            .await
            .map_err(|e| ApiError::internal(format!("会话识别任务失败: {e}")))?
            .ok_or_else(|| {
                ApiError::bad_request(
                    "未能自动识别该运行中终端的原生会话 ID，请在切换弹窗中手动填写，或前往「历史会话恢复」选择对应会话",
                )
            })?
        }
    };

    let cwd_raw = if !term.cwd.trim().is_empty() {
        term.cwd.trim().to_string()
    } else {
        db_rec
            .as_ref()
            .map(|r| r.cwd.trim().to_string())
            .unwrap_or_default()
    };
    if cwd_raw.is_empty() {
        return Err(ApiError::bad_request("实例工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(&cwd_raw);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, agent, &session_id, Some(&term.address))
            .await
    {
        // 会话新生防撞硬门禁：另一终端正在新生中同样拒止，防跨终端并发冲突
        guard_lifecycle(&running_labels, false)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在另一活跃终端「{running_name} ({running_addr})」中运行，请直接对「{running_addr}」执行换号续聊，避免双终端同时打开同一会话"
        )));
    }

    let instance_name = term
        .name
        .as_deref()
        .and_then(|n| sanitize_instance_name(n).ok())
        .unwrap_or_else(|| {
            let short_id: String = session_id.chars().take(8).collect();
            let addr_slug: String = term
                .address
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .take(8)
                .collect();
            let addr_part = if addr_slug.is_empty() {
                "term"
            } else {
                addr_slug.as_str()
            };
            sanitize_instance_name(&format!("{}-s-{}-{}", agent.as_str(), addr_part, short_id))
                .unwrap_or_else(|_| format!("{}-s-{}", agent.as_str(), addr_part))
        });

    let switch_lock = crate::quota::agent_switch_lock(agent);
    let _switch_guard = switch_lock.lock().await;

    // Sync any rotated OAuth credentials from the outgoing isolated dir back into its vault profile
    if let Some(ref prev_rec) = db_rec {
        let prev_dir = PathBuf::from(&prev_rec.profile_dir);
        if prev_dir.exists() {
            let _ = crate::quota::sync_live_oauth_back_to_profile(
                &state,
                &prev_rec.profile_id,
                agent,
                &prev_dir,
                true,
            );
        }
    }

    let mut payload = decrypt_row_payload(&state, &row)?;
    let provider = provider_for(agent);
    if let Ok(true) =
        crate::quota::ensure_fresh_oauth_payload_unlocked(&state, &row, &mut payload, false).await
    {
        let check = crate::api::profiles::check_payload_with_panel_home(
            agent,
            &payload,
            &state.config.user_home,
        );
        let _ = state.db.update_check_result(
            &row.summary.id,
            &check.checked_at,
            &check.status,
            &check.message,
        );
    }

    let instance_dir = state.config.instances_dir().join(&instance_name);
    // S2 单源：ApiKey 卡先在内存 payload 副本上做运行配置视图投影（清掉的参数
    // 不会从旧 encrypted_payload 复活进隔离目录）。
    let runtime_settings = row
        .summary
        .runtime_settings
        .clone()
        .filter(|s| !s.is_empty());
    if let Some(settings) = runtime_settings.as_ref() {
        if row.summary.auth_kind == AuthKind::ApiKey {
            apply_runtime_settings_overlay_to_api_view(
                agent,
                settings,
                &mut payload.model,
                &mut payload.provider_options,
            );
        }
    }
    let mut env_map =
        provider.prepare_isolated_dir(&instance_dir, &state.config.user_home, &payload)?;
    inject_instance_marker(&mut env_map, &instance_dir);
    // Layer this profile's own non-secret runtime settings on top of the
    // freshly prepared isolated dir (pure-config channel: never touches
    // credential files).
    if let Some(settings) = runtime_settings {
        let ctx = crate::api::profiles::runtime_apply_context(agent, &payload);
        provider.apply_runtime_settings_to_isolated_dir(&instance_dir, &settings, &ctx)?;
    }
    let resume_argv = crate::sessions::build_resume_argv(agent, &session_id, req.full_access, &[])
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let script_path = write_launch_script(&instance_dir, &cwd_path, &env_map, &resume_argv)?;

    let can_reuse_shell = term.state.eq_ignore_ascii_case("live") && is_shell_binary(&term.argv);
    if can_reuse_shell {
        let fg_argv = term.foreground_argv();
        let has_foreground_agent = !is_idle_shell_terminal(&term)
            && (!is_shell_binary(&fg_argv)
                || is_shell_command_wrapper(&fg_argv)
                || fg_argv.iter().any(|a| a.contains("run-session.sh"))
                || (term.foreground_pid().is_some()
                    && term.pid.is_some()
                    && term.foreground_pid() != term.pid));
        if has_foreground_agent {
            stop_foreground_agent_in_shell(&state.herdr, &target, &term).await?;
        }
        // I-059：无论前台是否曾驻留 Agent，回壳后一律彻底复位 PTY 脏模式再拉起
        reset_shell_pty_after_stop(term.pid).await;
        // I-087：回壳后先 ctrl+c 清残留草稿，秒解 herdr-core draft_wait=60s 锁再注入启动命令
        let _ = state.herdr.send_keys(&target, vec![String::from("ctrl+c")]).await;
        let cmd = format!(" bash {}", shell_quote(&script_path.display().to_string()));
        state
            .herdr
            .send_text(&target, &wrap_shell_reset_command(&cmd))
            .await?;

        let mut panel_labels = BTreeMap::new();
        panel_labels.insert("agent_panel.managed".to_string(), "true".to_string());
        panel_labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
        panel_labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
        panel_labels.insert(
            "agent_panel.profile_name".to_string(),
            row.summary.name.clone(),
        );
        panel_labels.insert("agent_panel.session_id".to_string(), session_id.clone());
        panel_labels.insert(
            "agent_panel.instance_dir".to_string(),
            instance_dir.display().to_string(),
        );
        let labeled_term = state.herdr.set_labels(&target, panel_labels).await.ok();

        let record_name = term
            .name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| term.address.clone());
        let created_at = Utc::now().to_rfc3339();
        let record = StoredInstanceRecord {
            name: record_name,
            herdr_address: Some(term.address.clone()),
            agent,
            profile_id: row.summary.id,
            profile_name: row.summary.name,
            cwd: cwd_path.display().to_string(),
            profile_dir: instance_dir.display().to_string(),
            extra_args: Vec::new(),
            created_at,
        };
        state.db.upsert_instance(&record)?;

        let updated_term = match labeled_term {
            Some(t) => t,
            None => state.herdr.get_terminal(&target).await.unwrap_or(term),
        };
        let mut view = build_instance_view(&updated_term, Some(&record));
        view.agent = Some(agent);
        view.profile_id = Some(record.profile_id.clone());
        view.profile_name = Some(record.profile_name.clone());
        view.profile_dir = Some(record.profile_dir.clone());
        view.managed_by_panel = true;
        view.session_id = Some(session_id);
        view.reused_shell = Some(true);
        return Ok((StatusCode::OK, Json(view)));
    }

    let mut labels = term.labels.clone();
    labels.insert("agent_panel.managed".to_string(), "true".to_string());
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.profile_id".to_string(), row.summary.id.clone());
    labels.insert(
        "agent_panel.profile_name".to_string(),
        row.summary.name.clone(),
    );
    labels.insert("agent_panel.session_id".to_string(), session_id);

    let _ = state.herdr.kill(&target).await;
    let _ = state.herdr.rm(&target).await;

    let new_term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: build_shell_wrapper_argv(&script_path),
            cwd: cwd_path.display().to_string(),
            name: Some(instance_name.clone()),
            env: env_to_btree(env_map),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    let created_at = Utc::now().to_rfc3339();
    let record = StoredInstanceRecord {
        name: instance_name,
        herdr_address: Some(new_term.address.clone()),
        agent,
        profile_id: row.summary.id,
        profile_name: row.summary.name,
        cwd: cwd_path.display().to_string(),
        profile_dir: instance_dir.display().to_string(),
        extra_args: Vec::new(),
        created_at,
    };
    state.db.upsert_instance(&record)?;

    let mut view = build_instance_view(&new_term, Some(&record));
    view.reused_shell = Some(false);
    Ok((StatusCode::OK, Json(view)))
}

pub async fn restart_instance(
    State(state): State<AppState>,
    Path(target): Path<String>,
    body: Option<Json<RestartInstanceRequest>>,
) -> Result<(StatusCode, Json<InstanceView>), ApiError> {
    let req = body.map(|Json(v)| v).unwrap_or_default();
    let term = state.herdr.get_terminal(&target).await?;
    // 会话新生防撞硬门禁：rotating 一律拒止；rotating_blocked 放行
    // （仅拉活老进程，不擅自篡改 codinghub.lifecycle 新生状态，交由 human 决策下一步）
    guard_lifecycle(&term.labels, true)?;
    let db_rec = state.db.get_instance(&target)?.or_else(|| {
        term.name
            .as_deref()
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

    let agent = resolve_terminal_agent(&term, db_rec.as_ref())
        .or_else(|| db_rec.as_ref().map(|r| r.agent))
        .or_else(|| {
            term.labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
        })
        .ok_or_else(|| ApiError::bad_request("无法识别该终端的 Agent 类型"))?;

    if !crate::sessions::supports_session_resume(agent) {
        return Err(ApiError::bad_request(format!(
            "平台 {agent} 暂不支持原生会话恢复，无法按原会话 ID 重启"
        )));
    }

    let session_id = match req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => crate::sessions::validate_session_id(raw)
            .map_err(|e| ApiError::bad_request(e.to_string()))?,
        None => {
            if let Some(sid) = resolve_terminal_session_id(&term, agent).or_else(|| {
                term.labels
                    .get("agent_panel.session_id")
                    .and_then(|s| crate::sessions::validate_session_id(s).ok())
            }) {
                sid
            } else {
                let user_home = state.config.user_home.clone();
                let term_clone = term.clone();
                tokio::task::spawn_blocking(move || {
                    crate::sessions::lookup_session_id_for_terminal(&user_home, agent, &term_clone)
                })
                .await
                .map_err(|e| ApiError::internal(format!("会话识别任务失败: {e}")))?
                .ok_or_else(|| {
                    ApiError::bad_request(
                        "未能自动识别该终端的原生会话 ID，请前往「历史会话恢复」找到对应会话后点击「重启会话」",
                    )
                })?
            }
        }
    };

    let cwd_raw = if !term.cwd.trim().is_empty() {
        term.cwd.trim().to_string()
    } else {
        db_rec
            .as_ref()
            .map(|r| r.cwd.trim().to_string())
            .unwrap_or_default()
    };
    if cwd_raw.is_empty() {
        return Err(ApiError::bad_request("实例工作目录 cwd 不能为空"));
    }
    let cwd_path = PathBuf::from(&cwd_raw);
    if !cwd_path.exists() || !cwd_path.is_dir() {
        return Err(ApiError::bad_request(format!(
            "工作目录不存在或不是目录: {}",
            cwd_path.display()
        )));
    }

    if let Some((running_name, running_addr, running_labels)) =
        find_other_live_terminal_running_session(&state, agent, &session_id, Some(&term.address))
            .await
    {
        // 会话新生防撞硬门禁：另一终端正在新生中同样拒止，防跨终端并发冲突
        guard_lifecycle(&running_labels, true)?;
        return Err(ApiError::conflict(format!(
            "会话「{session_id}」当前已在另一活跃终端「{running_name} ({running_addr})」中运行，请直接对「{running_addr}」执行重启会话，避免双终端同时打开同一会话"
        )));
    }

    let resume_argv = crate::sessions::build_resume_argv(agent, &session_id, req.full_access, &[])
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    let cmd = build_host_default_shell_cmd(&state.config.user_home, &cwd_path, &resume_argv);

    let old_isolated_dir = db_rec
        .as_ref()
        .map(|rec| PathBuf::from(&rec.profile_dir))
        .or_else(|| {
            term.labels
                .get("agent_panel.instance_dir")
                .map(PathBuf::from)
        });

    // Preserve any rotated OAuth tokens written inside the old isolated dir before unbinding it
    if let Some(ref prev_rec) = db_rec {
        let prev_dir = PathBuf::from(&prev_rec.profile_dir);
        if prev_dir.exists() {
            let switch_lock = crate::quota::agent_switch_lock(agent);
            let _switch_guard = switch_lock.lock().await;
            let _ = crate::quota::sync_live_oauth_back_to_profile(
                &state,
                &prev_rec.profile_id,
                agent,
                &prev_dir,
                true,
            );
        }
    }

    let can_reuse_shell = term.state.eq_ignore_ascii_case("live") && is_shell_binary(&term.argv);
    if can_reuse_shell {
        let fg_argv = term.foreground_argv();
        let has_foreground_agent = !is_idle_shell_terminal(&term)
            && (!is_shell_binary(&fg_argv)
                || is_shell_command_wrapper(&fg_argv)
                || fg_argv.iter().any(|a| a.contains("run-session.sh"))
                || (term.foreground_pid().is_some()
                    && term.pid.is_some()
                    && term.foreground_pid() != term.pid));
        if has_foreground_agent {
            stop_foreground_agent_in_shell(&state.herdr, &target, &term).await?;
        }
        // I-059：无论前台是否曾驻留 Agent，回壳后一律彻底复位 PTY 脏模式再拉起
        reset_shell_pty_after_stop(term.pid).await;
        // I-087：回壳后先 ctrl+c 清残留草稿，秒解 herdr-core draft_wait=60s 锁再注入启动命令
        let _ = state.herdr.send_keys(&target, vec![String::from("ctrl+c")]).await;
        let shell_line = format!(" {cmd}");
        state
            .herdr
            .send_text(&target, &wrap_shell_reset_command(&shell_line))
            .await?;

        // I-087：短探活窗（~2.5s，每 350ms 采样）：新进程秒退回空闲 shell 时
        // 抓取终端尾部真实报错并返回非 200，绝不静默 200。
        if let Some(snippet) =
            probe_restarted_shell_for_immediate_exit(&state.herdr, &target).await
        {
            return Err(ApiError::internal(format!(
                "重启会话后进程立即退出回退到 Shell：{snippet}"
            )));
        }

        // Strip isolated profile labels while preserving herdr.*/ovis.* and agent/session_id
        // （set_labels 为部分更新：codinghub.lifecycle 等其余标签原样保留，不擅自抹掉）
        let mut label_updates = BTreeMap::new();
        label_updates.insert("agent_panel.managed".to_string(), String::new());
        label_updates.insert("agent_panel.profile_id".to_string(), String::new());
        label_updates.insert("agent_panel.profile_name".to_string(), String::new());
        label_updates.insert("agent_panel.instance_dir".to_string(), String::new());
        label_updates.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
        label_updates.insert("agent_panel.session_id".to_string(), session_id.clone());
        let labeled_term = state.herdr.set_labels(&target, label_updates).await.ok();

        let _ = state.db.delete_instance(&target);
        if let Some(ref name) = term.name {
            if name != &target {
                let _ = state.db.delete_instance(name);
            }
        }
        if term.address != target {
            let _ = state.db.delete_instance(&term.address);
        }

        // I-077：原壳复用分支与重建分支同款——解绑后未被其他实例引用的
        // old_isolated_dir 孤儿进程清理（防 reparent 后逃逸进程残留）
        if let Some(dir) = old_isolated_dir {
            let instances_root = state.config.instances_dir();
            if dir.starts_with(&instances_root)
                && dir != instances_root
                && dir.exists()
                && !dir.is_symlink()
            {
                let other_ref = state
                    .db
                    .list_instances()
                    .unwrap_or_default()
                    .iter()
                    .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
                if !other_ref {
                    terminate_orphaned_dir_processes(&dir).await;
                }
            }
        }

        let updated_term = match labeled_term {
            Some(t) => t,
            None => state.herdr.get_terminal(&target).await.unwrap_or(term),
        };
        let mut view = build_instance_view(&updated_term, None);
        view.agent = Some(agent);
        view.profile_id = None;
        view.profile_name = None;
        view.profile_dir = None;
        view.managed_by_panel = false;
        view.session_id = Some(session_id);
        view.reused_shell = Some(true);
        return Ok((StatusCode::OK, Json(view)));
    }

    // Non-shell or dead terminal: preserve non-isolation labels and rebuild cleanly with host default auth.
    // 重建终端标签：继承全部非隔离标签（含 codinghub.lifecycle=rotating_blocked，不擅自抹掉）
    let mut labels = restart_inherited_labels(&term.labels);
    labels.insert("agent_panel.agent".to_string(), agent.as_str().to_string());
    labels.insert("agent_panel.session_id".to_string(), session_id.clone());

    let _ = state.herdr.kill(&target).await;
    let _ = state.db.delete_instance(&target);
    if let Some(ref name) = term.name {
        if name != &target {
            let _ = state.db.delete_instance(name);
        }
    }
    if term.address != target {
        let _ = state.db.delete_instance(&term.address);
    }

    if let Some(dir) = old_isolated_dir {
        let instances_root = state.config.instances_dir();
        if dir.starts_with(&instances_root)
            && dir != instances_root
            && dir.exists()
            && !dir.is_symlink()
        {
            let other_ref = state
                .db
                .list_instances()
                .unwrap_or_default()
                .iter()
                .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
            if !other_ref {
                terminate_orphaned_dir_processes(&dir).await;
            }
        }
    }
    let _ = state.herdr.rm(&target).await;

    let rebuild_name = term
        .name
        .as_deref()
        .and_then(|n| sanitize_instance_name(n).ok());

    let new_term = state
        .herdr
        .run_terminal(RunTerminalParams {
            argv: vec!["/bin/bash".to_string()],
            cwd: cwd_path.display().to_string(),
            name: rebuild_name,
            env: BTreeMap::new(),
            labels,
            outlive_parent: true,
            no_parent: true,
            no_notify: true,
        })
        .await?;

    // I-077：空壳就绪等待取代裸 sleep(150ms)，注入前套 PTY 复位前缀
    wait_for_fresh_bash_ready(&state.herdr, &new_term.address).await;
    if let Err(err) = state
        .herdr
        .send_text(&new_term.address, &wrap_shell_reset_command(&cmd))
        .await
    {
        // I-077：发送失败清理刚建空壳（kill + rm），不留孤儿 bash 终端
        let _ = state.herdr.kill(&new_term.address).await;
        let _ = state.herdr.rm(&new_term.address).await;
        return Err(ApiError::internal(format!(
            "向重建空壳终端 {} 注入宿主默认启动命令失败，已清理该终端: {err}",
            new_term.address
        )));
    }

    let mut view = build_instance_view(&new_term, None);
    view.agent = Some(agent);
    view.profile_id = None;
    view.profile_name = None;
    view.profile_dir = None;
    view.managed_by_panel = false;
    view.session_id = Some(session_id);
    view.reused_shell = Some(false);
    Ok((StatusCode::OK, Json(view)))
}

pub async fn read_screen(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<ScreenQuery>,
) -> Result<Json<Value>, ApiError> {
    let lines = query.lines.unwrap_or(200).min(5000);
    let read_res = state.herdr.read_screen(&target, lines).await?;
    let term_res = state.herdr.get_terminal(&target).await.ok();
    let status = term_res
        .as_ref()
        .and_then(|t| t.status_word().or_else(|| Some(t.state.clone())))
        .unwrap_or_else(|| "unknown".to_string());

    Ok(Json(json!({
        "target": target,
        "text": read_res.text,
        "status": status,
        "complete": read_res.complete,
        "how": read_res.how,
        "why": read_res.why,
    })))
}

pub async fn send_text(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(body): Json<SendTextBody>,
) -> Result<Json<Value>, ApiError> {
    if body.text.is_empty() {
        return Err(ApiError::bad_request("发送文本不能为空"));
    }
    let res = state.herdr.send_text(&target, &body.text).await?;
    Ok(Json(json!({
        "ok": true,
        "status": res.get("status").cloned().unwrap_or(Value::Null),
        "turn": res.get("turn").cloned().unwrap_or(Value::Null),
    })))
}

pub async fn send_keys(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Json(body): Json<SendKeysBody>,
) -> Result<Json<Value>, ApiError> {
    if body.keys.is_empty() {
        return Err(ApiError::bad_request("keys 不能为空"));
    }
    state.herdr.send_keys(&target, body.keys).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn interrupt(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let res = state.herdr.interrupt(&target).await?;
    Ok(Json(json!({
        "ok": true,
        "outcome": res.get("outcome").cloned().unwrap_or(Value::Null),
    })))
}

pub async fn kill(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let term_before = state.herdr.get_terminal(&target).await.ok();
    let db_rec = state.db.get_instance(&target).ok().flatten().or_else(|| {
        term_before
            .as_ref()
            .and_then(|t| t.name.as_deref())
            .and_then(|n| state.db.get_instance(n).ok().flatten())
    });

    state.herdr.kill(&target).await?;

    // Some agents (e.g. `agy`) ignore SIGHUP/SIGTERM and get reparented to systemd/init after
    // `herdr.kill` closes the PTY. Reap any escaped child processes bound to this instance's
    // isolated profile_dir (only if no other DB record shares the same dir).
    let instances_root = state.config.instances_dir();
    let candidate_dir = db_rec
        .as_ref()
        .map(|rec| PathBuf::from(&rec.profile_dir))
        .or_else(|| {
            term_before
                .as_ref()
                .and_then(|t| t.labels.get("agent_panel.instance_dir"))
                .map(PathBuf::from)
        });
    if let Some(dir) = candidate_dir {
        if dir.starts_with(&instances_root)
            && dir != instances_root
            && dir.exists()
            && !dir.is_symlink()
        {
            let other_ref = state
                .db
                .list_instances()
                .unwrap_or_default()
                .iter()
                .any(|rec| {
                    let same_target = rec.name == target
                        || rec.herdr_address.as_deref() == Some(target.as_str())
                        || term_before.as_ref().is_some_and(|t| {
                            rec.herdr_address.as_deref() == Some(t.address.as_str())
                                || t.name.as_deref() == Some(rec.name.as_str())
                        });
                    !same_target && PathBuf::from(&rec.profile_dir) == dir
                });
            if !other_ref {
                terminate_orphaned_dir_processes(&dir).await;
            }
        }
    }

    Ok(Json(json!({ "ok": true })))
}

pub async fn delete_instance(
    State(state): State<AppState>,
    Path(target): Path<String>,
    Query(query): Query<DeleteInstanceQuery>,
) -> Result<Json<Value>, ApiError> {
    match state.herdr.rm(&target).await {
        Ok(_) => {}
        Err(err) => {
            if let Some(HerdrError::Rpc { kind, message }) = err.downcast_ref::<HerdrError>() {
                if kind == "live" || message.to_ascii_lowercase().contains("still running") {
                    return Err(ApiError::conflict(format!(
                        "实例「{target}」仍在运行中，无法直接清理移除；请先点击「终止」停止进程后再清理移除"
                    )));
                }
                if kind != "not_found" {
                    return Err(ApiError::from(err));
                }
            } else {
                return Err(ApiError::from(err));
            }
        }
    }

    let removed_rec = state.db.delete_instance(&target)?;
    let mut cleaned_dir = false;
    if query.cleanup_dir.unwrap_or(true) {
        let instances_root = state.config.instances_dir();
        let candidate = removed_rec
            .as_ref()
            .map(|rec| PathBuf::from(&rec.profile_dir))
            .or_else(|| {
                sanitize_instance_name(&target)
                    .ok()
                    .map(|safe| instances_root.join(safe))
            });
        if let Some(dir) = candidate {
            if dir.starts_with(&instances_root)
                && dir != instances_root
                && dir.exists()
                && !dir.is_symlink()
            {
                let referenced_by_other_db = state
                    .db
                    .list_instances()
                    .unwrap_or_default()
                    .iter()
                    .any(|rec| PathBuf::from(&rec.profile_dir) == dir);
                if !referenced_by_other_db && is_dir_in_use_by_live_process(&dir) {
                    // The herdr terminal is already dead/removed and no other DB record references
                    // this isolated dir; reap any escaped orphan processes (e.g. reparented `agy`).
                    terminate_orphaned_dir_processes(&dir).await;
                }
                let in_use_by_live_proc = is_dir_in_use_by_live_process(&dir);
                if referenced_by_other_db || in_use_by_live_proc {
                    tracing::warn!(
                        "skip removing isolated instance dir {} because it is still referenced (other_db={}, live_proc={})",
                        dir.display(),
                        referenced_by_other_db,
                        in_use_by_live_proc
                    );
                } else {
                    match std::fs::remove_dir_all(&dir) {
                        Ok(_) => cleaned_dir = true,
                        Err(err) => {
                            tracing::warn!(
                                "failed to remove isolated instance dir {}: {err}",
                                dir.display()
                            );
                        }
                    }
                }
            }
        }
    }

    Ok(Json(json!({
        "deleted": true,
        "target": target,
        "cleanedDir": cleaned_dir
    })))
}

pub(crate) fn is_shell_command_wrapper(argv: &[String]) -> bool {
    is_shell_binary(argv)
        && argv
            .iter()
            .skip(1)
            .any(|a| a == "-c" || a.contains("run-session.sh"))
}

pub(crate) fn is_idle_shell_terminal(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") || !is_shell_binary(&term.argv) {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) {
        return false;
    }
    let fg_pid = term.foreground_pid();
    if let (Some(fp), Some(tp)) = (fg_pid, term.pid) {
        if fp == tp {
            return !is_shell_command_wrapper(&term.argv);
        }
    }
    if term.foreground.is_some() {
        return is_shell_binary(&fg_argv) || fg_argv.is_empty();
    }
    if is_shell_command_wrapper(&term.argv) {
        return false;
    }
    term.status_app().is_none() && term.agent.is_none()
}

/// I-087：重启会话后的短探活——~2.5s 窗、每 350ms 采样 `get_terminal`。
/// 前台非空闲 shell 持续存活到窗末（或 `status` 出现 idle/working/done）⇒
/// `None`（启动成功）；出现过启动（或超过 1.2s 宽限）后仍连续回到空闲 shell
/// ⇒ 读终端尾部 25 行提取报错摘要返回 `Some`，绝不静默放行秒退。
async fn probe_restarted_shell_for_immediate_exit(
    herdr: &HerdrClient,
    target: &str,
) -> Option<String> {
    let started = std::time::Instant::now();
    let window = std::time::Duration::from_millis(2500);
    let interval = std::time::Duration::from_millis(350);
    let idle_grace = std::time::Duration::from_millis(1200);
    let mut saw_agent_foreground = false;
    let mut consecutive_idle = 0usize;
    while started.elapsed() < window {
        match herdr.get_terminal(target).await {
            Ok(probe) => {
                let status_word = probe
                    .status_word()
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();
                let back_at_idle_shell =
                    is_idle_shell_terminal(&probe) && probe.status.is_none();
                if back_at_idle_shell {
                    consecutive_idle += 1;
                    if (saw_agent_foreground || started.elapsed() >= idle_grace)
                        && consecutive_idle >= 2
                    {
                        let screen = herdr
                            .read_screen(target, 25)
                            .await
                            .map(|res| res.text)
                            .unwrap_or_default();
                        return Some(extract_shell_failure_snippet(&screen));
                    }
                } else {
                    consecutive_idle = 0;
                    saw_agent_foreground = true;
                    if matches!(status_word.as_str(), "idle" | "working" | "done") {
                        return None;
                    }
                }
            }
            Err(_) => {
                // 采样失败不判定成败：保持窗口语义（全窗失败 ⇒ 与现状一致放行）
                consecutive_idle = 0;
            }
        }
        tokio::time::sleep(interval).await;
    }
    None
}

/// I-087：从终端屏幕文本提取进程秒退的简明报错摘要——剥 ANSI 控制符后，
/// 取最后 5 行非空且非纯 bash 提示符的行，`|` 拼为单行。
fn extract_shell_failure_snippet(screen_text: &str) -> String {
    let plain = strip_ansi_escape_sequences(screen_text);
    let mut kept: Vec<&str> = Vec::new();
    for line in plain.lines().rev() {
        if kept.len() >= 5 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || is_bare_shell_prompt(trimmed) {
            continue;
        }
        kept.push(trimmed);
    }
    kept.reverse();
    kept.join(" | ")
}

/// 剥除 ANSI 转义序列：CSI（`ESC [ ... 终字节 @-~`）、OSC（`ESC ] ... BEL/ST`）
/// 及两字符短转义（如 `ESC ( B`）。
fn strip_ansi_escape_sequences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(n) = chars.next() {
                    if n == '\x07' {
                        break;
                    }
                    if n == '\x1b' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// 纯 bash 提示符判定：`user@host:~/path$`、`root@srv:/#`、`$`、`#`、
/// `(venv) user@host$` 等只有提示符没有输入内容的行。
fn is_bare_shell_prompt(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(last) = trimmed.chars().last() else {
        return true;
    };
    if last != '$' && last != '#' {
        return false;
    }
    let stem = trimmed[..trimmed.len() - 1].trim_end();
    if stem.is_empty() {
        return true;
    }
    stem.chars()
        .all(|c| c.is_alphanumeric() || " @.:/~_-=[]()".contains(c))
        && stem.chars().filter(|c| !c.is_whitespace()).count() <= 64
}

fn resolve_terminal_agent(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
) -> Option<AgentKind> {
    if is_idle_shell_terminal(term) {
        return None;
    }
    infer_agent_from_argv(&term.foreground_argv())
        .or_else(|| infer_agent_from_argv(&term.argv))
        .or_else(|| term.status_app().and_then(|s| AgentKind::from_str(s).ok()))
        .or_else(|| {
            term.agent
                .as_deref()
                .and_then(|s| AgentKind::from_str(s).ok())
        })
        .or_else(|| db_rec.map(|r| r.agent))
        .or_else(|| {
            term.labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
        })
}

fn resolve_terminal_session_id(term: &HerdrTerminal, agent: AgentKind) -> Option<String> {
    if is_idle_shell_terminal(term) {
        return None;
    }
    crate::sessions::extract_session_id_from_argv(agent, &term.foreground_argv())
        .or_else(|| crate::sessions::extract_session_id_from_argv(agent, &term.argv))
        .or_else(|| {
            let label_agent_matches = term
                .labels
                .get("agent_panel.agent")
                .and_then(|s| AgentKind::from_str(s).ok())
                .map(|a| a == agent)
                .unwrap_or(true);
            if !label_agent_matches {
                return None;
            }
            term.labels
                .get("agent_panel.session_id")
                .and_then(|s| crate::sessions::validate_session_id(s).ok())
        })
}

pub(crate) fn env_bytes_match_profile_dir(raw_environ: &[u8], profile_dir: &str) -> bool {
    let trimmed = profile_dir.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return false;
    }
    const ISOLATION_ENV_KEYS: &[&str] = &[
        "HOME",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "KIMI_CODE_HOME",
        "GROK_HOME",
        "GEMINI_CLI_HOME",
        "ANTIGRAVITY_CONFIG_DIR",
        "ZCODE_DATA_BASE_DIR",
        "ZCODE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        INSTANCE_DIR_MARKER_ENV,
    ];
    let prefix = format!("{trimmed}/");
    for entry in raw_environ.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        if !ISOLATION_ENV_KEYS.contains(&k) {
            continue;
        }
        let val = v.trim().trim_end_matches('/');
        if val == trimmed || val.starts_with(&prefix) {
            return true;
        }
    }
    false
}

fn verify_profile_dir_matches_live_process(term: &HerdrTerminal, profile_dir: &str) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let Some(pid) = term.foreground_pid().or(term.pid) else {
            return true;
        };
        let env_path = PathBuf::from(format!("/proc/{pid}/environ"));
        match std::fs::read(&env_path) {
            Ok(bytes) if !bytes.is_empty() => env_bytes_match_profile_dir(&bytes, profile_dir),
            _ => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = profile_dir;
        true
    }
}

fn find_live_pids_using_dir(dir: &FsPath) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let dir_str = dir.display().to_string();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let self_pid = std::process::id();
        let mut pids = Vec::new();
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            if pid <= 1 || pid == self_pid {
                continue;
            }
            let env_path = entry.path().join("environ");
            if let Ok(bytes) = std::fs::read(&env_path) {
                if !bytes.is_empty() && env_bytes_match_profile_dir(&bytes, &dir_str) {
                    pids.push(pid);
                }
            }
        }
        pids
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        Vec::new()
    }
}

pub(crate) fn is_dir_in_use_by_live_process(dir: &FsPath) -> bool {
    !find_live_pids_using_dir(dir).is_empty()
}

async fn terminate_orphaned_dir_processes(dir: &FsPath) {
    #[cfg(target_os = "linux")]
    {
        let pids = find_live_pids_using_dir(dir);
        if pids.is_empty() {
            return;
        }
        tracing::info!(
            "reaping {} orphaned process(es) bound to isolated dir {}: {:?}",
            pids.len(),
            dir.display(),
            pids
        );
        for &pid in &pids {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
        for pid in find_live_pids_using_dir(dir) {
            let _ = tokio::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .output()
                .await;
        }
        for _ in 0..5 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if find_live_pids_using_dir(dir).is_empty() {
                return;
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
    }
}

async fn find_other_live_terminal_running_session(
    state: &AppState,
    agent: AgentKind,
    session_id: &str,
    exclude_target: Option<&str>,
) -> Option<(String, String, BTreeMap<String, String>)> {
    let terminals = state.herdr.list_terminals(true).await.ok()?;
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

    let exclude_owned = exclude_target.map(str::to_string);
    let session_owned = session_id.to_string();
    let user_home = state.config.user_home.clone();

    tokio::task::spawn_blocking(move || {
        for term in terminals {
            if !term.state.eq_ignore_ascii_case("live") || is_idle_shell_terminal(&term) {
                continue;
            }
            if let Some(ref ex) = exclude_owned {
                if term.address == *ex || term.name.as_deref() == Some(ex.as_str()) {
                    continue;
                }
            }
            let db_rec = term
                .name
                .as_ref()
                .and_then(|n| by_name.get(n))
                .or_else(|| by_addr.get(&term.address));
            let Some(ag) = resolve_terminal_agent(&term, db_rec) else {
                continue;
            };
            if ag != agent {
                continue;
            }
            let sid_opt = resolve_terminal_session_id(&term, ag)
                .or_else(|| crate::sessions::lookup_session_id_for_terminal(&user_home, ag, &term));
            if sid_opt.as_deref() == Some(session_owned.as_str()) {
                let display_name = term
                    .name
                    .clone()
                    .or_else(|| db_rec.map(|r| r.name.clone()))
                    .unwrap_or_else(|| term.address.clone());
                return Some((display_name, term.address, term.labels.clone()));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

fn build_instance_view(
    term: &HerdrTerminal,
    db_rec: Option<&StoredInstanceRecord>,
) -> InstanceView {
    let labels: HashMap<String, String> = term
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let idle_shell = is_idle_shell_terminal(term);
    let agent = resolve_terminal_agent(term, db_rec);

    // Verify that any DB/label profile binding still matches the live process's real environment.
    let binding_valid = !idle_shell
        && db_rec.map_or(true, |rec| {
            agent.map_or(true, |ag| ag == rec.agent)
                && verify_profile_dir_matches_live_process(term, &rec.profile_dir)
        })
        && labels
            .get("agent_panel.agent")
            .and_then(|s| AgentKind::from_str(s).ok())
            .map_or(true, |lbl_ag| agent.map_or(true, |ag| ag == lbl_ag));

    let effective_db = if binding_valid { db_rec } else { None };

    let managed_by_panel = if !binding_valid {
        false
    } else {
        effective_db.is_some()
            || labels
                .get("agent_panel.managed")
                .is_some_and(|v| v == "true")
    };

    let session_id = agent.and_then(|ag| resolve_terminal_session_id(term, ag));

    let profile_id = if binding_valid {
        effective_db
            .map(|r| r.profile_id.clone())
            .or_else(|| labels.get("agent_panel.profile_id").cloned())
    } else {
        None
    };

    let profile_name = if binding_valid {
        effective_db
            .map(|r| r.profile_name.clone())
            .or_else(|| labels.get("agent_panel.profile_name").cloned())
    } else {
        None
    };

    let display_name = term
        .name
        .clone()
        .or_else(|| effective_db.map(|r| r.name.clone()))
        .unwrap_or_else(|| term.address.clone());

    let created_at = effective_db.map(|r| r.created_at.clone()).or_else(|| {
        term.created_ms.and_then(|ms| {
            DateTime::<Utc>::from_timestamp_millis(ms as i64).map(|dt| dt.to_rfc3339())
        })
    });

    InstanceView {
        name: display_name.clone(),
        address: term.address.clone(),
        agent,
        profile_id,
        profile_name,
        managed_by_panel,
        cwd: term.cwd.clone(),
        state: term.state.clone(),
        status: term.status_word().or_else(|| {
            Some(if term.state.is_empty() {
                "unknown".to_string()
            } else {
                term.state.clone()
            })
        }),
        turn: term.turn,
        attach_command: format!("hc attach {display_name}"),
        labels,
        profile_dir: effective_db.map(|r| r.profile_dir.clone()),
        created_at,
        session_id,
        reused_shell: None,
        lifecycle: extract_codinghub_lifecycle(&term.labels),
    }
}

fn infer_agent_from_argv(argv: &[String]) -> Option<AgentKind> {
    let bin = argv.first()?;
    let exe_name = FsPath::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    AgentKind::from_str(exe_name).ok()
}

pub(crate) fn is_shell_binary(argv: &[String]) -> bool {
    let Some(bin) = argv.first() else {
        return false;
    };
    let base = FsPath::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(bin);
    let name = base.trim_start_matches('-').to_ascii_lowercase();
    matches!(
        name.as_str(),
        "bash" | "sh" | "zsh" | "fish" | "dash" | "ash"
    )
}

pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn write_launch_script(
    instance_dir: &FsPath,
    cwd: &FsPath,
    env_map: &HashMap<String, String>,
    argv: &[String],
) -> Result<PathBuf> {
    if argv.is_empty() {
        bail!("launch command argv cannot be empty");
    }
    std::fs::create_dir_all(instance_dir)?;

    let mut lines = Vec::with_capacity(env_map.len() + 4);
    lines.push("#!/usr/bin/env bash".to_string());
    lines.push(
        "unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL ANTHROPIC_MODEL \
OPENAI_API_KEY GEMINI_API_KEY GEMINI_API_BASE_URL GOOGLE_GEMINI_BASE_URL \
CLAUDE_CONFIG_DIR CODEX_HOME GEMINI_CLI_HOME ANTIGRAVITY_CONFIG_DIR \
ZCODE_DATA_BASE_DIR ZCODE_HOME ZCODE_CREDENTIALS_FILE ZCODE_CREDENTIAL_SECRET_FILE \
ZCODE_PERSONAL_PROVIDER_CONFIG_FILE"
            .to_string(),
    );

    let mut keys: Vec<&String> = env_map.keys().filter(|k| is_valid_env_key(k)).collect();
    keys.sort();

    for key in keys {
        let value = &env_map[key];
        if value.is_empty() {
            lines.push(format!("unset {key}"));
        } else {
            lines.push(format!("export {key}={}", shell_quote(value)));
        }
    }

    lines.push(format!(
        "cd {} || exit 1",
        shell_quote(&cwd.display().to_string())
    ));
    let cmd_line = argv
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    lines.push(format!("exec {cmd_line}"));

    let mut script = lines.join("\n");
    script.push('\n');

    let script_path = instance_dir.join("run-session.sh");
    crate::backup::atomic_write_file(&script_path, script.as_bytes(), true)?;
    Ok(script_path)
}

fn build_shell_wrapper_argv(script_path: &FsPath) -> Vec<String> {
    vec![
        "/bin/bash".to_string(),
        "-c".to_string(),
        format!(
            "bash {}; exec /bin/bash",
            shell_quote(&script_path.display().to_string())
        ),
    ]
}

pub(crate) fn build_host_default_shell_cmd(
    user_home: &FsPath,
    cwd: &FsPath,
    argv: &[String],
) -> String {
    const STRIP_ENV_KEYS: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "OPENAI_API_KEY",
        "GEMINI_API_KEY",
        "GEMINI_API_BASE_URL",
        "GOOGLE_GEMINI_BASE_URL",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GEMINI_CLI_HOME",
        "ANTIGRAVITY_CONFIG_DIR",
        "ZCODE_DATA_BASE_DIR",
        "ZCODE_HOME",
        "ZCODE_CREDENTIALS_FILE",
        "ZCODE_CREDENTIAL_SECRET_FILE",
        "ZCODE_PERSONAL_PROVIDER_CONFIG_FILE",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        // I-077：补剥漏掉的隔离环境变量（Pi/OMP/Kimi/Agy/面板托管标记/第三方卡）
        "PI_CODING_AGENT_DIR",
        "OMP_AGENT_DIR",
        "OMP_CODING_AGENT_DIR",
        "KIMI_CODE_HOME",
        "AGENT_PANEL_INSTANCE_DIR",
        "AGY_SHIM_BYPASS",
        // D-017：四平台薄 shim 逃生阀，宿主默认壳必须同步剥除
        "CLAUDE_SHIM_BYPASS",
        "CODEX_SHIM_BYPASS",
        "KIMI_SHIM_BYPASS",
        "GROK_SHIM_BYPASS",
        "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
        "KIMI_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENAI_BASE_URL",
    ];
    let mut parts: Vec<String> = Vec::with_capacity(STRIP_ENV_KEYS.len() * 2 + argv.len() + 2);
    parts.push("env".to_string());
    for key in STRIP_ENV_KEYS {
        parts.push("-u".to_string());
        parts.push((*key).to_string());
    }
    parts.push(format!(
        "HOME={}",
        shell_quote(&user_home.display().to_string())
    ));
    for arg in argv {
        parts.push(shell_quote(arg));
    }
    format!(
        "cd {} && {}",
        shell_quote(&cwd.display().to_string()),
        parts.join(" ")
    )
}

async fn find_herdr_space_for_cwd(
    herdr: &HerdrClient,
    cwd: &FsPath,
    user_home: &FsPath,
) -> Option<String> {
    let target_norm = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Ok(terminals) = herdr.list_terminals(true).await {
        for t in terminals {
            if !t.state.eq_ignore_ascii_case("live") {
                continue;
            }
            let Some(space) = t
                .labels
                .get("herdr.space")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if t.cwd.trim().is_empty() {
                continue;
            }
            let t_path = PathBuf::from(t.cwd.trim());
            let t_norm = std::fs::canonicalize(&t_path).unwrap_or(t_path);
            if t_norm == target_norm {
                return Some(space.to_string());
            }
        }
    }
    // I-077 回落：无活终端命中时读总台在管项目记录表（~/.config/codinghub/projects.json，
    // 缺席时回落 legacy ~/.config/multi-cli/projects.json，与 sessions::read_active_project_dirs
    // 同一解析顺序），cwd 命中已登记项目路径则返回其目录名作为 herdr.space，保留项目分栏。
    let project_dirs = crate::sessions::read_active_project_dirs(user_home);
    for proj in project_dirs {
        if target_norm == proj || target_norm.starts_with(&proj) {
            if let Some(name) = proj.file_name() {
                return Some(name.to_string_lossy().to_string());
            }
        }
    }
    None
}

async fn enrich_live_terminals(
    herdr: &HerdrClient,
    terminals: Vec<HerdrTerminal>,
) -> Vec<HerdrTerminal> {
    let mut enriched = Vec::with_capacity(terminals.len());
    for t in terminals {
        if t.state.eq_ignore_ascii_case("live") && (t.argv.is_empty() || t.foreground.is_none()) {
            let detailed = match herdr.get_terminal(&t.address).await {
                Ok(mut d) => {
                    if d.name.is_none() {
                        d.name = t.name;
                    }
                    if d.state.is_empty() {
                        d.state = t.state;
                    }
                    if d.status.is_none() {
                        d.status = t.status;
                    }
                    if d.turn.is_none() {
                        d.turn = t.turn;
                    }
                    if d.agent.is_none() {
                        d.agent = t.agent;
                    }
                    if d.cwd.is_empty() {
                        d.cwd = t.cwd;
                    }
                    if d.created_ms.is_none() {
                        d.created_ms = t.created_ms;
                    }
                    if d.pid.is_none() {
                        d.pid = t.pid;
                    }
                    if d.labels.is_empty() && !t.labels.is_empty() {
                        d.labels = t.labels;
                    }
                    d
                }
                Err(_) => t,
            };
            enriched.push(detailed);
        } else {
            enriched.push(t);
        }
    }
    enriched
}

#[cfg(target_os = "linux")]
fn find_descendant_pids(root_pid: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let self_pid = std::process::id();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // Format: "<pid> (<comm>) <state> <ppid> ..."
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let rest = stat[rparen + 1..].trim_start();
        let mut fields = rest.split_whitespace();
        let _state = fields.next();
        if let Some(ppid_str) = fields.next() {
            if let Ok(ppid) = ppid_str.parse::<u32>() {
                children_by_ppid.entry(ppid).or_default().push(pid);
            }
        }
    }

    let mut result = Vec::new();
    let mut stack = vec![root_pid];
    while let Some(curr) = stack.pop() {
        if let Some(kids) = children_by_ppid.get(&curr) {
            for &kid in kids {
                if !result.contains(&kid) {
                    result.push(kid);
                    stack.push(kid);
                }
            }
        }
    }
    // Deepest descendants first so leaf agent processes get signaled before wrappers
    result.reverse();
    result
}

#[cfg(target_os = "linux")]
fn collect_agent_pids_to_stop(term: &HerdrTerminal) -> Vec<u32> {
    let self_pid = std::process::id();
    let mut pids = Vec::new();
    let fg_argv = term.foreground_argv();

    if let Some(fg_pid) = term.foreground_pid() {
        if fg_pid > 1 && fg_pid != self_pid {
            if !is_shell_binary(&fg_argv) {
                pids.push(fg_pid);
            } else if is_shell_command_wrapper(&fg_argv) || term.pid == Some(fg_pid) {
                // Non-interactive `bash -c "bash '.../run-session.sh'; exec /bin/bash"` keeps
                // the child agent (e.g. `agy`) in the same pgrp as the wrapper bash, so
                // herdr reports foreground.pid == wrapper bash pid. Signal the descendant
                // child processes (NOT the wrapper shell itself) so `bash -c` advances to
                // `exec /bin/bash` cleanly without killing the terminal shell!
                for kid in find_descendant_pids(fg_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    if pids.is_empty() {
        if let Some(shell_pid) = term.pid {
            if shell_pid > 1 && shell_pid != self_pid {
                for kid in find_descendant_pids(shell_pid) {
                    if !pids.contains(&kid) {
                        pids.push(kid);
                    }
                }
            }
        }
    }
    pids
}

// I-059 / 阶段 045 S2：宿主 shell PTY 彻底复位序列（与 scripts/rotate.mjs 对齐）——
// 关闭 SGR/X10/Any-Event 鼠标上报、焦点上报、bracketed paste、Kitty keyboard
// protocol（清零 + 弹栈）、modifyOtherKeys、备屏并恢复光标，消灭 TUI 被强停
// 回壳后残留在 bash 命令行的脏终端模式。
#[cfg(target_os = "linux")]
const SHELL_PTY_RESET_SEQ: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h";
// 同一序列的纯 ASCII printf 参数形态：`\\033` 字面量交由 bash 内 printf 解释成 ESC，
// 经 terminal.send 通道传输时零裸 0x1B 字节。
const SHELL_RESET_PRINTF_ARG: &str = "\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h";

/// 给待发送的 shell 命令包一层 PTY 复位前缀：前导空格防进 `~/.bash_history`，
/// `;`（而非 `&&`）串联，复位失败也不阻断正文；正文 `trim_start` 后前导空格
/// 由 printf 前缀统一提供。
pub(crate) fn wrap_shell_reset_command(cmd: &str) -> String {
    format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; {}", cmd.trim_start())
}

// I-077：新建空壳 bash 的就绪/投递等待参数——轮询间隔、就绪上限超时，以及带
// initial_prompt 时等 Agent 进程启动的最小缓冲与放弃上限。
const FRESH_BASH_READY_TIMEOUT_MS: u64 = 2000;
const FRESH_BASH_READY_POLL_MS: u64 = 50;
const INITIAL_PROMPT_MIN_WAIT_MS: u64 = 1500;
const INITIAL_PROMPT_MAX_WAIT_MS: u64 = 5000;
const INITIAL_PROMPT_POLL_MS: u64 = 100;

/// I-077：新建 bash 空壳是否已就绪可安全注入启动命令——PTY 子进程已 spawn
/// （pid 就绪）、state 为 live，且前台仍是空闲 shell（或尚无前台）；前台已是
/// Agent/启动包装器进程则空壳已被占用，不再视为可注入态。
fn fresh_bash_shell_ready(term: &HerdrTerminal) -> bool {
    if !term.state.eq_ignore_ascii_case("live") {
        return false;
    }
    if term.pid.is_none() {
        return false;
    }
    let fg_argv = term.foreground_argv();
    if is_shell_command_wrapper(&fg_argv) || (!fg_argv.is_empty() && !is_shell_binary(&fg_argv)) {
        return false;
    }
    true
}

/// I-077：initial_prompt 投递安全判据——前台已出现 Agent（或其启动包装器）
/// 进程；纯空闲 bash（含登录前缀）不算。
fn fresh_shell_has_agent_in_foreground(term: &HerdrTerminal) -> bool {
    let fg_argv = term.foreground_argv();
    if fg_argv.is_empty() {
        return false;
    }
    is_shell_command_wrapper(&fg_argv) || !is_shell_binary(&fg_argv)
}

/// I-077：取代裸 `sleep(150ms)` 的空壳就绪等待——轮询 herdr 终端直到新 bash
/// 可安全注入命令（带上限超时；超时后照常尝试注入，由发送失败清理兜底）。
async fn wait_for_fresh_bash_ready(herdr: &HerdrClient, address: &str) {
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(FRESH_BASH_READY_TIMEOUT_MS);
    while tokio::time::Instant::now() < deadline {
        if let Ok(term) = herdr.get_terminal(address).await {
            if fresh_bash_shell_ready(&term) {
                return;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(FRESH_BASH_READY_POLL_MS)).await;
    }
}

/// I-077：带 initial_prompt 时等 Agent 前台进程启动后再投递；无论如何至少
/// 缓冲 1500ms，绝不 0ms 写进 bash；到上限仍未检测到 Agent 则照常投递（发送
/// 失败由调用方兜底）。
async fn wait_for_agent_before_initial_prompt(herdr: &HerdrClient, address: &str) {
    let start = tokio::time::Instant::now();
    let min_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MIN_WAIT_MS);
    let max_wait = std::time::Duration::from_millis(INITIAL_PROMPT_MAX_WAIT_MS);
    loop {
        let elapsed = start.elapsed();
        if elapsed >= max_wait {
            return;
        }
        let agent_started = herdr
            .get_terminal(address)
            .await
            .map(|t| fresh_shell_has_agent_in_foreground(&t))
            .unwrap_or(false);
        if agent_started && elapsed >= min_wait {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(INITIAL_PROMPT_POLL_MS)).await;
    }
}

/// 停掉前台 Agent 回壳后对终端 PTY 做彻底复位：向 PTY slave `/proc/{pid}/fd/1`
/// 直写 `SHELL_PTY_RESET_SEQ`，写成功再对 shell 发 `SIGINT`（令 bash readline
/// 丢弃缓冲脏字），全程绝不用 -TERM/-KILL。pid 缺失 / 为 1 / 等于自身 /
/// `/proc` 路径打不开（如 pid 已不存在）一律瞬间零副作用跳过；非 Linux 整体 no-op。
#[cfg(target_os = "linux")]
async fn reset_shell_pty_after_stop(shell_pid: Option<u32>) {
    let pid = match shell_pid {
        Some(pid) if pid > 1 && pid != std::process::id() => pid,
        _ => return,
    };
    // cargo test 夹具 pid 可能与真实进程撞号：测试构建下零真实副作用（生产构建不受影响）
    if cfg!(test) {
        return;
    }
    let mut pty = match tokio::fs::OpenOptions::new()
        .write(true)
        .open(format!("/proc/{pid}/fd/1"))
        .await
    {
        Ok(pty) => pty,
        Err(_) => return,
    };
    if pty.write_all(SHELL_PTY_RESET_SEQ.as_bytes()).await.is_err() {
        return;
    }
    if std::process::Command::new("/bin/kill")
        .args(["-INT", &pid.to_string()])
        .status()
        .is_err()
    {
        let _ = std::process::Command::new("/usr/bin/kill")
            .args(["-INT", &pid.to_string()])
            .status();
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
}

#[cfg(not(target_os = "linux"))]
async fn reset_shell_pty_after_stop(_shell_pid: Option<u32>) {}

async fn stop_foreground_agent_in_shell(
    herdr: &HerdrClient,
    target: &str,
    term: &HerdrTerminal,
) -> Result<(), ApiError> {
    let _ = herdr.interrupt(target).await;

    #[cfg(target_os = "linux")]
    let initial_pids = collect_agent_pids_to_stop(term);
    #[cfg(target_os = "linux")]
    for &pid in &initial_pids {
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        if proc_path.exists() {
            let _ = tokio::process::Command::new("kill")
                .args(["-TERM", &pid.to_string()])
                .output()
                .await;
        }
    }

    for attempt in 1..=15 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if let Ok(g) = herdr.get_terminal(target).await {
            let fg_argv = g.foreground_argv();
            let fg_pid = g.foreground_pid();
            let running_launcher = is_shell_command_wrapper(&fg_argv);
            let returned_to_shell = if running_launcher {
                false
            } else if let (Some(fp), Some(tp)) = (fg_pid, g.pid) {
                fp == tp && (is_shell_binary(&fg_argv) || fg_argv.is_empty())
            } else {
                is_shell_binary(&fg_argv) || fg_argv.is_empty()
            };
            if returned_to_shell {
                return Ok(());
            }
        }
        if attempt == 5 {
            let _ = herdr.send_keys(target, vec!["ctrl+c".to_string()]).await;
        }
        if attempt == 10 {
            #[cfg(target_os = "linux")]
            {
                let mut kill_pids = initial_pids.clone();
                for p in collect_agent_pids_to_stop(term) {
                    if !kill_pids.contains(&p) {
                        kill_pids.push(p);
                    }
                }
                for pid in kill_pids {
                    let proc_path = PathBuf::from(format!("/proc/{pid}"));
                    if proc_path.exists() {
                        let _ = tokio::process::Command::new("kill")
                            .args(["-KILL", &pid.to_string()])
                            .output()
                            .await;
                    }
                }
            }
        }
    }

    Err(ApiError::conflict(format!(
        "未能及时停止终端「{target}」内的前台 Agent 进程，已中止操作以避免把启动命令误输入对话框，请稍后重试或手动停止原进程"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn is_shell_binary_detects_common_shells_and_login_prefixes() {
        assert!(is_shell_binary(&["/bin/bash".into()]));
        assert!(is_shell_binary(&["bash".into(), "-i".into()]));
        assert!(is_shell_binary(&["-bash".into()]));
        assert!(is_shell_binary(&["/usr/bin/zsh".into()]));
        assert!(is_shell_binary(&["/usr/local/bin/-ZSH".into()]));
        assert!(is_shell_binary(&["/bin/sh".into()]));
        assert!(is_shell_binary(&["fish".into()]));
        assert!(is_shell_binary(&["dash".into()]));
        assert!(is_shell_binary(&["ash".into()]));

        assert!(!is_shell_binary(&[]));
        assert!(!is_shell_binary(&["claude".into()]));
        assert!(!is_shell_binary(&[
            "/usr/bin/agy".into(),
            "--conversation".into(),
            "c1".into()
        ]));
        assert!(!is_shell_binary(&["bashful".into()]));
    }

    #[test]
    fn shell_quote_escapes_single_quotes_and_special_chars() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("simple"), "'simple'");
        assert_eq!(shell_quote("it's a 'test'"), "'it'\\''s a '\\''test'\\'''");
        assert_eq!(shell_quote("/tmp/my dir/$HOME"), "'/tmp/my dir/$HOME'");
    }

    #[test]
    fn write_launch_script_generates_safe_0600_script() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("nested").join("inst-1");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("DBUS_SESSION_BUS_ADDRESS".into(), "".into());
        env_map.insert("ANTHROPIC_API_KEY".into(), "sk-ant-'secret'".into());
        env_map.insert("Z_OPT".into(), "val with space".into());
        env_map.insert("1BAD_KEY".into(), "ignored".into());
        env_map.insert("BAD-KEY".into(), "ignored".into());
        env_map.insert("BAD=KEY".into(), "ignored".into());
        env_map.insert("".into(), "ignored".into());

        let argv = vec![
            "agy".into(),
            "--conversation".into(),
            "conv-123".into(),
            "arg'quote".into(),
        ];

        let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
        assert_eq!(script_path, inst_dir.join("run-session.sh"));
        assert!(script_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&script_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let content = fs::read_to_string(&script_path).unwrap();
        let expected_cd = format!("cd '{}' || exit 1", cwd.display());
        let expected_lines = vec![
            "#!/usr/bin/env bash",
            "unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL ANTHROPIC_MODEL OPENAI_API_KEY GEMINI_API_KEY GEMINI_API_BASE_URL GOOGLE_GEMINI_BASE_URL CLAUDE_CONFIG_DIR CODEX_HOME GEMINI_CLI_HOME ANTIGRAVITY_CONFIG_DIR ZCODE_DATA_BASE_DIR ZCODE_HOME ZCODE_CREDENTIALS_FILE ZCODE_CREDENTIAL_SECRET_FILE ZCODE_PERSONAL_PROVIDER_CONFIG_FILE",
            "export ANTHROPIC_API_KEY='sk-ant-'\\''secret'\\'''",
            "unset DBUS_SESSION_BUS_ADDRESS",
            "export Z_OPT='val with space'",
            expected_cd.as_str(),
            "exec 'agy' '--conversation' 'conv-123' 'arg'\\''quote'",
        ];
        assert_eq!(content, format!("{}\n", expected_lines.join("\n")));
        assert!(!content.contains("1BAD_KEY"));
        assert!(!content.contains("BAD-KEY"));
        assert!(!content.contains("BAD=KEY"));
    }

    #[test]
    fn is_idle_shell_and_env_matching_guards_work() {
        let idle_term = HerdrTerminal {
            address: "t42".into(),
            name: None,
            labels: BTreeMap::from([
                ("agent_panel.managed".into(), "true".into()),
                ("agent_panel.agent".into(), "antigravity".into()),
                ("agent_panel.session_id".into(), "1f64de13".into()),
            ]),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: Some(json!({ "state": "idle" })),
            turn: Some(1),
            created_ms: None,
            pid: Some(1562),
            foreground: Some(json!({ "pid": 1562, "argv": ["/bin/bash"] })),
        };
        assert!(is_idle_shell_terminal(&idle_term));
        assert_eq!(resolve_terminal_agent(&idle_term, None), None);

        let launching_term = HerdrTerminal {
            pid: Some(1562),
            foreground: Some(json!({
                "pid": 1999,
                "argv": ["bash", "/home/demo/.agent-panel/instances/antigravity-s-t42-1f64/run-session.sh"]
            })),
            ..idle_term.clone()
        };
        assert!(!is_idle_shell_terminal(&launching_term));

        let active_agy = HerdrTerminal {
            address: "t4g".into(),
            labels: BTreeMap::new(),
            pid: Some(20103),
            foreground: Some(json!({
                "pid": 20116,
                "argv": ["agy", "--conversation", "1f64de13-c439-4620-a407-3a35c79db806"]
            })),
            ..idle_term.clone()
        };
        assert!(!is_idle_shell_terminal(&active_agy));
        assert_eq!(
            resolve_terminal_agent(&active_agy, None),
            Some(AgentKind::Antigravity)
        );
        assert_eq!(
            resolve_terminal_session_id(&active_agy, AgentKind::Antigravity).as_deref(),
            Some("1f64de13-c439-4620-a407-3a35c79db806")
        );

        // Real process running claude inside a shell carrying stale antigravity label must trust claude
        let switched_agent_shell = HerdrTerminal {
            pid: Some(20103),
            foreground: Some(json!({
                "pid": 20200,
                "argv": ["claude", "--resume", "ses-claude-99"]
            })),
            ..idle_term
        };
        assert_eq!(
            resolve_terminal_agent(&switched_agent_shell, None),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            resolve_terminal_session_id(&switched_agent_shell, AgentKind::Claude).as_deref(),
            Some("ses-claude-99")
        );

        let iso_dir = "/home/demo/.agent-panel/instances/antigravity-s-t4g-1f64de13";
        let matching_env =
            b"PATH=/usr/bin\0HOME=/home/demo/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
        let host_env = b"PATH=/usr/bin\0HOME=/home/demo\0";
        let claude_env =
            b"HOME=/home/demo\0CLAUDE_CONFIG_DIR=/home/demo/.agent-panel/instances/antigravity-s-t4g-1f64de13\0";
        assert!(env_bytes_match_profile_dir(matching_env, iso_dir));
        assert!(env_bytes_match_profile_dir(claude_env, iso_dir));
        assert!(!env_bytes_match_profile_dir(host_env, iso_dir));
    }

    #[test]
    fn env_bytes_match_profile_dir_recognizes_instance_marker() {
        let iso_dir = "/home/demo/.agent-panel/instances/antigravity-s-t4g-1f64de13";
        // (a) HOME 指向 Antigravity 账号目录，但托管标记指向本实例目录 ⇒ 仍算托管
        let marker_env = format!(
            "HOME=/x/antigravity-accounts/account-1\0{}={}\0",
            INSTANCE_DIR_MARKER_ENV,
            iso_dir
        );
        assert!(env_bytes_match_profile_dir(marker_env.as_bytes(), iso_dir));
        // (b) 托管标记指向其他实例目录 ⇒ 不匹配
        let other_marker_env = format!(
            "HOME=/home/demo\0{}={}\0",
            INSTANCE_DIR_MARKER_ENV,
            "/home/demo/.agent-panel/instances/antigravity-s-other-99"
        );
        assert!(!env_bytes_match_profile_dir(
            other_marker_env.as_bytes(),
            iso_dir
        ));
        // (c) 仅宿主 HOME、无标记 ⇒ 不匹配
        assert!(!env_bytes_match_profile_dir(b"HOME=/home/demo\0", iso_dir));
    }

    #[test]
    fn inject_instance_marker_flows_into_launch_script_without_duplicates() {
        let tmp = tempdir().unwrap();
        let inst_dir = tmp.path().join("inst-m");
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();

        let mut env_map = HashMap::new();
        env_map.insert("HOME".into(), "/x/antigravity-accounts/account-1".into());
        inject_instance_marker(&mut env_map, &inst_dir);
        // 换号重跑启动脚本场景：重复注入覆盖旧值，仍只产生一条 export 行
        inject_instance_marker(&mut env_map, &inst_dir);

        assert_eq!(env_map.len(), 2);
        assert_eq!(
            env_map.get(INSTANCE_DIR_MARKER_ENV).map(String::as_str),
            Some(inst_dir.display().to_string().as_str())
        );

        let argv = vec!["agy".into(), "--resume".into(), "s1".into()];
        let script_path = write_launch_script(&inst_dir, &cwd, &env_map, &argv).unwrap();
        let content = fs::read_to_string(&script_path).unwrap();
        let export_line = format!(
            "export {}='{}'",
            INSTANCE_DIR_MARKER_ENV,
            inst_dir.display()
        );
        assert!(content.contains(&export_line));
        assert_eq!(
            content
                .matches(&format!("export {}", INSTANCE_DIR_MARKER_ENV))
                .count(),
            1
        );
    }

    #[test]
    fn extract_codinghub_lifecycle_only_recognizes_rotating_states() {
        let rotating =
            BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
        let blocked = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        )]);
        assert_eq!(
            extract_codinghub_lifecycle(&rotating).as_deref(),
            Some("rotating")
        );
        assert_eq!(
            extract_codinghub_lifecycle(&blocked).as_deref(),
            Some("rotating_blocked")
        );
        // 其余取值（无标签 / 其他状态值 / 空白值）一律视为无状态
        assert_eq!(extract_codinghub_lifecycle(&BTreeMap::new()), None);
        assert_eq!(
            extract_codinghub_lifecycle(&BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                "done".to_string()
            )])),
            None
        );
        assert_eq!(
            extract_codinghub_lifecycle(&BTreeMap::from([(
                "codinghub.lifecycle".to_string(),
                "  ".to_string()
            )])),
            None
        );
        // 与其他业务标签互不干扰
        let mixed = BTreeMap::from([
            ("agent_panel.managed".to_string(), "true".to_string()),
            ("codinghub.lifecycle".to_string(), "rotating".to_string()),
        ]);
        assert_eq!(
            extract_codinghub_lifecycle(&mixed).as_deref(),
            Some("rotating")
        );
    }

    #[test]
    fn guard_lifecycle_rotating_rejects_all_actions_with_409() {
        let rotating =
            BTreeMap::from([("codinghub.lifecycle".to_string(), "rotating".to_string())]);
        // 换号 / 恢复 / 删除（allow_blocked_restart = false）一律 409 Conflict
        let err = guard_lifecycle(&rotating, false).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("会话新生"));
        assert!(err.message.contains("rotating"));
        // 重启会话（allow_blocked_restart = true）同样拒止
        let err = guard_lifecycle(&rotating, true).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("rotating"));
    }

    #[test]
    fn guard_lifecycle_blocked_rejects_all_but_restart() {
        let blocked = BTreeMap::from([(
            "codinghub.lifecycle".to_string(),
            "rotating_blocked".to_string(),
        )]);
        // 换号 / 恢复 / 删除仍然 409 拒止
        let err = guard_lifecycle(&blocked, false).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.message.contains("rotating_blocked"));
        assert!(err.message.contains("重启会话"));
        // 「重启会话」保持放行（仅拉活老进程，不擅自篡改新生状态）
        assert!(guard_lifecycle(&blocked, true).is_ok());
        // 正常态（无标签 / 其余取值）一律放行
        assert!(guard_lifecycle(&BTreeMap::new(), false).is_ok());
        assert!(guard_lifecycle(&BTreeMap::new(), true).is_ok());
        let other = BTreeMap::from([("codinghub.lifecycle".to_string(), "done".to_string())]);
        assert!(guard_lifecycle(&other, false).is_ok());
    }

    #[test]
    fn restart_inherited_labels_preserve_rotating_blocked_lifecycle() {
        let term_labels = BTreeMap::from([
            (
                "codinghub.lifecycle".to_string(),
                "rotating_blocked".to_string(),
            ),
            ("agent_panel.managed".to_string(), "true".to_string()),
            ("agent_panel.profile_id".to_string(), "prof-1".to_string()),
            ("agent_panel.profile_name".to_string(), "主力号".to_string()),
            (
                "agent_panel.instance_dir".to_string(),
                "/tmp/agent-panel/instances/claude-r-1".to_string(),
            ),
            ("agent_panel.agent".to_string(), "claude".to_string()),
            ("herdr.space".to_string(), "ws-1".to_string()),
        ]);
        let inherited = restart_inherited_labels(&term_labels);
        // rotating_blocked 放行重启时标签必须原样保留，不擅自抹掉
        assert_eq!(
            inherited.get("codinghub.lifecycle").map(String::as_str),
            Some("rotating_blocked")
        );
        assert_eq!(
            inherited.get("herdr.space").map(String::as_str),
            Some("ws-1")
        );
        // 仅剥离面板托管与隔离目录绑定键
        assert!(!inherited.contains_key("agent_panel.managed"));
        assert!(!inherited.contains_key("agent_panel.profile_id"));
        assert!(!inherited.contains_key("agent_panel.profile_name"));
        assert!(!inherited.contains_key("agent_panel.instance_dir"));
        // 放行重启 + 标签保留的组合语义成立
        assert!(guard_lifecycle(&inherited, true).is_ok());
    }

    #[test]
    fn infer_agent_from_argv_recognizes_zcode_cli_process_title() {
        assert_eq!(
            infer_agent_from_argv(&["zcode-cli".to_string()]),
            Some(AgentKind::Zcode)
        );
        assert_eq!(
            infer_agent_from_argv(&["/home/demo/.local/bin/zcode".to_string()]),
            Some(AgentKind::Zcode)
        );
    }

    #[test]
    fn wrap_shell_reset_command_is_pure_ascii_with_full_escape_tokens() {
        let wrapped = wrap_shell_reset_command(" bash /tmp/demo/run.sh");
        // 零裸 0x1B：转义一律为 `\\033` 字面量，交由 bash 内 printf 解释
        assert!(!wrapped.contains('\x1b'));
        assert!(wrapped.chars().all(|c| c.is_ascii()));
        for token in [
            "?1000l", "?1002l", "?1003l", "?1006l", "?1004l", "?2004l", "=0;1u", "<99u",
            ">4;0m", "?1049l", "?25h",
        ] {
            assert!(wrapped.contains(token), "缺少复位 token: {token}");
        }
        assert!(wrapped.contains("' ; "), "须用 ; 串联复位与正文");
        assert!(!wrapped.contains("&&"), "禁止 && 串联");
        assert!(wrapped.starts_with(' '), "前导空格防进 ~/.bash_history");
        assert_eq!(
            wrapped,
            format!(" printf '{SHELL_RESET_PRINTF_ARG}' ; bash /tmp/demo/run.sh"),
            "正文 trim_start 后由 printf 前缀提供唯一前导空格"
        );
        assert_eq!(
            wrap_shell_reset_command("bash /tmp/demo/run.sh"),
            wrapped,
            "正文既有前导空格被 trim_start 折叠"
        );
    }

    #[tokio::test]
    async fn reset_shell_pty_after_stop_skips_without_side_effects_or_delay() {
        // None / pid=1 / pid=自身：守门瞬间返回，零信号零延迟
        let start = std::time::Instant::now();
        reset_shell_pty_after_stop(None).await;
        reset_shell_pty_after_stop(Some(1)).await;
        reset_shell_pty_after_stop(Some(std::process::id())).await;
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "守门路径不得引入 80ms 延迟"
        );
        // pid 超出内核 pid_max 上限（Linux 上限 4194304）必不存在：/proc 打开失败瞬间跳过
        let start = std::time::Instant::now();
        reset_shell_pty_after_stop(Some(u32::MAX - 1)).await;
        assert!(
            start.elapsed() < std::time::Duration::from_millis(50),
            "不存在的 pid 必须瞬间跳过"
        );
    }

    #[test]
    fn supports_isolated_profile_switch_enforces_deny_over_allow() {
        // AT2 条款①：Deny 表命中即使同时命中 Allow 表也一律 false（Deny 绝对优先）
        for agent in ISOLATED_SWITCH_DENY_AGENTS {
            assert!(
                !supports_isolated_profile_switch(*agent),
                "{} 在 Deny 表，必须硬禁",
                agent.as_str()
            );
        }
        // Allow 表且不在 Deny 表 → true（单卡隔离换号/选鉴权恢复放行）
        for agent in ISOLATED_SWITCH_ALLOW_AGENTS {
            assert!(!ISOLATED_SWITCH_DENY_AGENTS.contains(agent));
            assert!(
                supports_isolated_profile_switch(*agent),
                "{} 在 Allow 表且不在 Deny 表，必须放行",
                agent.as_str()
            );
        }
        // 两表皆不命中（zcode 按阶段 049 收口不在白名单）→ false
        assert!(!supports_isolated_profile_switch(AgentKind::Zcode));
        // 全量自洽：ALL 13 平台逐一核对守卫结果 == (!Deny && Allow)
        for agent in AgentKind::ALL {
            let expected = !ISOLATED_SWITCH_DENY_AGENTS.contains(&agent)
                && ISOLATED_SWITCH_ALLOW_AGENTS.contains(&agent);
            assert_eq!(
                supports_isolated_profile_switch(agent),
                expected,
                "{} 守卫结果与双表语义不一致",
                agent.as_str()
            );
        }
    }

    #[test]
    fn build_host_default_shell_cmd_strips_all_ten_new_isolation_env_keys() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("work dir");
        fs::create_dir_all(&cwd).unwrap();
        let argv = vec![
            "claude".to_string(),
            "--resume".to_string(),
            "ses-1".to_string(),
        ];
        let cmd = build_host_default_shell_cmd(tmp.path(), &cwd, &argv);

        // AT2 条款②：新补 10 个隔离环境键逐一经产物 `env -u` 全覆盖
        for key in [
            "PI_CODING_AGENT_DIR",
            "OMP_AGENT_DIR",
            "OMP_CODING_AGENT_DIR",
            "KIMI_CODE_HOME",
            "AGENT_PANEL_INSTANCE_DIR",
            "AGY_SHIM_BYPASS",
            "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
            "KIMI_API_KEY",
            "DEEPSEEK_API_KEY",
            "OPENAI_BASE_URL",
        ] {
            assert!(
                cmd.contains(&format!("-u {key} ")),
                "STRIP_ENV_KEYS 产物缺少 -u {key}"
            );
        }
        // 既有键不回退（抽查处回归）
        for key in ["ANTHROPIC_API_KEY", "CODEX_HOME", "XDG_CONFIG_HOME"] {
            assert!(cmd.contains(&format!("-u {key} ")));
        }
        // 键总数 = 21 既有 + 10 新增 + 4 D-017 shim 逃生阀（四平台
        // *_SHIM_BYPASS），杜绝重复或遗漏
        assert_eq!(cmd.matches(" -u ").count(), 35);
        // D-017：四平台 shim 逃生阀同步剥除（宿主默认壳绝不能带旧 bypass env）
        for key in [
            "CLAUDE_SHIM_BYPASS",
            "CODEX_SHIM_BYPASS",
            "KIMI_SHIM_BYPASS",
            "GROK_SHIM_BYPASS",
        ] {
            assert!(
                cmd.contains(&format!("-u {key} ")),
                "STRIP_ENV_KEYS 产物缺少 -u {key}"
            );
        }
        // 命令形态保持：cd 前缀 + HOME 注入 + 原样 argv
        assert!(cmd.starts_with(&format!(
            "cd {} && env -u ",
            shell_quote(&cwd.display().to_string())
        )));
        assert!(cmd.contains(&format!(
            "HOME={}",
            shell_quote(&tmp.path().display().to_string())
        )));
        assert!(cmd.ends_with("'claude' '--resume' 'ses-1'"));
    }

    #[tokio::test]
    async fn find_herdr_space_for_cwd_falls_back_to_projects_registry() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".config").join("codinghub")).unwrap();
        let project_dir = tmp.path().join("work").join("codinghub-demo");
        fs::create_dir_all(&project_dir).unwrap();
        fs::write(
            home.join(".config").join("codinghub").join("projects.json"),
            json!({ "projects": [ { "dir": project_dir.display().to_string(), "mode": "M" } ] })
                .to_string(),
        )
        .unwrap();

        // AT2 条款④：herdr 不可达（假 socket 路径）→ 无活终端命中 →
        // 回落读总台在管项目记录表，cwd 即已登记项目根 → 返回目录名作 herdr.space
        let herdr = HerdrClient::with_socket(home.clone(), tmp.path().join("missing.sock"));
        assert_eq!(
            find_herdr_space_for_cwd(&herdr, &project_dir, &home)
                .await
                .as_deref(),
            Some("codinghub-demo")
        );

        // cwd 在已登记项目子目录下同样命中
        let sub = project_dir.join("repo").join("src");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            find_herdr_space_for_cwd(&herdr, &sub, &home)
                .await
                .as_deref(),
            Some("codinghub-demo")
        );

        // cwd 不在已登记项目下 → None
        let other = tmp.path().join("elsewhere");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(find_herdr_space_for_cwd(&herdr, &other, &home).await, None);

        // legacy：无 codinghub/projects.json 时回落 ~/.config/multi-cli/projects.json
        let legacy_home = tmp.path().join("home-legacy");
        let legacy_project = tmp.path().join("work").join("legacy-proj");
        fs::create_dir_all(legacy_home.join(".config").join("multi-cli")).unwrap();
        fs::create_dir_all(&legacy_project).unwrap();
        fs::write(
            legacy_home
                .join(".config")
                .join("multi-cli")
                .join("projects.json"),
            json!({ "projects": [ { "dir": legacy_project.display().to_string() } ] }).to_string(),
        )
        .unwrap();
        let legacy_herdr =
            HerdrClient::with_socket(legacy_home.clone(), tmp.path().join("missing2.sock"));
        assert_eq!(
            find_herdr_space_for_cwd(&legacy_herdr, &legacy_project, &legacy_home)
                .await
                .as_deref(),
            Some("legacy-proj"),
            "codinghub/projects.json 缺席时回落 multi-cli/projects.json"
        );
    }

    #[test]
    fn fresh_bash_shell_readiness_predicates_gate_command_injection() {
        // AT2 条款③（辅助判据）：空壳就绪 / Agent 已启动两个纯函数判据
        let live = |pid: Option<u32>, foreground: Option<Value>| HerdrTerminal {
            address: "t-fresh".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: None,
            cwd: "/tmp".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid,
            foreground,
        };
        // 空闲 bash（fg == shell pid）→ 就绪可注入；前台无 Agent
        let idle = live(
            Some(100),
            Some(json!({ "pid": 100, "argv": ["/bin/bash"] })),
        );
        assert!(fresh_bash_shell_ready(&idle));
        assert!(!fresh_shell_has_agent_in_foreground(&idle));
        // PTY 子进程尚未 spawn（pid 缺失）→ 未就绪
        assert!(!fresh_bash_shell_ready(&live(None, None)));
        // 前台已是 Agent 进程 → 不再是空壳；视为 Agent 已启动
        let agent_fg = live(
            Some(100),
            Some(json!({ "pid": 200, "argv": ["claude", "--resume", "ses-1"] })),
        );
        assert!(!fresh_bash_shell_ready(&agent_fg));
        assert!(fresh_shell_has_agent_in_foreground(&agent_fg));
        // 前台是 run-session.sh 启动包装器 → 空壳已被占用，但算 Agent 已启动
        let wrapper_fg = live(
            Some(100),
            Some(json!({
                "pid": 300,
                "argv": ["bash", "-c", "bash '/x/instances/i-1/run-session.sh'; exec /bin/bash"]
            })),
        );
        assert!(!fresh_bash_shell_ready(&wrapper_fg));
        assert!(fresh_shell_has_agent_in_foreground(&wrapper_fg));
        // 非 live 终端一律未就绪
        let mut dead = idle.clone();
        dead.state = "finished".into();
        assert!(!fresh_bash_shell_ready(&dead));
    }

    /// I-087：剥 ANSI 转义与纯 bash 提示符行后提取 `modelProviderNotConfigured`
    /// 真实报错；带内容的命令回显行非纯提示符，保留为上下文。
    #[test]
    fn extract_shell_failure_snippet_strips_ansi_and_bash_prompts() {
        let screen = concat!(
            "\x1b[?2004h\x1b[?1000l\x1b[0m alex@dev:~/proj$ \x1b[?2004l\r\n",
            "bash /tmp/x/run.sh\r\n",
            "\x1b[1;31mERROR\x1b[0m: modelProviderNotConfigured: provider `relay` 缺少 api key\r\n",
            "\r\n",
            "alex@dev:~$ ",
        );
        let snippet = extract_shell_failure_snippet(screen);
        assert!(
            snippet.contains("modelProviderNotConfigured"),
            "必须提取真实报错: {snippet:?}"
        );
        assert!(!snippet.contains('\x1b'), "必须剥除全部 ANSI 转义序列");
        assert!(!snippet.contains("alex@dev"), "纯 bash 提示符行必须剔除: {snippet:?}");
        // 提示符后带输入内容的行非纯提示符，保留上下文
        assert!(snippet.contains("bash /tmp/x/run.sh"));
        assert_eq!(snippet.matches(" | ").count(), 1, "仅剩两行以 | 串联");
    }

    /// I-087：空/纯空白屏幕提取为空串；超过 5 行时只保留最后 5 行非提示符行。
    #[test]
    fn extract_shell_failure_snippet_keeps_last_five_lines_and_handles_blank() {
        assert_eq!(extract_shell_failure_snippet(""), "");
        assert_eq!(extract_shell_failure_snippet("\n\n   \n"), "");
        assert_eq!(extract_shell_failure_snippet("alex@dev:~$\nroot@srv:/#\n"), "");

        let mut screen = String::new();
        for i in 1..=8 {
            screen.push_str(&format!("line-{i}\n"));
        }
        let snippet = extract_shell_failure_snippet(&screen);
        for i in 4..=8 {
            assert!(snippet.contains(&format!("line-{i}")), "缺 line-{i}: {snippet:?}");
        }
        assert!(!snippet.contains("line-3"), "只保留最后 5 行: {snippet:?}");
        assert_eq!(snippet.matches(" | ").count(), 4, "最后 5 行以 | 串联");
    }
}
