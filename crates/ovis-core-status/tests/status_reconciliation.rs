//! Self-contained OpenCode reconciliation, background waits, task agents, card-waits pacing,
//! out-of-order snapshot handling, sidebar turns, and telemetry visit gating tests.

use indexmap::{IndexMap, IndexSet};
use ovis_core_status::{
    AgentSessionInfo, AgentStatus, AgentsMode, CARD_UNWATCHED_EVERY, CardRead, ForegroundProcess,
    FoundCard, HerdrPane, PaneProcessInfo, PushEvent, RawPane, RawSnapshot, SidebarSend,
    StatusError, StatusHub, StatusHubConfig, StatusHubHost, StatusServerMessage, VERSION_RETRY_MS,
    VISIT_READ_MS, WaitLimits, WaitingKind, shell_alone,
};

#[derive(Default)]
struct ReconcileHost {
    now: i64,
    agents_mode: Option<AgentsMode>,
    frames: Vec<StatusServerMessage>,
    pushes: Vec<PushEvent>,
    verified_opencode: Vec<String>,
    released_opencode: Vec<(String, Option<u64>)>,
    proc_info: IndexMap<String, PaneProcessInfo>,
    stopped_jobs: IndexSet<u32>,
    noted_folders: Vec<Vec<String>>,
    card_reads: IndexMap<String, CardRead>,
    card_read_calls: Vec<String>,
    claude_counts: IndexMap<String, usize>,
    opencode_counts: IndexMap<String, usize>,
    task_counts: IndexMap<String, usize>,
}

impl StatusHubHost for ReconcileHost {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn agents_mode(&self) -> AgentsMode {
        self.agents_mode.unwrap_or(AgentsMode::Detected)
    }

    fn broadcast(&mut self, msg: StatusServerMessage) {
        self.frames.push(msg);
    }

    fn push_event(&mut self, event: PushEvent) {
        self.pushes.push(event);
    }

    fn opencode_verified_panes(&self) -> Vec<String> {
        self.verified_opencode.clone()
    }

    fn opencode_release_pane(&mut self, pane_id: &str, checkpoint: Option<u64>) {
        self.released_opencode
            .push((pane_id.to_owned(), checkpoint));
    }

    fn pane_process_info(&mut self, pane_id: &str) -> Option<PaneProcessInfo> {
        self.proc_info.get(pane_id).cloned()
    }

    fn stopped_agent_job(&mut self, shell_pid: u32, _agent: &str, _pane_id: &str) -> bool {
        self.stopped_jobs.contains(&shell_pid)
    }

    fn note_pane_folders(&mut self, folders: &[String]) {
        self.noted_folders.push(folders.to_vec());
    }

    fn waiting_card(&mut self, pane: &HerdrPane, _all_panes: &[HerdrPane]) -> CardRead {
        self.card_read_calls.push(pane.pane_id.clone());
        self.card_reads
            .get(&pane.pane_id)
            .cloned()
            .unwrap_or(CardRead::None)
    }

    fn claude_count_of(&self, pane_id: &str) -> usize {
        self.claude_counts.get(pane_id).copied().unwrap_or(0)
    }

    fn opencode_count_of(&self, pane_id: &str) -> usize {
        self.opencode_counts.get(pane_id).copied().unwrap_or(0)
    }

    fn task_agent_count_of(&self, pane_id: &str, _agent: &str) -> usize {
        self.task_counts.get(pane_id).copied().unwrap_or(0)
    }
}

