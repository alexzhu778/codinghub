//! HTTP route handlers for `/api/pane/*` and `/api/seen`.
//!
//! Covers every domain HTTP route without fake-success stubs:
//! - `GET /api/pane/prompt` & `POST /api/pane/prompt/answer` (via `ovis-prompt-answer::handle_prompt_request`)
//! - `POST /api/pane/keys` (per-pane serialize, settle, Claude rewind dialog ALLOWED so `Esc` closes it)
//! - `POST /api/pane/input` (per-pane serialize, Claude rewind `409 rewind_dialog_open`, `person_typed`, `plain_posix_shell` `\r?\n -> \r`)
//! - `GET /api/pane/model` & `POST /api/pane/model` (`ovis-conv-aux::pane_model::handle_pane_model_request` + async `confirm_claude_model_switch`)
//! - `POST /api/pane/turn/cancel`, `POST /api/pane/turn/release`, `POST /api/pane/turn/cancel-children` (`AcpHost`)
//! - `GET /api/seen` & `POST /api/seen` (`SeenStore`)

use axum::http::StatusCode;
use js_blank::js_trim;
use ovis_conv_aux::pane_model::{
    ModelControl, PaneModelRequest, PaneModelSources, handle_pane_model_request,
};
use ovis_pane_io_helpers::http::herdr_error_status;
use ovis_prompt_detect::claude_rewind_open;
use ovis_workspace_readers::shell_agent::plain_posix_shell;
use serde_json::{Value, json};

use crate::seen::{SeenStore, handle_seen_get, handle_seen_post};
use crate::traits::{AcpHost, ConversationHost, HttpReply};

/// Normalized HTTP request accepted by [`crate::SessionCore::handle_http`].
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub read_only: bool,
}

impl HttpRequest {
    #[must_use]
    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Checks if a write HTTP route must be rejected with `403 read_only`.
#[must_use]
pub fn check_write_allowed(read_only: bool) -> Option<HttpReply> {
    if read_only {
        Some(HttpReply::api_error(
            StatusCode::FORBIDDEN,
            "read_only",
            "This device can only watch.",
        ))
    } else {
        None
    }
}

/// Maps a `herdr` error code to an HTTP `StatusCode` using `ovis-pane-io-helpers::http::herdr_error_status`.
#[must_use]
pub fn status_from_herdr_code(code: &str) -> StatusCode {
    match code {
        "write_uncertain" => StatusCode::GATEWAY_TIMEOUT,
        "overloaded" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::from_u16(herdr_error_status(code)).unwrap_or(StatusCode::BAD_GATEWAY),
    }
}

/// Validates and normalizes `POST /api/pane/input` text for plain POSIX shells (`\r?\n -> \r`).
#[must_use]
pub fn normalize_pane_input_text(text: &str, command: Option<&str>, agent: Option<&str>) -> String {
    let is_plain_posix = if agent.is_none() {
        match command {
            Some(cmd) if !js_trim(cmd).is_empty() => {
                let argv: Vec<&str> = cmd.split_whitespace().collect();
                plain_posix_shell(&argv)
            }
            _ => false,
        }
    } else {
        false
    };

    if is_plain_posix {
        let mut out = String::with_capacity(text.len());
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                out.push('\r');
                i += 2;
            } else if bytes[i] == b'\n' {
                out.push('\r');
                i += 1;
            } else if let Some(ch) = text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        out
    } else {
        text.to_owned()
    }
}

/// Checks whether a Claude pane currently shows the rewind dialog (`POST /api/pane/input` returns `409 rewind_dialog_open`).
#[must_use]
pub fn detect_claude_rewind_conflict(agent: Option<&str>, screen: &str) -> Option<HttpReply> {
    if agent == Some("claude") && claude_rewind_open(screen) {
        Some(HttpReply::api_error(
            StatusCode::CONFLICT,
            "rewind_dialog_open",
            "Claude Code rewind dialog is open on this pane",
        ))
    } else {
        None
    }
}

/// Detects whether a double-Escape key sequence opened Claude's rewind dialog on screen.
#[must_use]
pub fn detect_claude_rewind_after_keys<F>(
    agent: Option<&str>,
    keys: &[String],
    mut read_screen: F,
) -> bool
where
    F: FnMut() -> Option<String>,
{
    if agent != Some("claude") {
        return false;
    }
    let esc_count = keys
        .iter()
        .filter(|k| matches!(k.as_str(), "Escape" | "Esc" | "escape" | "esc"))
        .count();
    if esc_count < 2 {
        return false;
    }
    read_screen().is_some_and(|s| claude_rewind_open(&s))
}

