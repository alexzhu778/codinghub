use ovis_approvals_ext::codex_status::ServedStatus;
use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::command_data_send::{
    BoundOpenCodeService, CodexTextSent, CommandDataBackend, CommandDataRoute, DataSent,
    OpenCodeCallOutcome, ServedPlanOutcome, ServedTurnOutcome, codex_disagrees, command_data_route,
    send_codex_text_as_data, send_command_as_data, with_data_routes,
};
use ovis_herdr_core_proto::pipe::Platform;
use ovis_opencode_runtime::service::OpenCodeServiceConfig;
use ovis_outcome::outcome::{CommandInvocation, CommandSend};
use ovis_outcome::protocol::{CommandSource, SlashCommand};
use ovis_pane_state::{AgentSessionInfo, AgentStatus, HerdrPane};

fn make_command(agent: &str, name: &str) -> CommandSend {
    CommandSend {
        id: "cmd-1".to_string(),
        text: format!("/{name}"),
        at: 100,
        agent: agent.to_string(),
        identity: "id-1".to_string(),
        screen: String::new(),
        top: None,
        form: None,
        invocations: vec![CommandInvocation {
            name: name.to_string(),
            argument: String::new(),
            form: None,
        }],
        result_echoes: None,
        result_echo_limit: None,
        outcome: None,
        note: None,
        unattached: None,
        counted_cut: None,
        dialog_id: None,
        dialog_observed: None,
        closed_at: None,
        transcript_closed_at: None,
        transcript_store: None,
        transcript_echo: None,
        transcript_evidence: None,
        transcript_ambiguous: None,
        waiting_since: None,
        settled: None,
    }
}

fn make_pane(agent: &str, session: Option<AgentSessionInfo>) -> HerdrPane {
    HerdrPane {
        pane_id: "w1:p1".to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "t1".to_string(),
        focused: true,
        cwd: Some("/work".to_string()),
        foreground_cwd: None,
        agent: Some(agent.to_string()),
        agent_status: AgentStatus::Idle,
        agent_session: session,
        agent_kind: None,
        agent_message: None,
    }
}

struct MockBackend {
    platform: Platform,
    now: u64,
    fresh_pane: HerdrPane,
    served: Option<ServedStatus>,
    plan_outcome: ServedPlanOutcome,
    turn_outcome: ServedTurnOutcome,
    oc_bound: Option<BoundOpenCodeService>,
    oc_outcome: OpenCodeCallOutcome,
}

