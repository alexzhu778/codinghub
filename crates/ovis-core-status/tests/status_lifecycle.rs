//! Self-contained lifecycle, exit, close, focus, move, holder-lost, and browser-grant tests
//! ported from non-pruned cases of `server/core/status.test.ts`.

use indexmap::{IndexMap, IndexSet};
use ovis_core_status::{
    AgentStatus, HOLDER_LOST_QUIET_MS, HerdrPane, MovedRenumber, PendingFault, PushEvent, RawPane,
    RawSnapshot, StatusHub, StatusHubConfig, StatusHubHost, StatusServerMessage, TurnEvent,
};

#[derive(Default)]
struct TestHost {
    now: i64,
    frames: Vec<StatusServerMessage>,
    pushes: Vec<PushEvent>,
    pending_statuses: Vec<(String, AgentStatus)>,
    pending_baselines: Vec<(String, AgentStatus, i64)>,
    pending_drains: Vec<String>,
    pending_holds: Vec<(String, PendingFault)>,
    pending_forgets: Vec<String>,
    browser_tokens: IndexMap<String, String>,
    vacated: Vec<String>,
    seen_moves: Vec<(String, String, MovedRenumber)>,
    pane_moves: Vec<(String, String)>,
    desktop_changes: usize,
    usage_invalidated: Vec<String>,
    usage_login_provider: Option<String>,
}

impl TestHost {
    fn new(now: i64) -> Self {
        Self {
            now,
            ..Self::default()
        }
    }

    fn pane_status_frames(&self) -> Vec<&StatusServerMessage> {
        self.frames
            .iter()
            .filter(|m| matches!(m, StatusServerMessage::PaneStatus { .. }))
            .collect()
    }
}

impl StatusHubHost for TestHost {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn broadcast(&mut self, msg: StatusServerMessage) {
        self.frames.push(msg);
    }

    fn push_event(&mut self, event: PushEvent) {
        self.pushes.push(event);
    }

    fn desktop_activity_changed(&mut self) {
        self.desktop_changes += 1;
    }

    fn pending_status(&mut self, pane_id: &str, status: AgentStatus) {
        self.pending_statuses.push((pane_id.to_owned(), status));
    }

    fn pending_baseline(&mut self, pane_id: &str, status: AgentStatus, asked_at: i64) {
        self.pending_baselines
            .push((pane_id.to_owned(), status, asked_at));
    }

    fn pending_forget(&mut self, pane_id: &str) {
        self.pending_forgets.push(pane_id.to_owned());
    }

    fn drain_pending(&mut self, pane_id: &str) {
        self.pending_drains.push(pane_id.to_owned());
    }

    fn hold_pending_pane(&mut self, pane_id: &str, fault: PendingFault) {
        self.pending_holds.push((pane_id.to_owned(), fault));
    }

    fn forget_browser_token(&mut self, pane_id: &str, _keep_if_restarting: bool) {
        self.browser_tokens.shift_remove(pane_id);
    }

    fn move_browser_token(&mut self, from: &str, to: &str) {
        if let Some(tok) = self.browser_tokens.shift_remove(from) {
            self.browser_tokens.insert(to.to_owned(), tok);
        }
    }

    fn keep_browser_tokens(
        &mut self,
        keep_ids: &IndexSet<String>,
        _asked_at: i64,
        _present_ids: &IndexSet<String>,
        _with_agent_ids: &IndexSet<String>,
    ) {
        self.browser_tokens.retain(|k, _| keep_ids.contains(k));
    }

    fn pane_vacated(&mut self, pane_id: &str) {
        self.vacated.push(pane_id.to_owned());
    }

    fn seen_moved(&mut self, from: &str, to: &str, renumber: MovedRenumber) {
        self.seen_moves
            .push((from.to_owned(), to.to_owned(), renumber));
    }

    fn pane_moved(&mut self, from: &str, to: &str) {
        self.pane_moves.push((from.to_owned(), to.to_owned()));
    }