struct SessionModelSources {
    read_only: bool,
    control: Option<Box<dyn ModelControl + Send + Sync>>,
    reason: Option<String>,
}

impl PaneModelSources for SessionModelSources {
    fn read_only(&self) -> bool {
        self.read_only
    }

    fn control(
        &mut self,
        _pane_id: &str,
    ) -> ovis_conv_aux::Result<Option<Box<dyn ModelControl + '_>>> {
        struct RefControl<'a>(&'a mut (dyn ModelControl + Send + Sync));
        impl ModelControl for RefControl<'_> {
            fn read(
                &mut self,
            ) -> ovis_conv_aux::Result<Option<ovis_conv_aux::pane_model::PaneModelState>>
            {
                self.0.read()
            }
            fn change(
                &mut self,
                target: &ovis_conv_aux::pane_model::ModelChangeTarget,
            ) -> ovis_conv_aux::Result<()> {
                self.0.change(target)
            }
        }
        Ok(self
            .control
            .as_deref_mut()
            .map(|c| Box::new(RefControl(c)) as Box<dyn ModelControl + '_>))
    }

    fn in_terminal(&mut self, _pane_id: &str) -> Option<String> {
        self.reason.clone()
    }
}

/// Outcome of [`handle_pane_model_route`]: the HTTP reply plus an optional `(pane_id, model)` pair
/// when `POST /api/pane/model` succeeded with `confirm_claude: true` so the caller can `.await`
/// `confirm_claude_model_switch` on the actor without ever calling `block_on` in async code.
pub struct PaneModelRouteOutcome {
    pub reply: HttpReply,
    pub confirm_claude: Option<(String, String)>,
}

