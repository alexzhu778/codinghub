//! End-to-end deterministic offline integration tests for `ovis-prompt-answer`:
//! ports the answer contract scenarios from `work/ovis/server/prompt.contract.test.ts` and
//! `work/ovis/server/prompt.test.ts` across all 9 engines, ApprovalHub, ACP, OpenCode,
//! Codex served/queued prompts, Pi ask-user, Claude plan-file revisions, and HTTP shaping.

use std::collections::VecDeque;

use indexmap::IndexMap;
use ovis_acp_protocol::{AcpApproval, AnswerOutcome};
use ovis_acp_tasks::{CurrentQuestion, QuestionInput, QuestionRespondResult};
use ovis_approvals_hub::{
    AcpClient, ApprovalHub, HubOptions, ManualClock, NoopCallbacks, OsRandom,
};
use ovis_dialogs_core::shared::{OpenCodePermissionDecision, ParsedPrompt, PromptAnswer};
use ovis_opencode_core::opencode_prompt::{
    OpenCodeFormAnswerValue, OpenCodeFormField, OpenCodeFormFieldOption, OpenCodeFormInfo,
    OpenCodePermissionRequest, OpenCodePromptState,
};
use ovis_opencode_runtime::service::OpenCodeReplyResult;
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane, SessionSnapshot};
use ovis_pi_codex_readers::codex_question::AnswerServedOutcome;
use ovis_prompt_answer::{
    answer_prompt, confirm_claude_model_switch, format_answer_log_line, handle_prompt_request,
    AnswerLogEntry, AnswerWay, ClaudePlanInfo, KeyRefusalReason, OpenCodePendingResult,
    PiAskUserAnswerOutcome, PromptAnswerError, PromptAnswerHost, PromptAnswerOptions,
    PromptDetectError, PromptDetectHost, PromptHttpRequest, PromptTracker,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Default)]
struct FakeHost {
    panes: Vec<HerdrPane>,
    screens: VecDeque<String>,
    last_screen: String,
    sent_keys: Vec<(String, Vec<String>)>,
    sent_texts: Vec<(String, String)>,
    now: u64,
    aborted: bool,
    is_windows: bool,
    pi_ask_refuses: bool,
    omp_call_open: bool,
    codex_closed: bool,
    codex_served: Option<AnswerServedOutcome>,
    opencode_pending: OpenCodePendingResult,
    opencode_service_version: Option<String>,
    opencode_perm_reply: Option<OpenCodeReplyResult>,
    opencode_form_reply: Option<OpenCodeReplyResult>,
    opencode_form_submitted: Vec<(String, String, IndexMap<String, OpenCodeFormAnswerValue>)>,
    opencode_perm_submitted: Vec<(String, String, OpenCodePermissionDecision)>,
    pi_ask_user_outcome: Option<PiAskUserAnswerOutcome>,
    claude_plan: Option<ClaudePlanInfo>,
    hub: Option<ApprovalHub>,
    acp: Option<(String, FakeAcpClient)>,
    logs: Vec<AnswerLogEntry>,
    answering_events: Vec<(String, Option<AnswerWay>, bool)>,
    /// Optional interactive menu simulator: when keys arrive, updates `last_screen`.
    menu_sim: Option<MenuSim>,
}

struct MenuSim {
    head: Vec<String>,
    rows: Vec<String>,
    cursor: usize,
    drift: bool,
    confirmed: Vec<String>,
    screen_after_confirm: Option<String>,
}

impl MenuSim {
    fn render(&self) -> String {
        let mut lines = self.head.clone();
        lines.push(String::new());
        for (i, row) in self.rows.iter().enumerate() {
            let mark = if i == self.cursor { "❯" } else { " " };
            lines.push(format!(" {mark} {row}"));
        }
        lines.push(String::new());
        lines.push(" Enter to confirm · Esc to cancel".to_string());
        lines.join("\n")
    }