    fn usage_login_ended(&mut self, _pane_id: &str) -> Option<String> {
        self.usage_login_provider.clone()
    }

    fn usage_invalidate(&mut self, provider: &str) {
        self.usage_invalidated.push(provider.to_owned());
    }
}

fn make_pane(
    pane_id: &str,
    agent: Option<&str>,
    status: AgentStatus,
    tid: Option<&str>,
) -> RawPane {
    RawPane::new(
        HerdrPane {
            pane_id: pane_id.to_owned(),
            workspace_id: "w1".to_owned(),
            tab_id: "w1:t1".to_owned(),
            focused: false,
            cwd: Some("/work/app".to_owned()),
            foreground_cwd: None,
            agent: agent.map(str::to_owned),
            agent_status: status,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
        tid.map(str::to_owned),
        Some(1),
    )
}

#[test]
fn revokes_browser_grant_on_agent_leave_via_event_and_snapshot() {
    for via_event in [true, false] {
        let mut host = TestHost::new(10_000);
        host.browser_tokens
            .insert("browser-owner".to_owned(), "tok-1".to_owned());
        let mut hub = StatusHub::new(
            StatusHubConfig::default(),
            Box::new(|| Some("herdr-a".to_owned())),
            Box::new(|| false),
        );
        let pane = make_pane(
            "browser-owner",
            Some("claude"),
            AgentStatus::Idle,
            Some("t1"),
        );
        hub.on_status(
            &mut host,
            "browser-owner",
            AgentStatus::Idle,
            Some("claude"),
            None,
            None,
        )
        .unwrap();
        hub.on_baseline(
            &mut host,
            std::slice::from_ref(&pane),
            &IndexSet::new(),
            10_001,
            &IndexMap::new(),
            &[],
        );
        assert!(host.browser_tokens.contains_key("browser-owner"));
        if via_event {
            hub.on_status(
                &mut host,
                "browser-owner",
                AgentStatus::Unknown,
                None,
                None,
                None,
            )
            .unwrap();
        } else {
            let shell = make_pane("browser-owner", None, AgentStatus::Idle, Some("t1"));
            hub.on_baseline(
                &mut host,
                &[shell],
                &IndexSet::new(),
                10_002,
                &IndexMap::new(),
                &[],
            );
        }
        assert!(!host.browser_tokens.contains_key("browser-owner"));
    }
}

#[test]
fn keeps_moved_pane_browser_grant_for_move_first_and_roster_first() {
    for move_first in [true, false] {
        let mut host = TestHost::new(20_000);
        host.browser_tokens
            .insert("browser-old".to_owned(), "tok-move".to_owned());
        let mut hub = StatusHub::new(
            StatusHubConfig::default(),
            Box::new(|| Some("herdr-b".to_owned())),
            Box::new(|| false),
        );
        let before = make_pane(
            "browser-old",
            Some("claude"),
            AgentStatus::Idle,
            Some("term-1"),
        );
        let after = make_pane(
            "browser-new",
            Some("claude"),
            AgentStatus::Idle,
            Some("term-1"),
        );
        hub.on_baseline(
            &mut host,
            &[before],
            &IndexSet::new(),
            20_001,
            &IndexMap::new(),
            &[],
        );
        assert_eq!(
            host.browser_tokens.get("browser-old").map(String::as_str),
            Some("tok-move")
        );

        if move_first {
            hub.on_pane_moved(&mut host, "browser-old", "browser-new", AgentStatus::Idle);
            assert_eq!(
                host.browser_tokens.get("browser-new").map(String::as_str),
                Some("tok-move")
            );
            hub.on_baseline(
                &mut host,
                std::slice::from_ref(&after),
                &IndexSet::new(),
                20_002,
                &IndexMap::new(),
                &[],
            );
        } else {
            hub.on_baseline(
                &mut host,
                std::slice::from_ref(&after),
                &IndexSet::new(),
                20_002,
                &IndexMap::new(),
                &[],
            );
            assert_eq!(
                host.browser_tokens.get("browser-new").map(String::as_str),
                Some("tok-move")
            );
            hub.on_pane_moved(&mut host, "browser-old", "browser-new", AgentStatus::Idle);
        }
        hub.on_baseline(
            &mut host,
            &[after],
            &IndexSet::new(),
            20_003,
            &IndexMap::new(),
            &[],
        );
        assert_eq!(
            host.browser_tokens.get("browser-new").map(String::as_str),
            Some("tok-move")
        );
    }
}

#[test]
fn keeps_browser_grant_across_two_moves_with_in_flight_roster() {
    let mut host = TestHost::new(30_000);
    host.browser_tokens
        .insert("browser-one".to_owned(), "tok-2".to_owned());
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    let first = make_pane(
        "browser-one",
        Some("claude"),
        AgentStatus::Idle,
        Some("term-x"),
    );
    let third = make_pane(
        "browser-three",
        Some("claude"),
        AgentStatus::Idle,
        Some("term-x"),
    );
    hub.on_baseline(
        &mut host,
        &[first],
        &IndexSet::new(),
        30_001,
        &IndexMap::new(),
        &[],
    );
    hub.on_pane_moved(&mut host, "browser-one", "browser-two", AgentStatus::Idle);
    hub.on_baseline(
        &mut host,
        &[third],
        &IndexSet::new(),
        30_002,
        &IndexMap::new(),
        &[],
    );
    assert_eq!(
        host.browser_tokens.get("browser-three").map(String::as_str),
        Some("tok-2")
    );
    hub.on_pane_moved(&mut host, "browser-two", "browser-three", AgentStatus::Idle);
    assert_eq!(
        host.browser_tokens.get("browser-three").map(String::as_str),
        Some("tok-2")
    );
}

#[test]
fn pane_closed_cleans_up_without_exited_broadcast_or_ended_alert() {
    let mut host = TestHost::new(10_000);
    host.usage_login_provider = Some("claude".to_owned());
    let mut hub = StatusHub::new(
        StatusHubConfig {
            desktop_activity: true,
            ..StatusHubConfig::default()
        },
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    host.frames.clear();
    host.pushes.clear();

    hub.on_pane_closed(&mut host, "w1:p1");

    assert!(
        !host
            .frames
            .iter()
            .any(|f| matches!(f, StatusServerMessage::PaneExited { .. }))
    );
    assert!(
        host.pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Closed { pane_id } if pane_id == "w1:p1"))
    );
    assert!(
        !host
            .pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Ended { .. }))
    );
    assert_eq!(host.pending_holds.len(), 1);
    assert_eq!(host.pending_holds[0].1.code, "pane_not_found");
    assert_eq!(host.vacated, vec!["w1:p1"]);
    assert_eq!(host.usage_invalidated, vec!["claude"]);
}

