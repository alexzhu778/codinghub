//! Boundary unit tests for `sidebar_turns` (`server/core/sidebar-turns.ts`).

use std::collections::HashMap;

use ovis_core_connections::sidebar_turns::{
    AgentLookup, HOOK_GRACE_MS, SessionSnapshot, SidebarDeps, SidebarPane, SidebarSend,
    SidebarTurns, StatusFrame,
};

struct TestDeps {
    now: i64,
    epoch: String,
    agents: HashMap<String, AgentLookup>,
    revisions: HashMap<String, u64>,
    hc_active: bool,
    published: Vec<StatusFrame>,
}

impl TestDeps {
    fn new(now: i64, epoch: &str) -> Self {
        Self {
            now,
            epoch: epoch.to_owned(),
            agents: HashMap::new(),
            revisions: HashMap::new(),
            hc_active: false,
            published: Vec::new(),
        }
    }
}

impl SidebarDeps for TestDeps {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn epoch(&self) -> String {
        self.epoch.clone()
    }

    fn agent(&self, pane: &str) -> AgentLookup {
        self.agents
            .get(pane)
            .cloned()
            .unwrap_or(AgentLookup::Undefined)
    }

    fn revision(&self, pane: &str) -> Option<u64> {
        self.revisions.get(pane).copied()
    }

    fn hc_machine_active(&self) -> bool {
        self.hc_active
    }

    fn publish(&mut self, frame: StatusFrame) {
        self.published.push(frame);
    }
}

#[test]
fn test_sidebar_sending_confirm_sets_fap_working_and_expires_after_grace() {
    let mut deps = TestDeps::new(10_000, "e1");
    deps.agents
        .insert("p1".to_owned(), AgentLookup::Named("claude".to_owned()));
    let mut turns = SidebarTurns::new();

    let handle = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "claude".to_owned(),
                at: 10_000,
                base: Some(1),
            },
        )
        .expect("window should be created");

    // Unconfirmed send does not mark fap_working
    let unconfirmed_frame = turns.frame(&deps, StatusFrame::pane_status("p1", "idle"));
    assert_eq!(unconfirmed_frame.fap_working, None);

    turns.confirm(&mut deps, &handle);
    assert_eq!(deps.published.len(), 1);
    let confirmed_frame = turns.frame(&deps, StatusFrame::pane_status("p1", "idle"));
    assert_eq!(confirmed_frame.fap_working, Some(true));

    // Before expiry: still active
    deps.now = 10_000 + HOOK_GRACE_MS - 1;
    turns.tick(&mut deps);
    assert_eq!(turns.window_count(), 1);
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        Some(true)
    );

    // At expiry: retires and re-publishes
    deps.now = 10_000 + HOOK_GRACE_MS;
    turns.tick(&mut deps);
    assert_eq!(turns.window_count(), 0);
    assert_eq!(deps.published.len(), 2);
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        None
    );
}

#[test]
fn test_sidebar_stale_send_with_non_positive_delay_is_ignored() {
    let mut deps = TestDeps::new(50_000, "e1");
    let mut turns = SidebarTurns::new();
    let handle = turns.sending(
        &mut deps,
        SidebarSend {
            pane: "p1".to_owned(),
            id: "old".to_owned(),
            agent: "codex".to_owned(),
            at: 50_000 - HOOK_GRACE_MS,
            base: None,
        },
    );
    assert!(handle.is_none());
    assert_eq!(turns.window_count(), 0);
}

#[test]
fn test_sidebar_blocked_snapshot_or_frame_forgets_hint_for_good() {
    let mut deps = TestDeps::new(1_000, "e1");
    deps.agents
        .insert("p1".to_owned(), AgentLookup::Named("codex".to_owned()));
    let mut turns = SidebarTurns::new();
    let h = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "codex".to_owned(),
                at: 1_000,
                base: Some(1),
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h);

    let snap = turns.apply(
        &deps,
        SessionSnapshot {
            finish_epoch: Some("e1".to_owned()),
            panes: vec![SidebarPane {
                pane_id: "p1".to_owned(),
                agent: Some("codex".to_owned()),
                agent_status: Some("blocked".to_owned()),
                revision: Some(1),
                finish_id: None,
                background_wait: None,
                turn_failed: None,
                fap_working: None,
            }],
        },
    );
    assert_eq!(snap.panes[0].fap_working, None);
    assert_eq!(turns.window_count(), 0);

    // Even after answering (status returns to idle), hint does not return
    let after = turns.frame(&deps, StatusFrame::pane_status("p1", "idle"));
    assert_eq!(after.fap_working, None);
}