impl CommandDataBackend for MockBackend {
    fn platform(&self) -> Platform {
        self.platform
    }
    fn now_ms(&self) -> u64 {
        self.now
    }
    fn pane_get(&mut self, _pane_id: &str) -> ovis_conv_aux::Result<HerdrPane> {
        Ok(self.fresh_pane.clone())
    }
    fn served_status(&self, _pane_id: &str) -> Option<ServedStatus> {
        self.served.clone()
    }
    fn served_plan(
        &mut self,
        _pane_id: &str,
        _thread_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> ServedPlanOutcome {
        if !may_write() {
            return ServedPlanOutcome::Unsent;
        }
        self.plan_outcome
    }
    fn served_turn(
        &mut self,
        _pane_id: &str,
        _thread_id: &str,
        _text: &str,
        _client_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> ServedTurnOutcome {
        if !may_write() {
            return ServedTurnOutcome::Unsent;
        }
        self.turn_outcome
    }
    fn opencode_pane_service(&mut self, _pane: &HerdrPane) -> Option<BoundOpenCodeService> {
        self.oc_bound.clone()
    }
    fn compact_opencode_session(
        &mut self,
        _config: &OpenCodeServiceConfig,
        _session_id: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCallOutcome {
        if !may_write() {
            return OpenCodeCallOutcome::Unsent;
        }
        self.oc_outcome
    }
    fn run_opencode_command(
        &mut self,
        _config: &OpenCodeServiceConfig,
        _session_id: &str,
        _name: &str,
        _text: &str,
        may_write: &mut dyn FnMut() -> bool,
    ) -> OpenCodeCallOutcome {
        if !may_write() {
            return OpenCodeCallOutcome::Unsent;
        }
        self.oc_outcome
    }
}

#[test]
fn command_data_route_matches_codex_plan_and_opencode_commands() {
    assert_eq!(
        command_data_route(&make_command("codex", "plan"), "/plan  "),
        Some(CommandDataRoute::CodexPlan)
    );
    assert_eq!(
        command_data_route(&make_command("codex", "plan"), "/plan extra"),
        None
    );
    assert_eq!(
        command_data_route(&make_command("claude", "plan"), "/plan"),
        None
    );

    assert_eq!(
        command_data_route(&make_command("opencode", "compact"), "/compact   "),
        Some(CommandDataRoute::OpenCodeCompact)
    );
    assert_eq!(
        command_data_route(&make_command("opencode", "compact"), "/compact arg"),
        None
    );
    assert_eq!(
        command_data_route(&make_command("opencode", "review"), "/review src/lib.rs"),
        Some(CommandDataRoute::OpenCodeCommand {
            name: "review".to_string(),
            text: "src/lib.rs".to_string(),
        })
    );
    // @skill attachment forces terminal typing
    assert_eq!(
        command_data_route(&make_command("opencode", "review"), "/review @my-skill"),
        None
    );
    // Built-in OpenCode TUI commands stay typed
    assert_eq!(
        command_data_route(&make_command("opencode", "help"), "/help"),
        None
    );
}

#[test]
fn with_data_routes_unhides_codex_builtin_plan_only_when_served() {
    let cmds = vec![
        SlashCommand {
            name: "plan".to_string(),
            description: "Plan".to_string(),
            source: CommandSource::Builtin,
            trigger: None,
            origin: None,
            forms: None,
            visibility: None,
            chat_palette_hidden: Some(true),
            provenance: None,
            shadows: None,
            id: None,
        },
        SlashCommand {
            name: "other".to_string(),
            description: "Other".to_string(),
            source: CommandSource::Builtin,
            trigger: None,
            origin: None,
            forms: None,
            visibility: None,
            chat_palette_hidden: Some(true),
            provenance: None,
            shadows: None,
            id: None,
        },
    ];
    let unchanged = with_data_routes(Some("codex"), false, cmds.clone());
    assert_eq!(unchanged[0].chat_palette_hidden, Some(true));

    let shown = with_data_routes(Some("codex"), true, cmds);
    assert_eq!(shown[0].chat_palette_hidden, None);
    assert_eq!(shown[1].chat_palette_hidden, Some(true));
}

#[test]
fn codex_disagrees_checks_id_and_rollout_path_suffix() {
    let p_id = make_pane(
        "codex",
        Some(AgentSessionInfo {
            agent: "codex".to_string(),
            kind: "id".to_string(),
            source: "herdr".to_string(),
            value: "t1".to_string(),
        }),
    );
    assert!(!codex_disagrees(&p_id, "t1"));
    assert!(codex_disagrees(&p_id, "t2"));

    let p_path = make_pane(
        "codex",
        Some(AgentSessionInfo {
            agent: "codex".to_string(),
            kind: "path".to_string(),
            source: "herdr".to_string(),
            value: "/tmp/rollout-2026-t1.jsonl".to_string(),
        }),
    );
    assert!(!codex_disagrees(&p_path, "t1"));
    assert!(codex_disagrees(&p_path, "t2"));
}

#[test]
fn send_command_as_data_codex_plan_handles_sent_unsent_and_timeout() {
    let pane = make_pane("codex", None);
    let mut backend = MockBackend {
        platform: Platform::Linux,
        now: 5000,
        fresh_pane: pane.clone(),
        served: Some(ServedStatus {
            thread_id: "t1".to_string(),
            context: None,
            model: None,
            settings: None,
        }),
        plan_outcome: ServedPlanOutcome::Sent,
        turn_outcome: ServedTurnOutcome::Unsent,
        oc_bound: None,
        oc_outcome: OpenCodeCallOutcome::Unsent,
    };

    let res = send_command_as_data(
        &pane,
        &CommandDataRoute::CodexPlan,
        &mut || true,
        &mut backend,
    )
    .expect("ok");
    assert_eq!(
        res,
        Some(DataSent {
            at: 5000,
            ran: true
        })
    );

    let gated = send_command_as_data(
        &pane,
        &CommandDataRoute::CodexPlan,
        &mut || false,
        &mut backend,
    )
    .expect("unsent");
    assert_eq!(gated, None);

    backend.plan_outcome = ServedPlanOutcome::Unknown;
    let err = send_command_as_data(
        &pane,
        &CommandDataRoute::CodexPlan,
        &mut || true,
        &mut backend,
    )
    .expect_err("timeout");
    match err {
        ConvAuxError::Herdr(he) => assert_eq!(he.code, "timeout"),
        other => panic!("expected Herdr timeout, got {other:?}"),
    }
}

#[test]
fn send_command_as_data_opencode_handles_2xx_4xx_5xx_and_win32() {
    let pane = make_pane(
        "opencode",
        Some(AgentSessionInfo {
            agent: "opencode".to_string(),
            kind: "id".to_string(),
            source: "herdr:opencode".to_string(),
            value: "ses_abc123".to_string(),
        }),
    );
    let bound = BoundOpenCodeService {
        version: "2.4.5".to_string(),
        session_id: "ses_abc123".to_string(),
        config: OpenCodeServiceConfig {
            base_url: "http://127.0.0.1:4096".to_string(),
            port: 4096,
            pid: 123,
            password: String::new(),
            version: Some("2.4.5".to_string()),
        },
    };
    let mut backend = MockBackend {
        platform: Platform::Linux,
        now: 7777,
        fresh_pane: pane.clone(),
        served: None,
        plan_outcome: ServedPlanOutcome::Unsent,
        turn_outcome: ServedTurnOutcome::Unsent,
        oc_bound: Some(bound),
        oc_outcome: OpenCodeCallOutcome::Status(200),
    };

    let route = CommandDataRoute::OpenCodeCommand {
        name: "review".to_string(),
        text: "all".to_string(),
    };
    assert_eq!(
        send_command_as_data(&pane, &route, &mut || true, &mut backend).expect("200"),
        Some(DataSent {
            at: 7777,
            ran: true
        })
    );
    assert_eq!(
        send_command_as_data(
            &pane,
            &CommandDataRoute::OpenCodeCompact,
            &mut || true,
            &mut backend
        )
        .expect("compact"),
        Some(DataSent {
            at: 7777,
            ran: false
        })
    );

    backend.oc_outcome = OpenCodeCallOutcome::Status(404);
    assert_eq!(
        send_command_as_data(&pane, &route, &mut || true, &mut backend).expect("404 -> None"),
        None
    );

    backend.oc_outcome = OpenCodeCallOutcome::Status(500);
    let err = send_command_as_data(&pane, &route, &mut || true, &mut backend).expect_err("500");
    match err {
        ConvAuxError::Herdr(he) => assert_eq!(he.code, "command_failed"),
        other => panic!("expected command_failed, got {other:?}"),
    }

    backend.platform = Platform::Win32;
    assert_eq!(
        send_command_as_data(&pane, &route, &mut || true, &mut backend).expect("win32 -> None"),
        None
    );
}

#[test]
fn send_codex_text_as_data_handles_started_running_agent_change_and_unknown() {
    let pane = make_pane("codex", None);
    let mut backend = MockBackend {
        platform: Platform::Linux,
        now: 9000,
        fresh_pane: pane.clone(),
        served: Some(ServedStatus {
            thread_id: "t1".to_string(),
            context: None,
            model: None,
            settings: None,
        }),
        plan_outcome: ServedPlanOutcome::Unsent,
        turn_outcome: ServedTurnOutcome::Started { turn_token: 1 },
        oc_bound: None,
        oc_outcome: OpenCodeCallOutcome::Unsent,
    };

    assert_eq!(
        send_codex_text_as_data(&pane, "hello", "cid-1", &mut || true, &mut backend)
            .expect("started"),
        Some(CodexTextSent::Started {
            at: 9000,
            turn_token: 1
        })
    );

    backend.turn_outcome = ServedTurnOutcome::Running { turn_token: 2 };
    assert_eq!(
        send_codex_text_as_data(&pane, "hello", "cid-2", &mut || true, &mut backend)
            .expect("running"),
        Some(CodexTextSent::Running { turn_token: 2 })
    );

    backend.turn_outcome = ServedTurnOutcome::Unknown;
    let err = send_codex_text_as_data(&pane, "hello", "cid-3", &mut || true, &mut backend)
        .expect_err("unknown");
    match err {
        ConvAuxError::Herdr(he) => assert_eq!(he.code, "submit_changed"),
        other => panic!("expected submit_changed, got {other:?}"),
    }

    // Pane left codex -> returns None
    backend.fresh_pane.agent = Some("claude".to_string());
    assert_eq!(
        send_codex_text_as_data(&pane, "hello", "cid-4", &mut || true, &mut backend)
            .expect("left codex"),
        None
    );
}
