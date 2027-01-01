//! WebSocket endpoint (`/ws`) and Track B HTTP endpoints bridging Axum to `SessionHub`.
//!
//! Enforces `BACKPRESSURE_HARD_LIMIT` (`OUTPUT_HARD_BYTES + LARGE_REPLY_BYTES`) via an
//! atomic buffered-byte counter, resolves caller role strictly from the trusted `:7320`-injected
//! `X-CodingHub-Role` header (fail-closed on missing/unknown/conflicting headers), drives
//! `SessionHub::on_client_drain`, and cleanly calls `SessionHub::close_client` on disconnect.

use crate::session_hub::{
    ClientMeta, ClientSink, ConversationQuery, ImageQuery, OutboundFrame, SearchQuery, SendOutcome,
    ToolOutputQuery, BACKPRESSURE_HARD_LIMIT,
};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

#[derive(Debug, Default, Deserialize)]
pub struct WsQuery {
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub bridge: bool,
    #[serde(default)]
    pub machine_events: bool,
    pub surface: Option<String>,
    pub ingress: Option<String>,
}

struct WsClientSink {
    tx: mpsc::UnboundedSender<OutboundFrame>,
    buffered: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
}

impl WsClientSink {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<OutboundFrame>, Arc<AtomicUsize>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let buffered = Arc::new(AtomicUsize::new(0));
        let sink = Arc::new(Self {
            tx,
            buffered: Arc::clone(&buffered),
            closed: Arc::new(AtomicBool::new(false)),
        });
        (sink, rx, buffered)
    }
}

impl ClientSink for WsClientSink {
    fn try_send(&self, frame: OutboundFrame) -> SendOutcome {
        if self.closed.load(Ordering::Acquire) {
            return SendOutcome::Closed;
        }
        let frame_bytes = match &frame {
            OutboundFrame::Text(s) => s.len(),
            OutboundFrame::Binary(b) => b.len(),
            OutboundFrame::Close { .. } => 0,
        };
        let prev = self.buffered.fetch_add(frame_bytes, Ordering::AcqRel);
        if prev.saturating_add(frame_bytes) > BACKPRESSURE_HARD_LIMIT {
            self.buffered.fetch_sub(frame_bytes, Ordering::AcqRel);
            self.close(4008, "backpressure limit exceeded");
            return SendOutcome::Closed;
        }
        match self.tx.send(frame) {
            Ok(()) => SendOutcome::Sent,
            Err(_) => {
                self.buffered.fetch_sub(frame_bytes, Ordering::AcqRel);
                self.closed.store(true, Ordering::Release);
                SendOutcome::Closed
            }
        }
    }

    fn buffered_bytes(&self) -> usize {
        self.buffered.load(Ordering::Acquire)
    }

    fn close(&self, code: u16, reason: &str) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(OutboundFrame::Close {
                code,
                reason: reason.to_string(),
            });
        }
    }
}

/// Resolves the caller's role strictly from the trusted `:7320`-injected `X-CodingHub-Role` header.
/// Missing, unrecognized, or multiple/conflicting headers fail closed to read-only (`false`) (S24).
pub fn is_drive_role_header(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all("x-codinghub-role").iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    first
        .to_str()
        .map(|s| s.trim().eq_ignore_ascii_case("drive"))
        .unwrap_or(false)
}

/// Returns the resolved role string (`"drive"` or `"watch"`) for `/api/health` and diagnostics (S22/S24).
pub fn resolved_role_name(headers: &HeaderMap) -> &'static str {
    if is_drive_role_header(headers) {
        "drive"
    } else {
        "watch"
    }
}

// Flat query structs (no `#[serde(flatten)]` so `serde_urlencoded` never fails with 400).
#[derive(Debug, Default, Deserialize)]
pub struct PaneConversationParams {
    pub pane_id: Option<String>,
    pub before: Option<String>,
    pub since: Option<String>,
    pub from: Option<String>,
    pub history_id: Option<String>,
    pub prompts: Option<String>,
}