    fn apply_key(&mut self, k: &str) -> String {
        match k {
            "down" => {
                let delta = if self.drift { 2 } else { 1 };
                self.cursor = (self.cursor + delta).min(self.rows.len().saturating_sub(1));
                self.render()
            }
            "up" => {
                self.cursor = self.cursor.saturating_sub(1);
                self.render()
            }
            "enter" => {
                if let Some(row) = self.rows.get(self.cursor) {
                    self.confirmed.push(row.clone());
                }
                if let Some(ref next) = self.screen_after_confirm {
                    next.clone()
                } else {
                    self.render()
                }
            }
            _ => self.render(),
        }
    }
}

struct FakeAcpClient {
    status: String,
    question: Option<CurrentQuestion>,
    respond_result: QuestionRespondResult,
    received: Vec<QuestionInput>,
}

impl AcpClient for FakeAcpClient {
    fn pending(&self) -> Vec<AcpApproval> {
        Vec::new()
    }

    fn status(&self) -> &str {
        &self.status
    }

    fn current_question(&self) -> Option<&CurrentQuestion> {
        self.question.as_ref()
    }

    fn respond_question(
        &mut self,
        _prompt_id: &str,
        _parent_mode: Option<&str>,
        input: &QuestionInput,
    ) -> QuestionRespondResult {
        self.received.push(input.clone());
        self.respond_result
    }

    fn answer_approval(&mut self, _keeper_id: &str, _option_id: &str) -> AnswerOutcome {
        AnswerOutcome::Gone
    }
}

impl FakeHost {
    fn with_pane(pane_id: &str, agent: &str, status: &str, screen: impl Into<String>) -> Self {
        let s = screen.into();
        let pane = HerdrPane {
            pane_id: pane_id.to_string(),
            workspace_id: "ws1".to_string(),
            tab_id: "tab1".to_string(),
            focused: true,
            cwd: Some("/tmp/project".to_string()),
            foreground_cwd: None,
            agent: Some(agent.to_string()),
            agent_status: AgentStatus::from_str_lossy(status),
            agent_session: Some(AgentSessionInfo {
                agent: agent.to_string(),
                kind: "id".to_string(),
                source: if agent == "opencode" {
                    "herdr:opencode".to_string()
                } else {
                    "test".to_string()
                },
                value: "ses_test123".to_string(),
            }),
            agent_kind: None,
            agent_message: None,
        };
        Self {
            panes: vec![pane],
            last_screen: s,
            now: 10_000,
            omp_call_open: true,
            ..Self::default()
        }
    }

    fn with_menu_sim(pane_id: &str, agent: &str, sim: MenuSim) -> Self {
        let initial = sim.render();
        let mut h = Self::with_pane(pane_id, agent, "blocked", initial);
        h.menu_sim = Some(sim);
        h
    }
}

impl PromptDetectHost for FakeHost {
    fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError> {
        Ok(SessionSnapshot {
            panes: self.panes.clone(),
            ..SessionSnapshot::default()
        })
    }

    fn live_screen(&mut self, _pane_id: &str) -> Result<String, PromptDetectError> {
        if let Some(next) = self.screens.pop_front() {
            self.last_screen = next;
        }
        Ok(self.last_screen.clone())
    }

    fn is_windows(&self) -> bool {
        self.is_windows
    }

    fn is_aborted(&self) -> bool {
        self.aborted
    }

    fn opencode_pending(
        &mut self,
        _pane_id: &str,
        _session_id: &str,
    ) -> Result<OpenCodePendingResult, PromptDetectError> {
        Ok(self.opencode_pending.clone())
    }

    fn pi_ask_refuses_keys(&mut self, _pane_id: &str) -> Result<bool, PromptDetectError> {
        Ok(self.pi_ask_refuses)
    }

    fn hub_has_held(&self, pane_id: &str) -> bool {
        self.hub
            .as_ref()
            .is_some_and(|h| !h.held(pane_id).is_empty())
    }
}

