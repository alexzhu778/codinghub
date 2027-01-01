//! HTTP/handler request routing and response shaping (`handle_prompt_request`) for
//! `GET /api/pane/prompt` and `POST /api/pane/prompt/answer`.

use js_blank::js_trim;
use ovis_approvals_hub::acp_prompt;
use ovis_dialogs_core::shared::{InteractivePrompt, PromptAnswer};
use ovis_opencode_core::opencode_prompt::OpenCodePromptState;
use ovis_prompt_detect::{
    is_resting_for_suggestion, parse_agent_suggestion, read_prompt, supports_suggestions,
    with_held_permission, with_plan_file, PromptTracker, ReadKnownOptions, SettleMode,
    SUGGESTION_READ_MS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::answer::{answer_prompt, restored_on_live_screen, PromptAnswerOptions};
use crate::error::PromptAnswerError;
use crate::host::{AnswerLogEntry, PromptAnswerHost};

/// Inbound HTTP-like request descriptor for `/api/pane/prompt` and `/api/pane/prompt/answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptHttpRequest {
    pub method: String,
    pub pathname: String,
    pub pane_id_query: Option<String>,
    pub plan_query: Option<String>,
    pub body: Option<String>,
}

impl PromptHttpRequest {
    /// Constructs a `GET /api/pane/prompt?pane_id=...` request.
    #[must_use]
    pub fn get_prompt(pane_id: impl Into<String>, plan_query: Option<String>) -> Self {
        Self {
            method: "GET".to_string(),
            pathname: "/api/pane/prompt".to_string(),
            pane_id_query: Some(pane_id.into()),
            plan_query,
            body: None,
        }
    }

    /// Constructs a `POST /api/pane/prompt/answer` request with a JSON body.
    #[must_use]
    pub fn post_answer(body: impl Into<String>) -> Self {
        Self {
            method: "POST".to_string(),
            pathname: "/api/pane/prompt/answer".to_string(),
            pane_id_query: None,
            plan_query: None,
            body: Some(body.into()),
        }
    }
}

/// Outbound HTTP-like JSON response matching Ovis `server/prompt.ts` & `server/http.ts`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptHttpResponse {
    pub status: u16,
    pub body: Value,
}

impl PromptHttpResponse {
    #[must_use]
    pub fn ok_json(body: Value) -> Self {
        Self { status: 200, body }
    }

    #[must_use]
    pub fn error(status: u16, code: &str, message: &str) -> Self {
        Self {
            status,
            body: json!({
                "error": {
                    "code": code,
                    "message": message,
                }
            }),
        }
    }

    #[must_use]
    pub fn from_error(err: &PromptAnswerError) -> Self {
        let (status, code) = err.http_status_and_code();
        Self::error(status, code, &err.to_string())
    }

    /// Returns `true` when `status` is 2xx.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Extracts `error.code` if this is an error response.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        self.body
            .get("error")
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
    }
}

/// JSON payload returned by `GET /api/pane/prompt` (`PanePromptResponse`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanePromptResponse {
    pub prompt: Option<InteractivePrompt>,
    pub suggestion: Option<String>,
    pub restored: Option<String>,
}

/// Formats the single-line audit log (`logAnswer` in `server/prompt.ts`).
#[must_use]
pub fn format_answer_log_line(entry: &AnswerLogEntry) -> String {
    let prefix: String = entry.pane_id.chars().take(80).collect();
    let pane_json = serde_json::to_string(&prefix).unwrap_or_else(|_| "\"\"".to_string());
    match entry.record.as_deref() {
        Some(rec) => format!(
            "[prompt/answer] pane={pane_json} prompt_matched={} outcome={} record={rec}",
            entry.matched, entry.outcome
        ),
        None => format!(
            "[prompt/answer] pane={pane_json} prompt_matched={} outcome={}",
            entry.matched, entry.outcome
        ),
    }
}