#[test]
fn test_sidebar_checkpoint_guards_observe_against_stale_reads() {
    let mut deps = TestDeps::new(1_000, "e1");
    let mut turns = SidebarTurns::new();
    let h1 = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "claude".to_owned(),
                at: 1_000,
                base: Some(5),
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h1);
    let cp_before_second = turns.checkpoint();

    // A second send replaces the first window
    let h2 = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s2".to_owned(),
                agent: "claude".to_owned(),
                at: 1_200,
                base: Some(6),
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h2);

    // A stale read started before h2 must NOT retire h2
    turns.observe(
        &mut deps,
        "p1",
        Some("working"),
        Some(7),
        Some(&cp_before_second),
    );
    assert_eq!(turns.window_count(), 1);

    // A fresh read begun after h2 with revision > base retires h2 and publishes
    let cp_after_second = turns.checkpoint();
    let pub_before = deps.published.len();
    turns.observe(
        &mut deps,
        "p1",
        Some("idle"),
        Some(7),
        Some(&cp_after_second),
    );
    assert_eq!(turns.window_count(), 0);
    assert_eq!(deps.published.len(), pub_before + 1);
}

#[test]
fn test_sidebar_epoch_change_and_agent_mismatch_suppress_hint() {
    let mut deps = TestDeps::new(1_000, "e1");
    deps.agents
        .insert("p1".to_owned(), AgentLookup::Named("claude".to_owned()));
    let mut turns = SidebarTurns::new();
    let h = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "claude".to_owned(),
                at: 1_000,
                base: None,
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h);

    // Agent changes to another engine -> inactive
    deps.agents
        .insert("p1".to_owned(), AgentLookup::Named("opencode".to_owned()));
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        None
    );

    // Agent is null -> inactive
    deps.agents.insert("p1".to_owned(), AgentLookup::Null);
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        None
    );

    // Restore agent, then change epoch -> inactive
    deps.agents
        .insert("p1".to_owned(), AgentLookup::Named("claude".to_owned()));
    deps.epoch = "e2".to_owned();
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        None
    );
}

#[test]
fn test_sidebar_vacated_suppresses_snapshot_row_fallback_on_republish() {
    let mut deps = TestDeps::new(1_000, "e1");
    let mut turns = SidebarTurns::new();
    let _ = turns.apply(
        &deps,
        SessionSnapshot {
            finish_epoch: Some("e1".to_owned()),
            panes: vec![SidebarPane {
                pane_id: "p1".to_owned(),
                agent: Some("claude".to_owned()),
                agent_status: Some("done".to_owned()),
                revision: Some(1),
                finish_id: Some("f1".to_owned()),
                background_wait: Some(true),
                turn_failed: None,
                fap_working: None,
            }],
        },
    );

    turns.vacated("p1");
    let h = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "claude".to_owned(),
                at: 1_000,
                base: None,
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h);
    // Because p1 was vacated, changed() must not fall back to the old snapshot row ("done", finish_id "f1")
    let published = deps.published.last().unwrap();
    assert_eq!(published.agent_status, "unknown");
    assert_eq!(published.finish_id, None);
    assert_eq!(published.background_wait, None);
}

#[test]
fn test_sidebar_hc_machine_active_suppresses_confirmation_and_hints() {
    let mut deps = TestDeps::new(1_000, "e1");
    deps.hc_active = true;
    let mut turns = SidebarTurns::new();
    let h = turns
        .sending(
            &mut deps,
            SidebarSend {
                pane: "p1".to_owned(),
                id: "s1".to_owned(),
                agent: "claude".to_owned(),
                at: 1_000,
                base: None,
            },
        )
        .unwrap();
    turns.confirm(&mut deps, &h);
    assert!(deps.published.is_empty());
    assert_eq!(
        turns
            .frame(&deps, StatusFrame::pane_status("p1", "idle"))
            .fap_working,
        None
    );
}

#[test]
fn test_sidebar_clear_resets_windows_and_snapshot() {
    let mut deps = TestDeps::new(1_000, "e1");
    let mut turns = SidebarTurns::new();
    let _ = turns.apply(
        &deps,
        SessionSnapshot {
            finish_epoch: Some("e1".to_owned()),
            panes: vec![SidebarPane {
                pane_id: "p1".to_owned(),
                agent: Some("claude".to_owned()),
                agent_status: Some("done".to_owned()),
                revision: Some(2),
                finish_id: Some("f2".to_owned()),
                background_wait: None,
                turn_failed: Some(true),
                fap_working: None,
            }],
        },
    );
    let _ = turns.sending(
        &mut deps,
        SidebarSend {
            pane: "p1".to_owned(),
            id: "s1".to_owned(),
            agent: "claude".to_owned(),
            at: 1_000,
            base: None,
        },
    );
    assert_eq!(turns.window_count(), 1);
    turns.clear();
    assert_eq!(turns.window_count(), 0);
}