impl PromptAnswerHost for FakeHost {
    fn send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        self.sent_keys.push((pane_id.to_string(), keys.to_vec()));
        if let Some(sim) = self.menu_sim.as_mut() {
            for k in keys {
                self.last_screen = sim.apply_key(k);
            }
        }
        Ok(())
    }

    fn send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        self.sent_texts
            .push((pane_id.to_string(), text.to_string()));
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        self.now
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now = self.now.saturating_add(ms);
    }

    fn omp_call_still_open(
        &mut self,
        _pane_id: &str,
        _cwd: &str,
        _call: &str,
    ) -> Result<bool, PromptAnswerError> {
        Ok(self.omp_call_open)
    }

    fn codex_question_closed(&mut self, _pane_id: &str, _parsed: &ParsedPrompt) -> bool {
        self.codex_closed
    }

    fn codex_answer_served(
        &mut self,
        _pane_id: &str,
        _parsed: &ParsedPrompt,
        _answer: &PromptAnswer,
    ) -> Option<AnswerServedOutcome> {
        self.codex_served
    }

    fn opencode_service_version(&mut self) -> Result<Option<String>, PromptAnswerError> {
        Ok(self.opencode_service_version.clone())
    }

    fn reply_opencode_permission(
        &mut self,
        session_id: &str,
        request_id: &str,
        decision: OpenCodePermissionDecision,
    ) -> Result<OpenCodeReplyResult, PromptAnswerError> {
        self.opencode_perm_submitted.push((
            session_id.to_string(),
            request_id.to_string(),
            decision,
        ));
        Ok(self.opencode_perm_reply.unwrap_or(OpenCodeReplyResult {
            ok: true,
            status: 200,
        }))
    }

    fn reply_opencode_form(
        &mut self,
        session_id: &str,
        form_id: &str,
        answers: &IndexMap<String, OpenCodeFormAnswerValue>,
    ) -> Result<OpenCodeReplyResult, PromptAnswerError> {
        self.opencode_form_submitted.push((
            session_id.to_string(),
            form_id.to_string(),
            answers.clone(),
        ));
        Ok(self.opencode_form_reply.unwrap_or(OpenCodeReplyResult {
            ok: true,
            status: 200,
        }))
    }

    fn answer_pi_ask_user(
        &mut self,
        _pane_id: &str,
        _parsed: &ParsedPrompt,
        _answer: &PromptAnswer,
    ) -> Result<PiAskUserAnswerOutcome, PromptAnswerError> {
        Ok(self
            .pi_ask_user_outcome
            .clone()
            .unwrap_or_else(PiAskUserAnswerOutcome::submitted))
    }

    fn claude_plan_file(
        &mut self,
        _pane_id: &str,
    ) -> Result<Option<ClaudePlanInfo>, PromptAnswerError> {
        Ok(self.claude_plan.clone())
    }

    fn acp_client_for_pane(&mut self, _pane_id: &str) -> Option<(String, &mut dyn AcpClient)> {
        self.acp
            .as_mut()
            .map(|(h, c)| (h.clone(), c as &mut dyn AcpClient))
    }

    fn approval_hub_mut(&mut self) -> Option<&mut ApprovalHub> {
        self.hub.as_mut()
    }

    fn approval_hub(&self) -> Option<&ApprovalHub> {
        self.hub.as_ref()
    }

    fn on_answering_end(
        &mut self,
        pane_id: &str,
        way: Option<AnswerWay>,
        waited_on: bool,
        _asking: Option<&str>,
    ) {
        self.answering_events
            .push((pane_id.to_string(), way, waited_on));
    }

    fn on_answer_log(&mut self, entry: &AnswerLogEntry) {
        self.logs.push(entry.clone());
    }
}