#[test]
fn pane_ended_broadcasts_pane_exited_and_alerts_ended() {
    let mut host = TestHost::new(10_000);
    let mut hub = StatusHub::new(
        StatusHubConfig {
            desktop_activity: true,
            ..StatusHubConfig::default()
        },
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    host.frames.clear();
    host.pushes.clear();

    hub.on_pane_ended(&mut host, "w1:p1");

    assert!(
        host.frames.iter().any(
            |f| matches!(f, StatusServerMessage::PaneExited { pane_id } if pane_id == "w1:p1")
        )
    );
    assert!(
        host.pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Ended { pane_id } if pane_id == "w1:p1"))
    );
    assert!(host.desktop_changes > 0);
}

#[test]
fn focus_clears_done_to_idle_unless_passing() {
    let mut host = TestHost::new(10_000);
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| Some("herdr-1".to_owned())),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Idle,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));

    host.frames.clear();
    hub.on_focus(&mut host, "w1:p1", true);
    assert_eq!(host.frames, vec![StatusServerMessage::SessionChanged]);
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));

    host.frames.clear();
    hub.on_focus(&mut host, "w1:p1", false);
    assert!(matches!(
        host.frames[0],
        StatusServerMessage::SessionChanged
    ));
    assert!(matches!(
        &host.frames[1],
        StatusServerMessage::PaneFocused { pane_id } if pane_id == "w1:p1"
    ));
    assert!(matches!(
        host.pane_status_frames().last(),
        Some(StatusServerMessage::PaneStatus {
            pane_id,
            agent_status: AgentStatus::Idle,
            ..
        }) if pane_id == "w1:p1"
    ));
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Idle));
}