/// Handles `GET /api/pane/prompt` and `POST /api/pane/prompt/answer` (`handlePromptRequest` in
/// `server/prompt.ts`).
///
/// Returns `None` for any other pathname.
pub fn handle_prompt_request<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    request: &PromptHttpRequest,
    options: &PromptAnswerOptions,
) -> Option<PromptHttpResponse> {
    if request.pathname != "/api/pane/prompt" && request.pathname != "/api/pane/prompt/answer" {
        return None;
    }

    if request.pathname == "/api/pane/prompt" {
        if request.method != "GET" {
            return Some(PromptHttpResponse::error(
                400,
                "method_not_allowed",
                "GET is required.",
            ));
        }
        let pane_id = request
            .pane_id_query
            .as_deref()
            .map(js_trim)
            .filter(|s| !s.is_empty());
        let Some(pane_id) = pane_id else {
            return Some(PromptHttpResponse::error(
                400,
                "missing_pane_id",
                "pane_id is required.",
            ));
        };

        // ACP child panes serve their keeper's cards directly without reading the screen.
        if let Some((harness, acp_client)) = host.acp_client_for_pane(pane_id) {
            let prompt = acp_prompt(&harness, acp_client);
            let resp = PanePromptResponse {
                prompt,
                suggestion: None,
                restored: None,
            };
            let val = serde_json::to_value(resp).unwrap_or_else(|_| json!({}));
            return Some(PromptHttpResponse::ok_json(val));
        }

        let read_opts = ReadKnownOptions {
            codex_home: options.codex_home.clone(),
            markdown: false,
            settle: SettleMode::None,
        };
        let now = host.now_ms();
        let read = match read_prompt(host, tracker, open_code_state, pane_id, &read_opts, now) {
            Ok(r) => r,
            Err(err) => {
                return Some(PromptHttpResponse::from_error(&PromptAnswerError::Detect(
                    err,
                )))
            }
        };
        if read.stale {
            return Some(PromptHttpResponse::from_error(
                &PromptAnswerError::prompt_changed(),
            ));
        }

        let watching = options.read_only || request.plan_query.as_deref() == Some("0");
        let agent = read.agent.as_str();
        let status = read.status.as_str();

        let (prompt_after_plan, parsed_opt) = match read.stamped {
            Some(stamped) => {
                let p = if watching || stamped.parsed.responder != "claude-plan" {
                    stamped.prompt
                } else {
                    match host.claude_plan_file(pane_id) {
                        Ok(Some(plan)) => {
                            with_plan_file(stamped.prompt, &stamped.parsed, &plan.text, &plan.path)
                        }
                        _ => stamped.prompt,
                    }
                };
                (Some(p), Some(stamped.parsed))
            }
            None => (None, None),
        };

        // Read composer suggestion & Claude restored draft when no prompt is active.
        let scrolled = agent != "claude"
            && host
                .scroll_info(pane_id)
                .ok()
                .flatten()
                .map_or(0, |s| s.offset_from_bottom)
                > 0;
        let resting = is_resting_for_suggestion(Some(status));
        let box_ansi =
            if prompt_after_plan.is_none() && supports_suggestions(agent) && !scrolled && resting {
                host.read_visible_ansi(pane_id, SUGGESTION_READ_MS)
                    .ok()
                    .flatten()
            } else {
                None
            };

        let found_suggestion = box_ansi
            .as_deref()
            .and_then(|ansi| parse_agent_suggestion(agent, ansi));
        let suggestion = match found_suggestion {
            None => None,
            Some(s) if agent == "claude" => Some(s),
            Some(s) => match host.scroll_info(pane_id) {
                Ok(Some(scroll)) if scroll.offset_from_bottom > 0 => None,
                Ok(_) => Some(s),
                Err(_) => None,
            },
        };

        let restored = match (box_ansi.as_deref(), agent) {
            (Some(ansi), "claude") => restored_on_live_screen(host, tracker, pane_id, ansi)
                .ok()
                .flatten(),
            _ => None,
        };

        let final_prompt = match (prompt_after_plan, parsed_opt.as_ref()) {
            (Some(p), Some(parsed)) => {
                let (bound, _actions) =
                    with_held_permission(pane_id, p, parsed, host.approval_hub_mut());
                bound
            }
            _ => None,
        };

        let resp = PanePromptResponse {
            prompt: final_prompt,
            suggestion,
            restored,
        };
        let val = serde_json::to_value(resp).unwrap_or_else(|_| json!({}));
        return Some(PromptHttpResponse::ok_json(val));
    }

    // POST /api/pane/prompt/answer
    if request.method != "POST" {
        return Some(PromptHttpResponse::error(
            400,
            "method_not_allowed",
            "POST is required.",
        ));
    }
    let Some(raw_body) = request.body.as_deref() else {
        return Some(PromptHttpResponse::error(
            400,
            "invalid_json",
            "The request body must be valid JSON.",
        ));
    };

    let raw_val: Value = match serde_json::from_str(raw_body) {
        Ok(v) => v,
        Err(_) => {
            return Some(PromptHttpResponse::error(
                400,
                "invalid_json",
                "The request body must be valid JSON.",
            ));
        }
    };
    let Some(obj) = raw_val.as_object() else {
        return Some(PromptHttpResponse::error(
            400,
            "invalid_answer",
            "The answer body is required.",
        ));
    };
    let pane_id_valid = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !js_trim(s).is_empty());
    if !pane_id_valid {
        return Some(PromptHttpResponse::error(
            400,
            "missing_pane_id",
            "pane_id is required.",
        ));
    }
    let prompt_id_valid = obj
        .get("prompt_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !prompt_id_valid {
        return Some(PromptHttpResponse::error(
            400,
            "invalid_answer",
            "prompt_id is required.",
        ));
    }

    let body: PromptAnswer = match serde_json::from_value(raw_val) {
        Ok(b) => b,
        Err(_) => {
            return Some(PromptHttpResponse::error(
                400,
                "invalid_answer",
                "Invalid answer payload.",
            ));
        }
    };

    match answer_prompt(host, tracker, open_code_state, &body, options) {
        Ok(_) => Some(PromptHttpResponse::ok_json(json!({ "ok": true }))),
        Err(err) => Some(PromptHttpResponse::from_error(&err)),
    }
}