#[test]
fn contract_claude_unnumbered_menu_moves_cursor_and_confirms() {
    let sim = MenuSim {
        head: vec![
            " Accessing workspace:".to_string(),
            String::new(),
            " Quick safety check: Is this a project you created or one you trust?".to_string(),
        ],
        rows: vec![
            "No, exit".to_string(),
            "Yes, I trust this folder".to_string(),
        ],
        cursor: 0,
        drift: false,
        confirmed: Vec::new(),
        screen_after_confirm: Some("❯ ".to_string()),
    };
    let mut host = FakeHost::with_menu_sim("p1", "claude", sim);
    let mut tracker = PromptTracker::new("run-1");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let get_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("handled GET");
    assert_eq!(get_resp.status, 200);
    let prompt_id = get_resp.body["prompt"]["id"]
        .as_str()
        .expect("id")
        .to_string();

    let post_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": prompt_id, "option_index": 1 }).to_string(),
        ),
        &opts,
    )
    .expect("handled POST");
    assert_eq!(post_resp.status, 200);
    assert_eq!(post_resp.body["ok"], true);
    assert_eq!(
        host.menu_sim.as_ref().expect("sim").confirmed,
        vec!["Yes, I trust this folder".to_string()]
    );
}

#[test]
fn contract_claude_drifting_cursor_refuses_confirmation_with_409() {
    let sim = MenuSim {
        head: vec![
            " Accessing workspace:".to_string(),
            String::new(),
            " Quick safety check: Is this a project you created or one you trust?".to_string(),
        ],
        rows: vec![
            "No, exit".to_string(),
            "Yes, I trust this folder".to_string(),
            "Yes, and enable its hooks".to_string(),
        ],
        cursor: 0,
        drift: true,
        confirmed: Vec::new(),
        screen_after_confirm: None,
    };
    let mut host = FakeHost::with_menu_sim("p1", "claude", sim);
    let mut tracker = PromptTracker::new("run-2");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let get_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET");
    let prompt_id = get_resp.body["prompt"]["id"]
        .as_str()
        .expect("id")
        .to_string();

    let post_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": prompt_id, "option_index": 1 }).to_string(),
        ),
        &opts,
    )
    .expect("POST");
    assert_eq!(post_resp.status, 409);
    assert_eq!(post_resp.error_code(), Some("prompt_changed"));
    assert!(host.menu_sim.as_ref().expect("sim").confirmed.is_empty());
}

#[test]
fn contract_twin_menu_refuses_previous_asking_id_after_first_answer() {
    let sim = MenuSim {
        head: vec![" Run the migration again?".to_string()],
        rows: vec!["Yes, run it".to_string(), "No, stop".to_string()],
        cursor: 0,
        drift: false,
        confirmed: Vec::new(),
        screen_after_confirm: None, // same menu stays on screen as a second asking
    };
    let mut host = FakeHost::with_menu_sim("p1", "claude", sim);
    let mut tracker = PromptTracker::new("run-3");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let first_get = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET 1");
    let first_id = first_get.body["prompt"]["id"]
        .as_str()
        .expect("id1")
        .to_string();

    let first_post = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": first_id, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST 1");
    assert_eq!(first_post.status, 200);

    // Next GET reads the twin menu with a NEW asking id.
    let second_get = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET 2");
    let second_id = second_get.body["prompt"]["id"]
        .as_str()
        .expect("id2")
        .to_string();
    assert_ne!(first_id, second_id);

    // Reusing first_id must fail with 409 prompt_changed and NOT confirm again.
    let replay = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": first_id, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST replay");
    assert_eq!(replay.status, 409);
    assert_eq!(
        host.menu_sim.as_ref().expect("sim").confirmed,
        vec!["Yes, run it".to_string()]
    );
}

#[test]
fn contract_fallback_ticking_screen_accepts_answer_with_stable_id() {
    let frame1 = "✢ Tempering… (55s · ↓ 10.0k tokens)\n\nWhich environment?\n\n  1. Staging\n  2. Production\n\nEnter a number, or Esc to cancel";
    let frame2 = "✳ Tempering… (56s · ↓ 10.1k tokens)\n\nWhich environment?\n\n  1. Staging\n  2. Production\n\nEnter a number, or Esc to cancel";

    let mut host = FakeHost::with_pane("p1", "claude", "blocked", frame1);
    host.screens.push_back(frame1.to_string());
    host.screens.push_back(frame2.to_string());
    host.screens.push_back(frame2.to_string());

    let mut tracker = PromptTracker::new("run-4");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let get1 = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET");
    assert_eq!(get1.body["prompt"]["fallback"], true);
    let id = get1.body["prompt"]["id"].as_str().expect("id").to_string();

    let post = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": id, "option_index": 1 }).to_string(),
        ),
        &opts,
    )
    .expect("POST");
    assert_eq!(post.status, 200);
    assert!(!host.sent_texts.is_empty() || !host.sent_keys.is_empty());
}