/// Handles `GET /api/pane/model` and `POST /api/pane/model` via `ovis-conv-aux::pane_model`.
pub async fn handle_pane_model_route(
    req: &HttpRequest,
    acp: Option<&dyn AcpHost>,
    conv: Option<&dyn ConversationHost>,
) -> PaneModelRouteOutcome {
    let parsed_body: Option<Value> = if req.method == "POST" {
        if let Some(reply) = check_write_allowed(req.read_only) {
            return PaneModelRouteOutcome {
                reply,
                confirm_claude: None,
            };
        }
        match serde_json::from_slice(&req.body) {
            Ok(v) => Some(v),
            Err(_) => {
                return PaneModelRouteOutcome {
                    reply: HttpReply::api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_json",
                        "The body is not JSON",
                    ),
                    confirm_claude: None,
                };
            }
        }
    } else {
        None
    };

    let pane_id = if req.method == "GET" {
        req.query_param("pane_id").unwrap_or("").to_owned()
    } else {
        parsed_body
            .as_ref()
            .and_then(|v| v.get("pane_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };

    let control: Option<Box<dyn ModelControl + Send + Sync>> = if let Some(h) = acp {
        h.model_control(&pane_id)
    } else {
        None
    };
    let control = match control {
        Some(c) => Some(c),
        None => match conv {
            Some(c) if !pane_id.is_empty() => c.terminal_model_control(&pane_id).await,
            _ => None,
        },
    };
    let reason = match conv {
        Some(c) if !pane_id.is_empty() => c.terminal_model_reason(&pane_id).await,
        _ => None,
    };

    if !pane_id.is_empty() && control.is_none() && reason.is_none() {
        return PaneModelRouteOutcome {
            reply: HttpReply::api_error(
                StatusCode::NOT_FOUND,
                "no_model_control",
                format!("model control unavailable for pane {pane_id}"),
            ),
            confirm_claude: None,
        };
    }

    let mut sources = SessionModelSources {
        read_only: req.read_only,
        control,
        reason,
    };
    let pm_req = PaneModelRequest {
        method: req.method.clone(),
        pathname: req.path.clone(),
        pane_id_query: req.query_param("pane_id").map(ToOwned::to_owned),
        body: parsed_body.clone(),
    };
    let Some(resp) = handle_pane_model_request(&pm_req, &mut sources) else {
        return PaneModelRouteOutcome {
            reply: HttpReply::api_error(StatusCode::NOT_FOUND, "not_found", "Unknown model route"),
            confirm_claude: None,
        };
    };
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let confirm_claude = if status.is_success()
        && req.method == "POST"
        && let Some(val) = parsed_body.as_ref()
        && val.get("confirm_claude").and_then(Value::as_bool) == Some(true)
    {
        let model = val
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Some((pane_id, model))
    } else {
        None
    };
    PaneModelRouteOutcome {
        reply: HttpReply::json(status, &resp.body),
        confirm_claude,
    }
}

/// Handles `POST /api/pane/turn/cancel`, `/api/pane/turn/release`, and `/api/pane/turn/cancel-children`.
pub async fn handle_pane_turn_route(
    action: &str,
    raw_body: &[u8],
    read_only: bool,
    acp: Option<&dyn AcpHost>,
) -> HttpReply {
    if let Some(reply) = check_write_allowed(read_only) {
        return reply;
    }
    let body: Value = match serde_json::from_slice(raw_body) {
        Ok(v) => v,
        Err(_) => {
            return HttpReply::api_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "The body is not JSON",
            );
        }
    };
    let pane_id = body
        .get("pane_id")
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty());
    let Some(pane_id) = pane_id else {
        return HttpReply::api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    };
    let Some(acp) = acp else {
        return HttpReply::api_error(
            StatusCode::NOT_IMPLEMENTED,
            "acp_unavailable",
            "ACP host is not attached to this session core",
        );
    };

    match action {
        "cancel" => {
            let Some(child) = acp.for_pane(pane_id) else {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "no_acp_child",
                    "No ACP child registered for this pane",
                );
            };
            let Some(session_id) = child.session.as_deref() else {
                return HttpReply::api_error(
                    StatusCode::CONFLICT,
                    "no_acp_session",
                    "ACP child has no active session",
                );
            };
            match acp.hold(pane_id, session_id).await {
                Ok(generation) => HttpReply::json(
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "pane_id": pane_id,
                        "session_id": session_id,
                        "generation": generation,
                    }),
                ),
                Err(err) => HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "turn_cancel_failed",
                    err.to_string(),
                ),
            }
        }
        "release" => {
            let generation = body.get("generation").and_then(Value::as_i64);
            let Some(gen_val) = generation.filter(|&g| g >= 0) else {
                return HttpReply::api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_generation",
                    "generation must be a non-negative integer",
                );
            };
            let Some(child) = acp.for_pane(pane_id) else {
                return HttpReply::api_error(
                    StatusCode::NOT_FOUND,
                    "no_acp_child",
                    "No ACP child registered for this pane",
                );
            };
            let Some(session_id) = child.session.as_deref() else {
                return HttpReply::api_error(
                    StatusCode::CONFLICT,
                    "no_acp_session",
                    "ACP child has no active session",
                );
            };
            if child.hold_generation.is_some_and(|g| g != gen_val) {
                return HttpReply::api_error(
                    StatusCode::CONFLICT,
                    "stale_generation",
                    "The pane's ACP generation has already advanced",
                );
            }
            match acp.release(pane_id, session_id, gen_val).await {
                Ok(val) => HttpReply::json(StatusCode::OK, &val),
                Err(err) => HttpReply::api_error(
                    StatusCode::BAD_GATEWAY,
                    "turn_release_failed",
                    err.to_string(),
                ),
            }
        }
        "cancel-children" => match acp.children_of(pane_id).await {
            Ok(snapshot) => {
                let mut cancelled = Vec::new();
                for child in &snapshot.ready {
                    if let Some(session_id) = child.session.as_deref()
                        && acp.hold(&child.terminal, session_id).await.is_ok()
                    {
                        cancelled.push(child.terminal.clone());
                    }
                }
                HttpReply::json(
                    StatusCode::OK,
                    &json!({
                        "pane_id": pane_id,
                        "cancelled": cancelled,
                        "opening": snapshot.opening,
                        "count": cancelled.len(),
                    }),
                )
            }
            Err(err) => HttpReply::api_error(
                StatusCode::BAD_GATEWAY,
                "turn_cancel_children_failed",
                err.to_string(),
            ),
        },
        _ => HttpReply::api_error(StatusCode::NOT_FOUND, "not_found", "Unknown turn route"),
    }
}

/// Dispatches `GET /api/seen` and `POST /api/seen`.
pub async fn handle_seen_route(req: &HttpRequest, store: &SeenStore) -> HttpReply {
    match req.method.as_str() {
        "GET" => handle_seen_get(store),
        "POST" => handle_seen_post(store, &req.body, req.read_only).await,
        _ => HttpReply::api_error(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Use GET or POST for /api/seen",
        ),
    }
}
