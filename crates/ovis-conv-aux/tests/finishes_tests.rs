use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::rc::Rc;

use ovis_conv_aux::completion::CompletionTracker;
use ovis_conv_aux::finishes::{Finishes, finish_herdr_identity, herdr_lifetime};
use ovis_herdr_core_proto::pipe::Platform;
use ovis_launch_process_utils::launched_agents::LaunchedAgents;
use ovis_pane_state::{AgentInfo, AgentStatus, HerdrPane, SessionSnapshot};
use tempfile::TempDir;

fn make_snapshot(status: AgentStatus) -> SessionSnapshot {
    SessionSnapshot {
        panes: vec![HerdrPane {
            pane_id: "p".to_string(),
            workspace_id: "w1".to_string(),
            tab_id: "t1".to_string(),
            focused: false,
            cwd: Some("/tmp".to_string()),
            foreground_cwd: None,
            agent: Some("codex".to_string()),
            agent_status: status.clone(),
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        }],
        agents: vec![AgentInfo {
            pane_id: "p".to_string(),
            agent: Some("codex".to_string()),
            agent_status: status,
        }],
    }
}

#[test]
fn counts_completion_tracker_displayed_done_across_turns() {
    let mut tracker = CompletionTracker::new();
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-a".to_string())));

    let mut shown = |status: AgentStatus| {
        let ticket = tracker.begin_snapshot_read();
        let snap = tracker.finish_snapshot_read(ticket, &make_snapshot(status), None);
        finishes.snapshot(&snap, &tracker)
    };

    assert_eq!(shown(AgentStatus::Working).panes[0].finish_id, 0);
    let done = shown(AgentStatus::Unknown);
    assert_eq!(done.panes[0].pane.agent_status, AgentStatus::Done);
    assert_eq!(done.panes[0].finish_id, 1);
    assert_eq!(shown(AgentStatus::Unknown).panes[0].finish_id, 1);
    let _ = shown(AgentStatus::Working);
    assert_eq!(shown(AgentStatus::Unknown).panes[0].finish_id, 2);
}

fn map_rule_status(s: ovis_agent_rules::agent_identity::AgentStatus) -> AgentStatus {
    use ovis_agent_rules::agent_identity::AgentStatus as R;
    match s {
        R::Working => AgentStatus::Working,
        R::Blocked => AgentStatus::Blocked,
        R::Idle => AgentStatus::Idle,
        R::Done => AgentStatus::Done,
        R::Unknown => AgentStatus::Unknown,
    }
}

#[test]
fn counts_only_post_launch_status_not_startup_working_and_done() {
    use ovis_agent_rules::agent_identity::AgentStatus as RuleStatus;
    let mut launched = LaunchedAgents::new();
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    launched.launched("p", "codex", 100);
    assert_eq!(
        finishes
            .status(
                "p",
                map_rule_status(launched.settle("p", RuleStatus::Working, 100))
            )
            .finish_id,
        0
    );
    assert_eq!(
        finishes
            .status(
                "p",
                map_rule_status(launched.settle("p", RuleStatus::Done, 101))
            )
            .finish_id,
        0
    );
    finishes.status(
        "p",
        map_rule_status(launched.settle("p", RuleStatus::Working, 102)),
    );
    assert_eq!(
        finishes
            .status(
                "p",
                map_rule_status(launched.settle("p", RuleStatus::Done, 103))
            )
            .finish_id,
        1
    );
}

#[test]
fn keeps_newer_live_finish_when_older_empty_roster_completes() {
    let mut tracker = CompletionTracker::new();
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    let empty = SessionSnapshot::default();
    let older_ticket = tracker.begin_snapshot_read();

    let s1 = tracker.observe("p", AgentStatus::Working, Some("codex"), None);
    finishes.status("p", s1);
    let s2 = tracker.observe("p", AgentStatus::Done, Some("codex"), None);
    let opened = finishes.status("p", s2);

    let live_ticket = tracker.begin_snapshot_read();
    let live_snap =
        tracker.finish_snapshot_read(live_ticket, &make_snapshot(AgentStatus::Done), None);
    finishes.snapshot(&live_snap, &tracker);

    let older_snap = tracker.finish_snapshot_read(older_ticket, &empty, None);
    finishes.snapshot(&older_snap, &tracker);
    assert_eq!(tracker.current("p"), Some(AgentStatus::Done));
    assert_eq!(finishes.status("p", AgentStatus::Done), opened);

    let fresh_empty = tracker.present(&empty);
    finishes.snapshot(&fresh_empty, &tracker);
    assert_eq!(tracker.current("p"), None);
    assert_eq!(
        finishes.status("p", AgentStatus::Done).finish_id,
        opened.finish_id + 1
    );
}