pub async fn get_pane_conversation(
    Query(params): Query<PaneConversationParams>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let Some(pane_id) = params.pane_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return crate::routes::api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    };
    let prompts = params
        .prompts
        .as_deref()
        .and_then(|s| s.trim().parse::<f64>().ok());
    let query = ConversationQuery {
        before: params.before,
        since: params.since,
        from: params.from,
        history_id: params.history_id,
        prompts,
    };
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    state
        .session_hub
        .conversation_get(pane_id, &query, if_none_match)
        .await
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct PaneToolOutputParams {
    pub pane_id: Option<String>,
    #[serde(rename = "ref", alias = "tool_ref")]
    pub tool_ref: Option<String>,
}

pub async fn get_pane_conversation_tool_output(
    Query(params): Query<PaneToolOutputParams>,
    State(state): State<AppState>,
) -> Response {
    let Some(pane_id) = params.pane_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return crate::routes::api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    };
    let query = ToolOutputQuery {
        tool_ref: params.tool_ref,
    };
    state
        .session_hub
        .conversation_tool_output(pane_id, &query)
        .await
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct PaneSearchParams {
    pub pane_id: Option<String>,
    pub q: Option<String>,
}

pub async fn get_pane_conversation_search(
    Query(params): Query<PaneSearchParams>,
    State(state): State<AppState>,
) -> Response {
    let Some(pane_id) = params.pane_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return crate::routes::api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    };
    let query = SearchQuery { q: params.q };
    state
        .session_hub
        .conversation_search(pane_id, &query)
        .await
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct PaneImageParams {
    pub pane_id: Option<String>,
    #[serde(rename = "ref", alias = "image_ref")]
    pub image_ref: Option<String>,
}

pub async fn get_pane_conversation_image(
    Query(params): Query<PaneImageParams>,
    State(state): State<AppState>,
) -> Response {
    let Some(pane_id) = params.pane_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return crate::routes::api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    };
    let query = ImageQuery {
        image_ref: params.image_ref,
    };
    state
        .session_hub
        .conversation_image(pane_id, &query)
        .await
        .into_response()
}

pub async fn get_pane_summary(
    RawQuery(raw_query): RawQuery,
    State(state): State<AppState>,
) -> Response {
    let pane_ids: Vec<String> = raw_query
        .as_deref()
        .unwrap_or("")
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if k == "pane_id" && !v.trim().is_empty() {
                Some(percent_decode(v))
            } else {
                None
            }
        })
        .collect();
    state
        .session_hub
        .pane_summaries(&pane_ids)
        .await
        .into_response()
}

#[derive(Debug, Default, Deserialize)]
pub struct SinglePaneParams {
    pub pane_id: Option<String>,
}

pub async fn get_pane_prompt(
    Query(params): Query<SinglePaneParams>,
    State(state): State<AppState>,
) -> Response {
    state
        .session_hub
        .pane_prompt_get(params.pane_id.as_deref().unwrap_or(""))
        .await
        .into_response()
}

pub async fn post_pane_prompt_answer(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let pane_id = val.get("pane_id").and_then(Value::as_str).unwrap_or("").to_string();
    let prompt_id = val.get("prompt_id").and_then(Value::as_str).unwrap_or("").to_string();
    let option_index = val.get("option_index").and_then(Value::as_u64);
    let step_index = val.get("step_index").and_then(Value::as_u64);
    let has_custom_text = val
        .get("custom_text")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let reply = state.session_hub.pane_prompt_answer(val).await;
    let status = reply.status.as_u16();
    let error_code = if reply.status.is_success() {
        None
    } else {
        serde_json::from_slice::<Value>(&reply.body)
            .ok()
            .and_then(|v| v.get("error")?.get("code")?.as_str().map(str::to_string))
    };
    let outcome = error_code.as_deref().unwrap_or(if reply.status.is_success() { "ok" } else { "error" });
    if reply.status.is_success() {
        tracing::info!(
            pane_id = %pane_id,
            prompt_id = %prompt_id,
            ?option_index,
            ?step_index,
            has_custom_text,
            status,
            outcome,
            "prompt/answer"
        );
    } else {
        tracing::warn!(
            pane_id = %pane_id,
            prompt_id = %prompt_id,
            ?option_index,
            ?step_index,
            has_custom_text,
            status,
            error_code = %outcome,
            outcome,
            "prompt/answer"
        );
    }
    reply.into_response()
}