fn pane(pane_id: &str, agent: Option<&str>, status: AgentStatus) -> RawPane {
    RawPane::new(
        HerdrPane {
            pane_id: pane_id.to_owned(),
            workspace_id: "w1".to_owned(),
            tab_id: "w1:t1".to_owned(),
            focused: false,
            cwd: Some("/repo/a".to_owned()),
            foreground_cwd: Some("/repo/b".to_owned()),
            agent: agent.map(str::to_owned),
            agent_status: status,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
        Some(format!("tid-{pane_id}")),
        Some(1),
    )
}

#[test]
fn opencode_shell_alone_detects_bash_and_respects_ctrl_z_and_win32() {
    let bash_info = PaneProcessInfo {
        pane_id: "w1:p1".to_owned(),
        shell_pid: Some(41000),
        foreground_processes: vec![ForegroundProcess {
            pid: 41000,
            name: "bash".to_owned(),
            argv: vec!["/bin/bash".to_owned()],
            argv0: None,
        }],
    };
    assert_eq!(shell_alone(Some(&bash_info)), Some(41000));

    let exec_opencode = PaneProcessInfo {
        pane_id: "w1:p1".to_owned(),
        shell_pid: Some(41000),
        foreground_processes: vec![ForegroundProcess {
            pid: 41000,
            name: "opencode".to_owned(),
            argv: vec!["/usr/bin/opencode".to_owned()],
            argv0: None,
        }],
    };
    assert_eq!(shell_alone(Some(&exec_opencode)), None);

    let mut host = ReconcileHost::default();
    host.verified_opencode.push("w1:p1".to_owned());
    host.proc_info.insert("w1:p1".to_owned(), bash_info);
    let p = pane("w1:p1", Some("opencode"), AgentStatus::Unknown).pane;

    let hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    let detected = hub.detect_opencode_shell_alone(&mut host, std::slice::from_ref(&p));
    assert!(detected.contains("w1:p1"));

    // Ctrl+Z stopped job keeps ownership.
    host.stopped_jobs.insert(41000);
    let detected_ctrl_z = hub.detect_opencode_shell_alone(&mut host, std::slice::from_ref(&p));
    assert!(detected_ctrl_z.is_empty());

    // Windows skips shell-alone check.
    host.stopped_jobs.clear();
    let win_hub = StatusHub::new(
        StatusHubConfig {
            is_win32: true,
            ..StatusHubConfig::default()
        },
        Box::new(|| None),
        Box::new(|| false),
    );
    assert!(
        win_hub
            .detect_opencode_shell_alone(&mut host, &[p])
            .is_empty()
    );
}

#[test]
fn on_reconciled_releases_verified_opencode_pane_when_left() {
    let mut host = ReconcileHost::default();
    host.verified_opencode.push("w1:p1".to_owned());
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    let mut shell_panes = IndexSet::new();
    shell_panes.insert("w1:p1".to_owned());
    let p = pane("w1:p1", Some("opencode"), AgentStatus::Unknown).pane;
    hub.on_reconciled(&mut host, &[p], &shell_panes, Some(42));
    assert_eq!(host.released_opencode, vec![("w1:p1".to_owned(), Some(42))]);
}

#[test]
fn background_wait_holds_agy_turn_and_expires_on_timer() {
    let mut host = ReconcileHost {
        now: 100_000,
        ..ReconcileHost::default()
    };
    let mut hub = StatusHub::new(
        StatusHubConfig {
            background_wait: WaitLimits {
                grace: 5_000,
                limit: 30_000,
            },
            ..StatusHubConfig::default()
        },
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("agy"),
        None,
        None,
    )
    .unwrap();
    hub.on_task_agent_changed(&mut host, "w1:p1", "agy", 1, 1, Some(100_000), true, false);
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Idle,
        Some("agy"),
        None,
        None,
    )
    .unwrap();
    assert!(hub.waiting_on("w1:p1"));

    // Task ends -> grace period begins (5s).
    hub.on_task_agent_changed(&mut host, "w1:p1", "agy", 0, 0, Some(100_000), true, false);
    assert!(hub.waiting_on("w1:p1"));

    host.now += 5_000;
    hub.wait_timer_tick(&mut host);
    assert!(!hub.waiting_on("w1:p1"));
    assert!(matches!(
        host.pushes.last(),
        Some(PushEvent::Status {
            pane_id,
            status: AgentStatus::Done,
            ..
        }) if pane_id == "w1:p1"
    ));
}

#[test]
fn list_only_task_agents_kimi_and_muse_broadcast_count_without_holding_wait() {
    for agent in ["kimi", "muse"] {
        let mut host = ReconcileHost {
            now: 10_000,
            ..ReconcileHost::default()
        };
        let mut hub = StatusHub::new(
            StatusHubConfig::default(),
            Box::new(|| None),
            Box::new(|| false),
        );
        hub.on_status(
            &mut host,
            "w1:p1",
            AgentStatus::Working,
            Some(agent),
            None,
            None,
        )
        .unwrap();
        hub.on_status(
            &mut host,
            "w1:p1",
            AgentStatus::Idle,
            Some(agent),
            None,
            None,
        )
        .unwrap();
        hub.on_task_agent_changed(&mut host, "w1:p1", agent, 2, 2, Some(10_000), true, false);
        assert!(!hub.waiting_on("w1:p1"));
        assert!(matches!(
            host.frames.last(),
            Some(StatusServerMessage::PaneStatus {
                background_tasks: Some(2),
                ..
            })
        ));
    }
}