#[test]
fn holder_lost_suppresses_bursts_within_quiet_window() {
    let mut host = TestHost::new(50_000);
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_holder_lost(&mut host);
    host.now += HOLDER_LOST_QUIET_MS - 1;
    hub.on_holder_lost(&mut host);
    assert_eq!(
        host.frames
            .iter()
            .filter(|m| matches!(m, StatusServerMessage::TerminalsLost))
            .count(),
        1
    );
    host.now += 1;
    hub.on_holder_lost(&mut host);
    assert_eq!(
        host.frames
            .iter()
            .filter(|m| matches!(m, StatusServerMessage::TerminalsLost))
            .count(),
        2
    );
}

#[test]
fn current_herdr_lifetime_requires_matching_live_identity() {
    let identity = std::rc::Rc::new(std::cell::RefCell::new(Some("sock-a".to_owned())));
    let id_clone = std::rc::Rc::clone(&identity);
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(move || id_clone.borrow().clone()),
        Box::new(|| false),
    );
    assert_eq!(hub.current_herdr_lifetime(), None);
    hub.set_live_herdr(Some("sock-a".to_owned()));
    let live = hub.current_herdr_lifetime();
    assert!(live.is_some());
    *identity.borrow_mut() = Some("sock-b".to_owned());
    assert_eq!(hub.current_herdr_lifetime(), None);
}

#[test]
fn pane_move_transfers_failure_overlay_and_broadcasts_pane_moved() {
    let mut host = TestHost::new(10_000);
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| Some("herdr-1".to_owned())),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("claude"),
        None,
        None,
    )
    .unwrap();
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "claude",
        TurnEvent::began(Some("p1".to_owned())),
    );
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "claude",
        TurnEvent::ended(Some("p1".to_owned()), true, None),
    );
    hub.on_pane_moved(&mut host, "w1:p1", "w1:p2", AgentStatus::Idle);

    assert!(host.frames.iter().any(|f| matches!(
        f,
        StatusServerMessage::PaneMoved { from, to } if from == "w1:p1" && to == "w1:p2"
    )));
    assert_eq!(
        host.pane_moves,
        vec![("w1:p1".to_owned(), "w1:p2".to_owned())]
    );
    assert_eq!(host.seen_moves.len(), 1);
    assert_eq!(
        hub.display_status("w1:p2", &AgentStatus::Done),
        AgentStatus::Idle
    );
    assert_eq!(
        hub.display_status("w1:p1", &AgentStatus::Done),
        AgentStatus::Done
    );
}

#[test]
fn structure_change_and_stop_lifecycle() {
    let mut host = TestHost::new(10_000);
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_structure_change(&mut host);
    assert_eq!(host.frames, vec![StatusServerMessage::SessionChanged]);
    assert!(!hub.is_stopped());
    hub.stop();
    assert!(hub.is_stopped());
    // Snapshot after stop returns raw untouched without mutating tracked agents.
    let raw = RawSnapshot {
        panes: vec![make_pane(
            "w1:p9",
            Some("claude"),
            AgentStatus::Working,
            None,
        )],
        agents: vec![],
        tabs: vec![],
    };
    let _ = hub.apply_raw_snapshot(&mut host, raw, 1, 1, None);
    assert_eq!(hub.agent_of("w1:p9"), None);
}