#[test]
fn http_validation_rejects_bad_methods_missing_pane_and_invalid_json() {
    let mut host = FakeHost::default();
    let mut tracker = PromptTracker::new("run-http");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    // Unrelated route -> None
    let other = PromptHttpRequest {
        method: "GET".to_string(),
        pathname: "/api/other".to_string(),
        pane_id_query: None,
        plan_query: None,
        body: None,
    };
    assert!(handle_prompt_request(&mut host, &mut tracker, &mut oc, &other, &opts).is_none());

    // Wrong method on GET endpoint
    let wrong_get = PromptHttpRequest {
        method: "POST".to_string(),
        pathname: "/api/pane/prompt".to_string(),
        pane_id_query: Some("p1".to_string()),
        plan_query: None,
        body: None,
    };
    assert_eq!(
        handle_prompt_request(&mut host, &mut tracker, &mut oc, &wrong_get, &opts)
            .expect("resp")
            .error_code(),
        Some("method_not_allowed")
    );

    // Blank pane_id on GET
    assert_eq!(
        handle_prompt_request(
            &mut host,
            &mut tracker,
            &mut oc,
            &PromptHttpRequest::get_prompt(" \u{00A0} ", None),
            &opts
        )
        .expect("resp")
        .error_code(),
        Some("missing_pane_id")
    );

    // Invalid JSON on POST
    assert_eq!(
        handle_prompt_request(
            &mut host,
            &mut tracker,
            &mut oc,
            &PromptHttpRequest::post_answer("{not-json"),
            &opts
        )
        .expect("resp")
        .error_code(),
        Some("invalid_json")
    );

    // Missing prompt_id on POST
    assert_eq!(
        handle_prompt_request(
            &mut host,
            &mut tracker,
            &mut oc,
            &PromptHttpRequest::post_answer(r#"{"pane_id":"p1","prompt_id":""}"#),
            &opts
        )
        .expect("resp")
        .error_code(),
        Some("invalid_answer")
    );
}

#[test]
fn opencode_permission_native_reply_and_error_status_mapping() {
    let perm = OpenCodePermissionRequest {
        id: "perm-1".to_string(),
        session_id: "ses_test123".to_string(),
        action: "bash".to_string(),
        resources: vec!["rm -rf /tmp/foo".to_string()],
        save: Vec::new(),
        metadata: None,
        source: None,
        resolved_command: None,
    };

    let mut host = FakeHost::with_pane("p1", "opencode", "blocked", "");
    host.opencode_pending = OpenCodePendingResult {
        service_version: Some("2.1.0".to_string()),
        forms: Some(Vec::new()),
        permissions: Some(vec![perm]),
    };
    host.opencode_service_version = Some("2.1.0".to_string());
    host.opencode_perm_reply = Some(OpenCodeReplyResult {
        ok: true,
        status: 200,
    });

    let mut tracker = PromptTracker::new("run-oc-perm");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let get_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET");
    assert_eq!(get_resp.status, 200);
    let prompt_id = get_resp.body["prompt"]["id"]
        .as_str()
        .expect("id")
        .to_string();

    let post_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": prompt_id, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST");
    assert_eq!(post_resp.status, 200);
    assert_eq!(host.opencode_perm_submitted.len(), 1);
    assert_eq!(
        host.opencode_perm_submitted[0].2,
        OpenCodePermissionDecision::Once
    );
    assert_eq!(
        host.answering_events.last().map(|e| e.1),
        Some(Some(AnswerWay::Native))
    );
}