#[test]
fn card_waits_pacing_and_prompt_answer_reconciliation() {
    let mut host = ReconcileHost {
        now: 10_000,
        agents_mode: Some(AgentsMode::Reported),
        ..ReconcileHost::default()
    };
    host.card_reads.insert(
        "w1:p1".to_owned(),
        CardRead::Found(FoundCard {
            kind: Some(WaitingKind::Permission),
            id: "card-1".to_owned(),
            asking: Some("ask-1".to_owned()),
        }),
    );
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| true),
    );
    let raw = RawSnapshot {
        panes: vec![
            pane("w1:p1", Some("codex"), AgentStatus::Working),
            pane("w1:p2", Some("codex"), AgentStatus::Working),
        ],
        agents: vec![],
        tabs: vec![],
    };
    let _ = hub.client_snapshot(&mut host, raw.clone());

    // Tick 0 reads all panes (CARD_UNWATCHED_EVERY = 3).
    let mut shown = IndexSet::new();
    shown.insert("w1:p1".to_owned());
    hub.card_pace(&mut host, &shown);
    assert!(hub.cards().waiting("w1:p1"));
    assert_eq!(
        hub.shown_status("w1:p1", &AgentStatus::Working),
        AgentStatus::Blocked
    );
    assert!(
        host.pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Assume { pane_id, .. } if pane_id == "w1:p1"))
    );

    // Tick 1 and 2 read only `shown` panes (w1:p1), not unwatched w1:p2.
    host.card_read_calls.clear();
    for _ in 1..CARD_UNWATCHED_EVERY {
        hub.card_pace(&mut host, &shown);
    }
    assert!(host.card_read_calls.iter().all(|id| id == "w1:p1"));

    // Answering the card and finding CardRead::None clears the wait in 1 read.
    host.card_reads.insert("w1:p1".to_owned(), CardRead::None);
    hub.on_prompt_answered(&mut host, "w1:p1", true, Some("ask-1"));
    assert!(!hub.cards().waiting("w1:p1"));
}

#[test]
fn out_of_order_snapshot_does_not_overwrite_newer_folders_or_sessions() {
    let mut host = ReconcileHost::default();
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    let raw_new = RawSnapshot {
        panes: vec![pane("w1:p1", Some("claude"), AgentStatus::Working)],
        agents: vec![],
        tabs: vec![],
    };
    let raw_old = RawSnapshot {
        panes: vec![pane("w1:p1", Some("codex"), AgentStatus::Idle)],
        agents: vec![],
        tabs: vec![],
    };
    let _ = hub.apply_raw_snapshot(&mut host, raw_new, 2, 2, None);
    assert_eq!(host.noted_folders.len(), 1);
    assert_eq!(host.noted_folders[0], vec!["/repo/a", "/repo/b"]);

    // Older title_read (1 <= 2) does not call note_pane_folders or overwrite agent_now.
    let _ = hub.apply_raw_snapshot(&mut host, raw_old, 1, 1, None);
    assert_eq!(host.noted_folders.len(), 1);
    assert_eq!(hub.agent_of("w1:p1"), Some("claude"));
}

#[test]
fn visit_gating_and_version_retry_cache_and_invalid_pane_id() {
    let mut host = ReconcileHost {
        now: 100_000,
        ..ReconcileHost::default()
    };
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    assert!(hub.should_read_visit(&host, false));
    assert!(!hub.should_read_visit(&host, false));
    host.now += VISIT_READ_MS;
    assert!(hub.should_read_visit(&host, false));

    let session = AgentSessionInfo {
        agent: "claude".to_owned(),
        kind: "id".to_owned(),
        source: "hook".to_owned(),
        value: "s1".to_owned(),
    };
    let mut calls = 0;
    let v1 = hub.cached_visit_version(&host, "w1:p1", Some("claude"), Some(&session), || {
        calls += 1;
        None
    });
    assert_eq!(v1, None);
    let _ = hub.cached_visit_version(&host, "w1:p1", Some("claude"), Some(&session), || {
        calls += 1;
        Some("2.0.0".to_owned())
    });
    assert_eq!(calls, 1);
    host.now += VERSION_RETRY_MS;
    let v2 = hub.cached_visit_version(&host, "w1:p1", Some("claude"), Some(&session), || {
        calls += 1;
        Some("2.0.0".to_owned())
    });
    assert_eq!(calls, 2);
    assert_eq!(v2.as_deref(), Some("2.0.0"));

    // Blank pane IDs (including JS whitespace like \u{00A0}) are rejected with StatusError::InvalidPaneId.
    let err = hub
        .on_status(
            &mut host,
            " \u{00A0}\t ",
            AgentStatus::Idle,
            Some("claude"),
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, StatusError::InvalidPaneId(_)));
}

#[test]
fn sidebar_turns_grace_window_integrates_with_client_snapshot() {
    let mut host = ReconcileHost {
        now: 10_000,
        ..ReconcileHost::default()
    };
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| Some("herdr-sb".to_owned())),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Idle,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    let handle = hub
        .sidebar_sending(
            &mut host,
            SidebarSend {
                pane: "w1:p1".to_owned(),
                id: "send-1".to_owned(),
                agent: "claude".to_owned(),
                at: 10_000,
                base: Some(1),
            },
        )
        .unwrap();
    hub.sidebar_confirm(&mut host, &handle);

    let snap = hub.client_snapshot(
        &mut host,
        RawSnapshot {
            panes: vec![pane("w1:p1", Some("claude"), AgentStatus::Idle)],
            agents: vec![],
            tabs: vec![],
        },
    );
    assert_eq!(snap.panes[0].fap_working, Some(true));
}