#[cfg(test)]
mod i647_audit_tests {
    use serde_json::json;

    use crate::{
        handle_prompt_request, AnswerLogEntry, AnswerWay, ClaudePlanInfo, OpenCodePendingResult,
        PiAskUserAnswerOutcome, PromptAnswerError, PromptAnswerHost, PromptAnswerOptions,
        PromptDetectError, PromptDetectHost, PromptHttpRequest, PromptTracker,
    };
    use indexmap::IndexMap;
    use ovis_approvals_hub::{AcpClient, ApprovalHub};
    use ovis_dialogs_core::shared::{OpenCodePermissionDecision, ParsedPrompt, PromptAnswer};
    use ovis_opencode_core::opencode_prompt::{OpenCodeFormAnswerValue, OpenCodePromptState};
    use ovis_opencode_runtime::service::OpenCodeReplyResult;
    use ovis_pane_state::{AgentStatus, HerdrPane, SessionSnapshot};
    use ovis_pi_codex_readers::codex_question::AnswerServedOutcome;

    struct StubHost {
        pane: HerdrPane,
        screen: String,
        sent_keys: Vec<(String, Vec<String>)>,
    }
    impl PromptDetectHost for StubHost {
        fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError> {
            Ok(SessionSnapshot { panes: vec![self.pane.clone()], ..SessionSnapshot::default() })
        }
        fn live_screen(&mut self, _pane_id: &str) -> Result<String, PromptDetectError> {
            Ok(self.screen.clone())
        }
        fn is_windows(&self) -> bool { false }
        fn is_aborted(&self) -> bool { false }
        fn opencode_pending(&mut self, _: &str, _: &str) -> Result<OpenCodePendingResult, PromptDetectError> {
            Ok(OpenCodePendingResult::default())
        }
        fn pi_ask_refuses_keys(&mut self, _: &str) -> Result<bool, PromptDetectError> { Ok(false) }
        fn hub_has_held(&self, _: &str) -> bool { false }
    }
    impl PromptAnswerHost for StubHost {
        fn send_keys(&mut self, pane_id: &str, keys: &[String], _: bool) -> Result<(), PromptAnswerError> {
            self.sent_keys.push((pane_id.to_string(), keys.to_vec()));
            Ok(())
        }
        fn send_text(&mut self, _: &str, _: &str, _: bool) -> Result<(), PromptAnswerError> { Ok(()) }
        fn now_ms(&self) -> u64 { 10_000 }
        fn sleep_ms(&mut self, _: u64) {}
        fn omp_call_still_open(&mut self, _: &str, _: &str, _: &str) -> Result<bool, PromptAnswerError> { Ok(true) }
        fn codex_question_closed(&mut self, _: &str, _: &ParsedPrompt) -> bool { false }
        fn codex_answer_served(&mut self, _: &str, _: &ParsedPrompt, _: &PromptAnswer) -> Option<AnswerServedOutcome> { None }
        fn opencode_service_version(&mut self) -> Result<Option<String>, PromptAnswerError> { Ok(None) }
        fn reply_opencode_permission(&mut self, _: &str, _: &str, _: OpenCodePermissionDecision) -> Result<OpenCodeReplyResult, PromptAnswerError> {
            Ok(OpenCodeReplyResult { ok: true, status: 200 })
        }
        fn reply_opencode_form(&mut self, _: &str, _: &str, _: &IndexMap<String, OpenCodeFormAnswerValue>) -> Result<OpenCodeReplyResult, PromptAnswerError> {
            Ok(OpenCodeReplyResult { ok: true, status: 200 })
        }
        fn answer_pi_ask_user(&mut self, _: &str, _: &ParsedPrompt, _: &PromptAnswer) -> Result<PiAskUserAnswerOutcome, PromptAnswerError> {
            Ok(PiAskUserAnswerOutcome::submitted())
        }
        fn claude_plan_file(&mut self, _: &str) -> Result<Option<ClaudePlanInfo>, PromptAnswerError> { Ok(None) }
        fn acp_client_for_pane(&mut self, _: &str) -> Option<(String, &mut dyn AcpClient)> { None }
        fn approval_hub_mut(&mut self) -> Option<&mut ApprovalHub> { None }
        fn approval_hub(&self) -> Option<&ApprovalHub> { None }
        fn on_answering_end(&mut self, _: &str, _: Option<AnswerWay>, _: bool, _: Option<&str>) {}
        fn on_answer_log(&mut self, _: &AnswerLogEntry) {}
    }

