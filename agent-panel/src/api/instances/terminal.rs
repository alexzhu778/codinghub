use super::*;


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

pub(super) async fn handle_ws_terminal(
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

    // B5-05: snapshot the terminal labels for the WS lock gate. Client
    // KIND_DATA frames are dropped (never forwarded to the PTY) while the
    // terminal is rotating/rotating_blocked or PTY-locked; the snapshot is
    // refreshed at most once per second while the socket stays connected.
    let mut lock_labels: BTreeMap<String, String> = state
        .herdr
        .get_terminal(&target)
        .await
        .map(|t| t.labels)
        .unwrap_or_default();
    let mut lock_checked_at = std::time::Instant::now();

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
                        if lock_checked_at.elapsed() >= std::time::Duration::from_secs(1) {
                            if let Ok(term) = state.herdr.get_terminal(&target).await {
                                lock_labels = term.labels;
                            }
                            lock_checked_at = std::time::Instant::now();
                        }
                        if ws_client_data_blocked(&lock_labels) {
                            // Locked: drop the frame, never forward to PTY.
                            continue;
                        }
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
                            if kind == KIND_DATA {
                                if lock_checked_at.elapsed() >= std::time::Duration::from_secs(1) {
                                    if let Ok(term) = state.herdr.get_terminal(&target).await {
                                        lock_labels = term.labels;
                                    }
                                    lock_checked_at = std::time::Instant::now();
                                }
                                if ws_client_data_blocked(&lock_labels) {
                                    continue;
                                }
                            }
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

pub(super) fn parse_close_reason(payload: &[u8]) -> Value {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .and_then(|v| v.get("reason").cloned())
        .unwrap_or(Value::Null)
}

pub(super) fn parse_ws_text_command(text: &str) -> Option<(u8, Vec<u8>)> {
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
pub(super) fn guard_lifecycle(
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

/// Default PTY-lock TTL in milliseconds, mirroring `scripts/pty-lock.mjs`
/// (`PTY_LOCK_DEFAULT_TTL_MS`, 10 minutes) for labels that carry no explicit
/// `codinghub.pty_lock_ttl`.
pub(super) const PTY_LOCK_DEFAULT_TTL_MS: i64 = 10 * 60_000;

pub(super) fn parse_epoch_ms(raw: i64) -> i64 {
    // Values >= 10^11 are millisecond epochs; smaller ones are second epochs.
    if raw >= 100_000_000_000 {
        raw
    } else {
        raw.saturating_mul(1000)
    }
}

pub(super) fn parse_lock_deadline_ms(raw: &str, now_ms: i64) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(iv) = trimmed.parse::<i64>() {
        return Some(parse_epoch_ms(iv));
    }
    if let Ok(fv) = trimmed.parse::<f64>() {
        if fv.is_finite() && fv > 0.0 {
            return Some(parse_epoch_ms(fv as i64));
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    let _ = now_ms;
    None
}

/// Whether the terminal's PTY lock is currently active, mirroring
/// `parsePtyLockFromLabels` in `scripts/pty-lock.mjs`: a non-empty
/// `codinghub.pty_lock` reason locks the terminal; when
/// `codinghub.pty_lock_at` (ms epoch) is present the lock expires
/// `codinghub.pty_lock_ttl` ms (default 10 min) after it. Deadline-shaped
/// values (epoch seconds/ms, RFC3339, or a JSON object with an `until`/
/// `expires_at`/... field) are also honoured as absolute deadlines.
/// A non-empty reason with no parseable timestamp stays locked.
pub(super) fn pty_lock_active_at(labels: &BTreeMap<String, String>, now_ms: i64) -> bool {
    let Some(raw) = labels
        .get("codinghub.pty_lock")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    // Project format first: locked-at + TTL sibling labels.
    if let Some(at_raw) = labels.get("codinghub.pty_lock_at") {
        if let Ok(at) = at_raw.trim().parse::<i64>() {
            let at_ms = parse_epoch_ms(at);
            let ttl_ms = labels
                .get("codinghub.pty_lock_ttl")
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|v| *v > 0)
                .map_or(PTY_LOCK_DEFAULT_TTL_MS, |v| {
                    // TTL labels written by lock.mjs are milliseconds; a
                    // small bare number is treated as seconds for safety.
                    if v < 10_000 {
                        v.saturating_mul(1000)
                    } else {
                        v
                    }
                });
            return now_ms.saturating_sub(at_ms) <= ttl_ms;
        }
    }
    // Deadline-shaped lock values.
    if let Some(deadline) = parse_lock_deadline_ms(raw, now_ms) {
        return deadline > now_ms;
    }
    if let Ok(val) = serde_json::from_str::<Value>(raw) {
        for key in ["until", "expires_at", "expiresAt", "expire_at", "deadline"] {
            if let Some(field) = val.get(key) {
                let as_text = match field {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                };
                if let Some(text) = as_text {
                    if let Some(deadline) = parse_lock_deadline_ms(&text, now_ms) {
                        return deadline > now_ms;
                    }
                }
            }
        }
        // JSON lock payload without a recognizable deadline: treat any
        // `locked: false` marker as unlocked, otherwise stay locked.
        if val.get("locked").and_then(Value::as_bool) == Some(false) {
            return false;
        }
    }
    true
}

pub(super) fn pty_lock_active(labels: &BTreeMap<String, String>) -> bool {
    pty_lock_active_at(labels, Utc::now().timestamp_millis())
}

/// Unified lock gate for terminal operations (B5-05): a `codinghub.lifecycle`
/// of `rotating`/`rotating_blocked` yields 409 with
/// `reason: "rotating" | "rotating_blocked"`; an unexpired
/// `codinghub.pty_lock` yields 423 with `reason: "pty_lock"` — both through
/// `ApiError::terminal_locked` (`code: "terminal_locked"`).
pub(super) fn guard_terminal_labels_unlocked(labels: &BTreeMap<String, String>) -> Result<(), ApiError> {
    if let Some(lifecycle) = extract_codinghub_lifecycle(labels) {
        return Err(ApiError::terminal_locked(
            StatusCode::CONFLICT,
            format!(
                "目标终端正处于会话新生（{lifecycle}）状态，已拒止发送/终止等操作；请等待新生完成或使用 kill?force=true 强制终止"
            ),
            lifecycle,
        ));
    }
    if pty_lock_active(labels) {
        return Err(ApiError::terminal_locked(
            StatusCode::LOCKED,
            "目标终端处于 PTY 锁定（pty_lock）状态，已拒止操作；请等待锁过期或使用 kill?force=true 强制终止",
            "pty_lock",
        ));
    }
    Ok(())
}

pub(super) fn guard_terminal_unlocked(term: &HerdrTerminal) -> Result<(), ApiError> {
    guard_terminal_labels_unlocked(&term.labels)
}

/// WS input gate (B5-05): client `KIND_DATA` frames are dropped while the
/// terminal is locked — they must never reach the PTY during rotation or a
/// PTY lock. Resize/focus frames are unaffected.
pub(super) fn ws_client_data_blocked(labels: &BTreeMap<String, String>) -> bool {
    guard_terminal_labels_unlocked(labels).is_err()
}

/// Kill gate (B5-05): `force == true` is the admin escape hatch that bypasses
/// the lock gate entirely; otherwise the unified terminal-lock guard applies.
pub(super) fn guard_kill_terminal(term: &HerdrTerminal, force: bool) -> Result<(), ApiError> {
    if force {
        Ok(())
    } else {
        guard_terminal_unlocked(term)
    }
}

/// Fetch-then-guard used by the send/interrupt handlers: when the terminal
/// lookup itself fails, the underlying herdr operation is allowed to surface
/// the real error instead of being masked by the lock gate.
pub(super) async fn guard_terminal_unlocked_by_target(
    state: &AppState,
    target: &str,
) -> Result<(), ApiError> {
    match state.herdr.get_terminal(target).await {
        Ok(term) => guard_terminal_unlocked(&term),
        Err(_) => Ok(()),
    }
}

/// T140（I-322/I-323）：四家原生环境唯一名单——`launch_instance` /
/// `resume_session` / `switch_instance_profile` / `restart_instance` 共用。
/// 名单内平台一律直接使用宿主原生环境新建/续接，不按面板账户卡启动。
pub(crate) const NATIVE_HOST_ONLY_AGENTS: &[AgentKind] = &[
    AgentKind::Pi,
    AgentKind::Omp,
    AgentKind::Opencode,
    AgentKind::Copilot,
];

/// I-076：单卡隔离换号/选鉴权恢复不可用硬禁表（与前端
/// `web/src/constants/agents.ts` 的 ISOLATED_SWITCH_DENY_AGENTS 同源）：多厂商
/// 并存防呆，这些平台前端一律隐藏入口，后端在此 400 兜底拦截。
/// T140：与 `NATIVE_HOST_ONLY_AGENTS` 四家名单对齐（补入 Copilot）。
pub(crate) const ISOLATED_SWITCH_DENY_AGENTS: &[AgentKind] = NATIVE_HOST_ONLY_AGENTS;

/// I-076：允许单卡隔离换号/选鉴权恢复的平台白名单（AGENT_ORDER 中除 Deny 表外
/// 支持多账号隔离目录换号的平台，与前端 ALLOW 表同源；zcode 已按阶段 049 收口，
/// 不在任何可见列表/白名单中）。T140：Copilot 已移出白名单（归四家原生名单）。
pub(crate) const ISOLATED_SWITCH_ALLOW_AGENTS: &[AgentKind] = &[
    AgentKind::Antigravity,
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Gemini,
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
    guard_terminal_unlocked_by_target(&state, &target).await?;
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
    guard_terminal_unlocked_by_target(&state, &target).await?;
    state.herdr.send_keys(&target, body.keys).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn interrupt(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> Result<Json<Value>, ApiError> {
    guard_terminal_unlocked_by_target(&state, &target).await?;
    let res = state.herdr.interrupt(&target).await?;
    Ok(Json(json!({
        "ok": true,
        "outcome": res.get("outcome").cloned().unwrap_or(Value::Null),
    })))
}