#[test]
fn opencode_multi_step_form_navigation_and_final_submit() {
    let form = OpenCodeFormInfo {
        id: "form-1".to_string(),
        session_id: "ses_test123".to_string(),
        title: "Deploy".to_string(),
        metadata: None,
        fields: vec![
            OpenCodeFormField {
                key: "env".to_string(),
                title: Some("Environment".to_string()),
                description: None,
                field_type: "select".to_string(),
                options: Some(vec![
                    OpenCodeFormFieldOption {
                        label: "Staging".to_string(),
                        value: "staging".to_string(),
                        description: None,
                    },
                    OpenCodeFormFieldOption {
                        label: "Prod".to_string(),
                        value: "prod".to_string(),
                        description: None,
                    },
                ]),
                required: Some(true),
                custom: Some(false),
            },
            OpenCodeFormField {
                key: "confirm".to_string(),
                title: Some("Confirm".to_string()),
                description: None,
                field_type: "select".to_string(),
                options: Some(vec![OpenCodeFormFieldOption {
                    label: "Go".to_string(),
                    value: "go".to_string(),
                    description: None,
                }]),
                required: Some(true),
                custom: Some(false),
            },
        ],
    };

    let mut host = FakeHost::with_pane("p1", "opencode", "blocked", "");
    host.opencode_pending = OpenCodePendingResult {
        service_version: Some("2.1.0".to_string()),
        forms: Some(vec![form]),
        permissions: Some(Vec::new()),
    };
    host.opencode_service_version = Some("2.1.0".to_string());
    host.opencode_form_reply = Some(OpenCodeReplyResult {
        ok: true,
        status: 200,
    });

    let mut tracker = PromptTracker::new("run-oc-form");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    // Step 0
    let get0 = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET 0");
    let id0 = get0.body["prompt"]["id"].as_str().expect("id0").to_string();

    let post0 = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": id0, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST 0");
    assert_eq!(post0.status, 200);
    assert!(host.opencode_form_submitted.is_empty());

    // Step 1
    let get1 = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET 1");
    let id1 = get1.body["prompt"]["id"].as_str().expect("id1").to_string();

    let post1 = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": id1, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST 1");
    assert_eq!(post1.status, 200);
    assert_eq!(host.opencode_form_submitted.len(), 1);
    let submitted = &host.opencode_form_submitted[0].2;
    assert_eq!(
        submitted.get("env"),
        Some(&OpenCodeFormAnswerValue::Single("staging".to_string()))
    );
    assert_eq!(
        submitted.get("confirm"),
        Some(&OpenCodeFormAnswerValue::Single("go".to_string()))
    );
}

#[test]
fn acp_child_short_circuits_answer_routing() {
    let mut host = FakeHost {
        acp: Some((
            "claude".to_string(),
            FakeAcpClient {
                status: "blocked".to_string(),
                question: None,
                respond_result: QuestionRespondResult::Answered,
                received: Vec::new(),
            },
        )),
        ..FakeHost::default()
    };
    let mut tracker = PromptTracker::new("run-acp");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let body = PromptAnswer {
        pane_id: "p-acp".to_string(),
        prompt_id: "question.q1".to_string(),
        option_index: Some(0),
        ..PromptAnswer::default()
    };
    let res = answer_prompt(&mut host, &mut tracker, &mut oc, &body, &opts).expect("acp ok");
    assert_eq!(res.delivered, Some(AnswerWay::Native));
}

#[test]
fn codex_served_ask_answers_natively_without_keys() {
    let screen = [
        "Question 1/1 (0 unanswered)",
        "Which database?",
        "› 1. Postgres",
        "  2. SQLite",
        "  3. None of the above",
        "tab to add notes | enter to submit answer | esc to interrupt",
    ]
    .join("\n");
    let mut host = FakeHost::with_pane("p1", "codex", "blocked", screen);
    host.codex_served = Some(AnswerServedOutcome::Sent);

    let mut tracker = PromptTracker::new("run-codex-served");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let get_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("GET");
    let id = get_resp.body["prompt"]["id"]
        .as_str()
        .expect("id")
        .to_string();

    let post_resp = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": id, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("POST");
    assert_eq!(post_resp.status, 200);
    assert!(host.sent_keys.is_empty());
    assert_eq!(
        host.answering_events.last().map(|e| e.1),
        Some(Some(AnswerWay::Native))
    );
}

