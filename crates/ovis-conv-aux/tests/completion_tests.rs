use std::collections::HashSet;
use std::fs;

use ovis_conv_aux::completion::{CompletionTracker, ResyncPane, TurnRest};
use ovis_pane_state::{AgentInfo, AgentStatus, HerdrPane, SessionSnapshot};
use serde_json::json;
use tempfile::TempDir;

fn make_pane(id: &str, status: AgentStatus, agent: Option<&str>, focused: bool) -> HerdrPane {
    HerdrPane {
        pane_id: id.to_string(),
        workspace_id: String::new(),
        tab_id: String::new(),
        focused,
        cwd: None,
        foreground_cwd: None,
        agent: agent.map(str::to_string),
        agent_status: status,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

fn snapshot(items: &[(&str, AgentStatus, Option<&str>, bool)]) -> SessionSnapshot {
    SessionSnapshot {
        panes: items
            .iter()
            .map(|(id, st, ag, f)| make_pane(id, st.clone(), *ag, *f))
            .collect(),
        agents: items
            .iter()
            .map(|(id, st, ag, _)| AgentInfo {
                pane_id: (*id).to_string(),
                agent: ag.map(str::to_string),
                agent_status: st.clone(),
            })
            .collect(),
    }
}

#[test]
fn stale_unknown_snapshot_does_not_finish_newer_turn() {
    let mut tracker = CompletionTracker::new();
    let at_rest = snapshot(&[("p", AgentStatus::Unknown, Some("codex"), false)]);
    tracker.present(&at_rest);
    let ticket = tracker.begin_snapshot_read();
    tracker.observe("p", AgentStatus::Working, Some("codex"), None);
    let shown = tracker.finish_snapshot_read(ticket, &at_rest, None);
    assert_eq!(shown.panes[0].agent_status, AgentStatus::Working);
    assert!(!tracker.seen("p"));
    assert_eq!(
        tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
        AgentStatus::Done
    );
}

#[test]
fn finish_and_acknowledgment_win_over_older_working_snapshot() {
    for acknowledge in [false, true] {
        let mut tracker = CompletionTracker::new();
        tracker.observe("p", AgentStatus::Working, Some("codex"), None);
        let ticket = tracker.begin_snapshot_read();
        assert_eq!(
            tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
            AgentStatus::Done
        );
        if acknowledge {
            assert!(tracker.seen("p"));
        }
        let old = snapshot(&[("p", AgentStatus::Working, Some("codex"), false)]);
        let shown = tracker.finish_snapshot_read(ticket, &old, None);
        let expected = if acknowledge {
            AgentStatus::Idle
        } else {
            AgentStatus::Done
        };
        assert_eq!(shown.panes[0].agent_status, expected);
        assert_eq!(shown.agents[0].agent_status, expected);
        assert_eq!(
            tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
            if acknowledge {
                AgentStatus::Unknown
            } else {
                AgentStatus::Done
            }
        );
    }
}

#[test]
fn later_snapshot_takes_precedence_on_out_of_order_resolution() {
    for newer_first in [false, true] {
        let mut tracker = CompletionTracker::new();
        let older_ticket = tracker.begin_snapshot_read();
        let newer_ticket = tracker.begin_snapshot_read();
        let working = snapshot(&[("p", AgentStatus::Working, Some("codex"), false)]);
        let unknown = snapshot(&[("p", AgentStatus::Unknown, Some("codex"), false)]);
        if newer_first {
            let _ = tracker.finish_snapshot_read(newer_ticket, &working, None);
            let shown = tracker.finish_snapshot_read(older_ticket, &unknown, None);
            assert_eq!(shown.panes[0].agent_status, AgentStatus::Working);
        } else {
            let _ = tracker.finish_snapshot_read(older_ticket, &unknown, None);
            let shown = tracker.finish_snapshot_read(newer_ticket, &working, None);
            assert_eq!(shown.panes[0].agent_status, AgentStatus::Working);
        }
        assert_eq!(
            tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
            AgentStatus::Done
        );
    }
}

#[test]
fn does_not_revive_forgotten_pane_or_drop_newer_work() {
    let mut tracker = CompletionTracker::new();
    let missing_ticket = tracker.begin_snapshot_read();
    tracker.observe("p", AgentStatus::Working, Some("codex"), None);
    let _ = tracker.finish_snapshot_read(missing_ticket, &snapshot(&[]), None);
    assert_eq!(
        tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
        AgentStatus::Done
    );

    tracker.observe("p", AgentStatus::Working, Some("codex"), None);
    let old_ticket = tracker.begin_snapshot_read();
    tracker.forget("p");
    let shown = tracker.finish_snapshot_read(
        old_ticket,
        &snapshot(&[("p", AgentStatus::Working, Some("codex"), false)]),
        None,
    );
    assert!(shown.panes.is_empty());
    assert_eq!(
        tracker.observe("p", AgentStatus::Unknown, Some("codex"), None),
        AgentStatus::Unknown
    );
}

#[test]
fn reported_only_mode_finishes_only_on_same_agent_working_then_idle() {
    let mut tracker = CompletionTracker::with_options(None, Box::new(|| None), Box::new(|| true));
    tracker.observe("reported", AgentStatus::Working, Some("claude"), None);
    assert_eq!(
        tracker.observe("reported", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Done
    );
    assert_eq!(
        tracker.observe("reported", AgentStatus::Unknown, Some("claude"), None),
        AgentStatus::Unknown
    );

    tracker.observe("cleared", AgentStatus::Working, Some("claude"), None);
    assert_eq!(
        tracker.observe("cleared", AgentStatus::Unknown, Some("claude"), None),
        AgentStatus::Unknown
    );
    assert_eq!(
        tracker.observe("cleared", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Idle
    );

    tracker.observe("paused", AgentStatus::Blocked, Some("claude"), None);
    assert_eq!(
        tracker.observe("paused", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Idle
    );

    tracker.observe("anonymous", AgentStatus::Working, None, None);
    assert_eq!(
        tracker.observe("anonymous", AgentStatus::Idle, None, None),
        AgentStatus::Idle
    );

    tracker.observe("direct", AgentStatus::Working, Some("codex"), None);
    assert_eq!(
        tracker.observe("direct", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Idle
    );
}

#[test]
fn reported_only_resync_finishes_only_matching_agent() {
    let mut tracker = CompletionTracker::with_options(None, Box::new(|| None), Box::new(|| true));
    tracker.observe("same", AgentStatus::Working, Some("claude"), None);
    tracker.observe("other", AgentStatus::Working, Some("codex"), None);
    tracker.observe("cleared", AgentStatus::Working, Some("claude"), None);
    tracker.resync(
        &[
            ResyncPane {
                pane_id: "same".to_string(),
                agent_status: AgentStatus::Idle,
                agent: Some("claude".to_string()),
            },
            ResyncPane {
                pane_id: "other".to_string(),
                agent_status: AgentStatus::Idle,
                agent: Some("claude".to_string()),
            },
            ResyncPane {
                pane_id: "cleared".to_string(),
                agent_status: AgentStatus::Unknown,
                agent: Some("claude".to_string()),
            },
        ],
        &HashSet::new(),
    );
    assert_eq!(
        tracker.observe("same", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Done
    );
    assert_eq!(
        tracker.observe("other", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Idle
    );
    assert_eq!(
        tracker.observe("cleared", AgentStatus::Unknown, Some("claude"), None),
        AgentStatus::Unknown
    );
}

#[test]
fn agent_handoff_stays_working_until_idle_and_drops_when_agent_leaves() {
    let mut tracker = CompletionTracker::new();
    tracker.observe("p", AgentStatus::Working, Some("pi"), None);
    let handoff = snapshot(&[("p", AgentStatus::Unknown, Some("claude"), false)]);
    for _ in 0..3 {
        let presented = tracker.present(&handoff);
        assert_eq!(presented.panes[0].agent_status, AgentStatus::Working);
        assert_eq!(presented.agents[0].agent_status, AgentStatus::Working);
    }
    assert!(!tracker.seen("p"));
    assert_eq!(
        tracker.observe("p", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Done
    );
    assert!(tracker.seen("p"));
    assert!(!tracker.seen("p"));

    tracker.observe("quit", AgentStatus::Working, Some("codex"), None);
    assert_eq!(
        tracker.observe("quit", AgentStatus::Unknown, None, None),
        AgentStatus::Unknown
    );
}

#[test]
fn failed_rest_tracking_and_generations() {
    let mut tracker = CompletionTracker::new();
    tracker.observe("p", AgentStatus::Working, Some("claude"), None);
    assert_eq!(
        tracker.observe(
            "p",
            AgentStatus::Idle,
            Some("claude"),
            Some(TurnRest::Failed)
        ),
        AgentStatus::Idle
    );
    assert!(tracker.failed("p"));
    assert_eq!(tracker.failure("p"), Some(0));

    // Answering after failed rest produces done and clears failed_rest
    assert_eq!(
        tracker.observe(
            "p",
            AgentStatus::Idle,
            Some("claude"),
            Some(TurnRest::Answered)
        ),
        AgentStatus::Done
    );
    assert!(!tracker.failed("p"));
    assert_eq!(tracker.failure("p"), None);

    // Another failure increments failure generation after working ends the first failed rest
    tracker.observe(
        "q",
        AgentStatus::Idle,
        Some("claude"),
        Some(TurnRest::Failed),
    );
    assert_eq!(tracker.failure("q"), Some(0));
    tracker.observe("q", AgentStatus::Working, Some("claude"), None);
    tracker.observe(
        "q",
        AgentStatus::Idle,
        Some("claude"),
        Some(TurnRest::Failed),
    );
    assert_eq!(tracker.failure("q"), Some(1));
}

#[test]
fn persists_finishes_across_restart_for_same_herdr_and_drops_on_mismatch() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("completions.json");

    let mut before = CompletionTracker::with_options(
        Some(file.clone()),
        Box::new(|| Some("herdr-a".to_string())),
        Box::new(|| false),
    );
    before.observe("finished", AgentStatus::Working, Some("codex"), None);
    assert_eq!(
        before.observe("finished", AgentStatus::Unknown, Some("codex"), None),
        AgentStatus::Done
    );
    before.observe("running", AgentStatus::Working, Some("pi"), None);

    let mut after = CompletionTracker::with_options(
        Some(file.clone()),
        Box::new(|| Some("herdr-a".to_string())),
        Box::new(|| false),
    );
    let shown = after.present(&snapshot(&[
        ("finished", AgentStatus::Unknown, Some("codex"), false),
        ("running", AgentStatus::Idle, Some("pi"), false),
    ]));
    assert_eq!(shown.panes[0].agent_status, AgentStatus::Done);
    assert_eq!(shown.panes[1].agent_status, AgentStatus::Idle);
    assert!(after.seen("finished"));

    // Different herdr identity ignores persisted file
    let mut restarted = CompletionTracker::with_options(
        Some(file.clone()),
        Box::new(|| Some("herdr-b".to_string())),
        Box::new(|| false),
    );
    let res = restarted.present(&snapshot(&[(
        "finished",
        AgentStatus::Unknown,
        Some("codex"),
        false,
    )]));
    assert_eq!(res.panes[0].agent_status, AgentStatus::Unknown);

    // Broken JSON starts empty safely
    fs::write(&file, "{not json").expect("write");
    let mut broken = CompletionTracker::with_options(
        Some(file),
        Box::new(|| Some("herdr-a".to_string())),
        Box::new(|| false),
    );
    assert_eq!(
        broken
            .present(&snapshot(&[(
                "p",
                AgentStatus::Idle,
                Some("claude"),
                false
            )]))
            .panes[0]
            .agent_status,
        AgentStatus::Idle
    );
}

#[test]
fn property_restart_keeps_finished_never_promotes_worked() {
    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("completions.json");
    // Deterministic pseudo-random property test across 32 trials (port of completion.restart.property.test.ts)
    let mut seed: u64 = 0x5eed_cafe_1234_5678;
    let mut next_u64 = || {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        seed
    };
    for _ in 0..32 {
        let done_len = ((next_u64() % 8) + 1) as usize;
        let work_len = ((next_u64() % 8) + 1) as usize;
        let finished: Vec<String> = (0..done_len)
            .map(|i| format!("finished-{}-{}", i, next_u64() % 1000))
            .collect();
        let worked: Vec<String> = (0..work_len)
            .map(|i| format!("working-{}-{}", i, next_u64() % 1000))
            .collect();
        fs::write(
            &file,
            serde_json::to_string(&json!({
                "herdr": "fixture",
                "finished": finished,
                "worked": worked,
            }))
            .expect("json"),
        )
        .expect("write");
        let mut restored = CompletionTracker::with_options(
            Some(file.clone()),
            Box::new(|| Some("fixture".to_string())),
            Box::new(|| false),
        );
        for id in &finished {
            assert_eq!(
                restored.observe(id, AgentStatus::Idle, Some("claude"), None),
                AgentStatus::Done
            );
        }
        for id in &worked {
            assert_eq!(
                restored.observe(id, AgentStatus::Idle, Some("claude"), None),
                AgentStatus::Idle
            );
        }
    }
}

#[test]
fn replayed_reports_news_only_on_real_transitions() {
    let mut tracker = CompletionTracker::new();
    assert!(tracker.replayed(
        "fresh",
        AgentStatus::Idle,
        AgentStatus::Working,
        Some("claude")
    ));
    assert_eq!(
        tracker.observe("fresh", AgentStatus::Idle, Some("claude"), None),
        AgentStatus::Done
    );
    assert!(!tracker.replayed(
        "fresh",
        AgentStatus::Idle,
        AgentStatus::Done,
        Some("claude")
    ));
    assert_eq!(tracker.current("fresh"), Some(AgentStatus::Done));
    assert!(tracker.replayed(
        "fresh",
        AgentStatus::Working,
        AgentStatus::Idle,
        Some("claude")
    ));
    assert!(tracker.replayed(
        "fresh",
        AgentStatus::Blocked,
        AgentStatus::Idle,
        Some("claude")
    ));
}