#[test]
fn resync_respects_newer_exclusions_and_ended_panes() {
    let mut completions = CompletionTracker::new();
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    let st = completions.observe("p", AgentStatus::Done, Some("codex"), None);
    let opened = finishes.status("p", st);
    let mut newer = HashSet::new();
    newer.insert("p".to_string());
    finishes.resync(
        &mut completions,
        &make_snapshot(AgentStatus::Working).panes,
        &newer,
    );
    assert_eq!(
        finishes.status("p", completions.current("p").expect("current")),
        opened
    );

    completions.forget("p");
    finishes.ended("p");
    finishes.resync(
        &mut completions,
        &make_snapshot(AgentStatus::Done).panes,
        &newer,
    );
    assert_eq!(
        finishes.status("p", AgentStatus::Working).finish_id,
        opened.finish_id
    );
    assert_eq!(
        finishes.status("p", AgentStatus::Done).finish_id,
        opened.finish_id + 1
    );
}

#[test]
fn rotates_epoch_on_herdr_identity_change_not_read_failures() {
    let identity = Rc::new(RefCell::new(Some("daemon-a".to_string())));
    let id_clone = Rc::clone(&identity);
    let mut finishes = Finishes::new(Box::new(move || id_clone.borrow().clone()));
    let first = finishes.status("p", AgentStatus::Done);

    let id_clone2 = Rc::clone(&identity);
    let mut other = Finishes::new(Box::new(move || id_clone2.borrow().clone()));
    assert_ne!(other.epoch(), first.finish_epoch);

    *identity.borrow_mut() = None;
    assert_eq!(finishes.epoch(), first.finish_epoch);

    *identity.borrow_mut() = Some("daemon-a".to_string());
    assert_eq!(finishes.status("p", AgentStatus::Done), first);

    *identity.borrow_mut() = Some("daemon-b".to_string());
    let restarted = finishes.status("p", AgentStatus::Done);
    assert_ne!(restarted.finish_epoch, first.finish_epoch);
    assert_eq!(restarted.finish_id, 1);
}

#[test]
fn herdr_lifetime_and_finish_herdr_identity() {
    let id = "66306:1234567:1790829888292852700";
    let lt = herdr_lifetime(id);
    assert_eq!(lt, herdr_lifetime(id));
    assert_eq!(lt.len(), 32);
    assert!(
        lt.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert!(!lt.contains("1234567"));
    assert_ne!(herdr_lifetime("66306:1234568:1790829888292852700"), lt);

    let dir = TempDir::new().expect("tempdir");
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    fs::write(&first, "123:1790829888292852700").expect("write");
    fs::write(&second, "123:1790829888292852701").expect("write");
    assert_ne!(
        finish_herdr_identity(first.to_str(), Platform::Linux, None),
        finish_herdr_identity(second.to_str(), Platform::Linux, None)
    );
    assert_ne!(
        finish_herdr_identity(first.to_str(), Platform::Win32, None),
        finish_herdr_identity(second.to_str(), Platform::Win32, None)
    );
    assert_eq!(
        finish_herdr_identity(dir.path().join("missing").to_str(), Platform::Linux, None),
        None
    );
}

#[test]
fn moved_pane_preserves_and_renumbers_finish_ids_across_single_and_chained_moves() {
    let mut finishes = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    finishes.status("w1:p1", AgentStatus::Working);
    assert_eq!(finishes.status("w1:p1", AgentStatus::Done).finish_id, 1);
    finishes.moved("w1:p1", "w2:p1");
    assert_eq!(finishes.status("w2:p1", AgentStatus::Done).finish_id, 1);
    finishes.status("w2:p1", AgentStatus::Working);
    assert_eq!(finishes.status("w2:p1", AgentStatus::Done).finish_id, 2);
    assert_eq!(finishes.status("w1:p1", AgentStatus::Done).finish_id, 2);

    // Reused target ID renumbering
    let mut f2 = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    for _ in 0..4 {
        f2.status("w2:p1", AgentStatus::Working);
        f2.status("w2:p1", AgentStatus::Done);
    }
    f2.status("w2:p1", AgentStatus::Unknown);
    f2.status("w1:p1", AgentStatus::Working);
    assert_eq!(f2.status("w1:p1", AgentStatus::Done).finish_id, 1);
    let renumber = f2.moved("w1:p1", "w2:p1");
    assert_eq!(f2.status("w2:p1", AgentStatus::Done).finish_id, 5);
    assert_eq!(renumber.apply(1), 5);
    assert_eq!(renumber.apply(0), 0);

    // Chained moves a -> b -> c with late old-ID working
    let mut f3 = Finishes::new(Box::new(|| Some("daemon-a".to_string())));
    f3.status("a", AgentStatus::Working);
    assert_eq!(f3.status("a", AgentStatus::Done).finish_id, 1);
    f3.moved("a", "b");
    f3.moved("b", "c");
    f3.status("a", AgentStatus::Working);
    assert_eq!(f3.status("c", AgentStatus::Done).finish_id, 2);
}