#[test]
fn claude_plan_file_revision_mismatch_returns_409_and_readonly_omits_plan() {
    let screen = [
        "Ready to code?",
        "",
        "Claude has written up a plan and is ready to execute. Would you like to proceed?",
        "❯ 1. Yes, clear context and bypass permissions",
        "  2. Yes, and bypass permissions",
        "  3. Tell Claude what to change",
        "ctrl+g to edit in VS Code · /tmp/plan.md",
    ]
    .join("\n");
    let mut host = FakeHost::with_pane("p1", "claude", "blocked", screen);
    host.claude_plan = Some(ClaudePlanInfo {
        path: "/tmp/plan.md".to_string(),
        text: "# Step 1\nDo work".to_string(),
    });

    let mut tracker = PromptTracker::new("run-plan");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    // Watching (`plan=0`) omits plan_file
    let watch_get = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", Some("0".to_string())),
        &opts,
    )
    .expect("watch GET");
    assert!(watch_get.body["prompt"]["plan_file"].is_null());

    // Owner GET attaches plan_file and revision suffix
    let owner_get = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::get_prompt("p1", None),
        &opts,
    )
    .expect("owner GET");
    assert_eq!(
        owner_get.body["prompt"]["plan_file"], "/tmp/plan.md",
        "owner_get.body = {}",
        owner_get.body
    );
    let rev_id = owner_get.body["prompt"]["id"]
        .as_str()
        .expect("id")
        .to_string();
    assert!(rev_id.contains('.'));

    // Mutate plan file before answering -> 409 prompt_changed
    host.claude_plan = Some(ClaudePlanInfo {
        path: "/tmp/plan.md".to_string(),
        text: "# Step 1\nChanged!".to_string(),
    });
    let stale_post = handle_prompt_request(
        &mut host,
        &mut tracker,
        &mut oc,
        &PromptHttpRequest::post_answer(
            json!({ "pane_id": "p1", "prompt_id": rev_id, "option_index": 0 }).to_string(),
        ),
        &opts,
    )
    .expect("stale POST");
    assert_eq!(stale_post.status, 409);
    assert_eq!(stale_post.error_code(), Some("prompt_changed"));
}

#[test]
fn confirm_claude_model_switch_returns_none_when_no_switch_dialog() {
    let mut host = FakeHost::with_pane("p1", "claude", "idle", "❯ ");
    let mut tracker = PromptTracker::new("run-switch");
    let mut oc = OpenCodePromptState::new();
    let opts = PromptAnswerOptions::default();

    let res =
        confirm_claude_model_switch(&mut host, &mut tracker, &mut oc, "p1", "Opus", None, &opts)
            .expect("ok");
    assert!(res.is_none());
}

#[test]
fn approval_hub_wired_on_host_tracks_held_state() {
    let clock = Arc::new(ManualClock::new(1000));
    let hub = ApprovalHub::new(
        PathBuf::from("/tmp/ovis-test-hub"),
        Vec::new(),
        HubOptions {
            clock,
            random: Arc::new(OsRandom),
            callbacks: Arc::new(NoopCallbacks),
            platform: "linux".to_string(),
            ..HubOptions::default()
        },
    );
    let mut host = FakeHost::with_pane("p1", "claude", "idle", "❯ ");
    host.hub = Some(hub);
    assert!(!host.hub_has_held("p1"));
}

#[test]
fn format_answer_log_line_escapes_pane_id_and_includes_record() {
    let line = format_answer_log_line(&AnswerLogEntry {
        pane_id: "pane 1\ninjected".to_string(),
        matched: true,
        outcome: "ok".to_string(),
        record: Some("closed".to_string()),
    });
    assert_eq!(
        line,
        r#"[prompt/answer] pane="pane 1\ninjected" prompt_matched=true outcome=ok record=closed"#
    );

    let err = PromptAnswerError::KeyRefused(KeyRefusalReason::PiAskFormOpen);
    assert_eq!(err.http_status_and_code(), (409, "prompt_changed"));
}