    #[test]
    fn i647_changed_earlier_visible_line_returns_409_prompt_changed() {
        let raw = include_str!("../../ovis-dialogs-core/tests/fixtures/i647/raw-screen.txt");
        let mutated = raw.replacen("s209-part1-line-25-$i", "s209-MUTATED-line-25-$i", 1);
        assert_ne!(raw, mutated);

        let pane = HerdrPane {
            pane_id: "p-i647".to_string(),
            workspace_id: "ws1".to_string(),
            tab_id: "tab1".to_string(),
            focused: true,
            cwd: Some("/tmp".to_string()),
            foreground_cwd: None,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::from_str_lossy("blocked"),
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        };
        let mut host = StubHost {
            pane,
            screen: raw.to_string(),
            sent_keys: Vec::new(),
        };
        let mut tracker = PromptTracker::default();
        let mut oc = OpenCodePromptState::default();

        let get_resp = handle_prompt_request(
            &mut host,
            &mut tracker,
            &mut oc,
            &PromptHttpRequest {
                method: "GET".to_string(),
                pathname: "/api/pane/prompt".to_string(),
                pane_id_query: Some("p-i647".to_string()),
                plan_query: None,
                body: None,
            },
            &PromptAnswerOptions::default(),
        ).expect("GET response");
        assert_eq!(get_resp.status, 200);
        let old_prompt_id = get_resp.body["prompt"]["id"].as_str().expect("prompt id").to_string();

        // Screen changes only on an earlier visible command line (outside the last 12 lines).
        host.screen = mutated;
        let post_resp = handle_prompt_request(
            &mut host,
            &mut tracker,
            &mut oc,
            &PromptHttpRequest {
                method: "POST".to_string(),
                pathname: "/api/pane/prompt/answer".to_string(),
                pane_id_query: None,
                plan_query: None,
                body: Some(json!({
                    "pane_id": "p-i647",
                    "prompt_id": old_prompt_id,
                    "option_index": 0
                }).to_string()),
            },
            &PromptAnswerOptions::default(),
        ).expect("POST response");
        assert_eq!(post_resp.status, 409, "expected 409, got {:?}", post_resp);
        assert_eq!(post_resp.body["error"]["code"].as_str(), Some("prompt_changed"));
    }

    #[test]
    fn i647_verifier_2a_2b_return_none_and_send_zero_keys() {
        let screen_2a = [
            "Here is the example prompt:",
            "Do you want to proceed?",
            "> 1. Yes",
            "  2. No",
            "esc to cancel",
            "────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────",
            "  ⏵⏵ accept edits on (shift+tab to cycle)",
        ]
        .join("\n");
        let screen_2b = [
            "```text",
            "Do you want to proceed?",
            "❯ 1. Yes",
            "  2. No",
            "esc to cancel",
        ]
        .join("\n");

        for (label, status, screen) in [
            ("2a", AgentStatus::Idle, screen_2a),
            ("2b", AgentStatus::Working, screen_2b),
        ] {
            let pane = HerdrPane {
                pane_id: "p-i647-v".to_string(),
                workspace_id: "ws1".to_string(),
                tab_id: "tab1".to_string(),
                focused: true,
                cwd: Some("/tmp".to_string()),
                foreground_cwd: None,
                agent: Some("claude".to_string()),
                agent_status: status,
                agent_session: None,
                agent_kind: None,
                agent_message: None,
            };
            let mut host = StubHost {
                pane,
                screen,
                sent_keys: Vec::new(),
            };
            let mut tracker = PromptTracker::default();
            let mut oc = OpenCodePromptState::default();

            let resp = handle_prompt_request(
                &mut host,
                &mut tracker,
                &mut oc,
                &PromptHttpRequest {
                    method: "GET".to_string(),
                    pathname: "/api/pane/prompt".to_string(),
                    pane_id_query: Some("p-i647-v".to_string()),
                    plan_query: None,
                    body: None,
                },
                &PromptAnswerOptions::default(),
            )
            .expect("GET response");
            assert_eq!(resp.status, 200, "{label}: {:?}", resp);
            assert!(
                resp.body["prompt"].is_null(),
                "{label}: expected null prompt, got {:?}",
                resp.body
            );
            assert!(
                host.sent_keys.is_empty(),
                "{label}: expected zero sent_keys, got {:?}",
                host.sent_keys
            );
        }
    }
}