pub async fn post_pane_keys(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.session_hub.pane_keys(val).await.into_response()
}

pub async fn post_pane_input(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.session_hub.pane_input(val).await.into_response()
}

pub async fn get_pane_model(
    Query(params): Query<SinglePaneParams>,
    State(state): State<AppState>,
) -> Response {
    state
        .session_hub
        .pane_model_get(params.pane_id.as_deref().unwrap_or(""))
        .await
        .into_response()
}

pub async fn post_pane_model(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.session_hub.pane_model_post(val).await.into_response()
}

pub async fn post_pane_turn_cancel(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state
        .session_hub
        .pane_turn_action("cancel", val)
        .await
        .into_response()
}

pub async fn post_pane_turn_release(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state
        .session_hub
        .pane_turn_action("release", val)
        .await
        .into_response()
}

pub async fn post_pane_turn_cancel_children(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state
        .session_hub
        .pane_turn_action("cancel-children", val)
        .await
        .into_response()
}

pub async fn get_seen(State(state): State<AppState>) -> Response {
    state.session_hub.seen_get().await.into_response()
}

pub async fn post_seen(State(state): State<AppState>, body: Bytes) -> Response {
    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.session_hub.seen_post(val).await.into_response()
}

pub async fn get_ws(
    ws: WebSocketUpgrade,
    Query(query): Query<WsQuery>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let read_only = query.read_only || !is_drive_role_header(&headers);
    let meta = ClientMeta {
        connection_id: Uuid::new_v4().to_string(),
        read_only,
        bridge: query.bridge,
        machine_events: query.machine_events,
        surface: query.surface,
        ingress: query.ingress,
    };
    ws.on_upgrade(move |socket| handle_ws(socket, state, meta))
}

async fn handle_ws(mut socket: WebSocket, state: AppState, meta: ClientMeta) {
    let (sink, mut out_rx, buffered) = WsClientSink::new();

    let Ok(client_id) = state.session_hub.open_client(meta, sink).await else {
        return;
    };

    let mut close_code: u16 = 1000;
    loop {
        tokio::select! {
            outbound = out_rx.recv() => {
                let Some(frame) = outbound else {
                    break;
                };
                let (msg, bytes) = match frame {
                    OutboundFrame::Text(s) => {
                        let n = s.len();
                        (Message::Text(s.into()), n)
                    }
                    OutboundFrame::Binary(b) => {
                        let n = b.len();
                        (Message::Binary(b), n)
                    }
                    OutboundFrame::Close { code, reason } => {
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code,
                                reason: reason.into(),
                            })))
                            .await;
                        break;
                    }
                };
                if socket.send(msg).await.is_err() {
                    break;
                }
                let remaining = buffered
                    .fetch_sub(bytes, Ordering::AcqRel)
                    .saturating_sub(bytes);
                if remaining == 0 {
                    state.session_hub.on_client_drain(client_id);
                }
            }
            inbound = socket.recv() => {
                let Some(item) = inbound else {
                    break;
                };
                match item {
                    Ok(Message::Text(s)) => {
                        state
                            .session_hub
                            .on_client_message(client_id, Bytes::from(s.as_bytes().to_vec()), false)
                            .await;
                    }
                    Ok(Message::Binary(b)) => {
                        state
                            .session_hub
                            .on_client_message(client_id, b, true)
                            .await;
                    }
                    Ok(Message::Close(frame)) => {
                        if let Some(f) = frame {
                            close_code = f.code;
                        }
                        break;
                    }
                    Ok(Message::Ping(_) | Message::Pong(_)) => {}
                    Err(_) => {
                        close_code = 1006;
                        break;
                    }
                }
            }
        }
    }

    state.session_hub.close_client(client_id, close_code);
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(s) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(b) = u8::from_str_radix(s, 16) {
                    out.push(b);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
