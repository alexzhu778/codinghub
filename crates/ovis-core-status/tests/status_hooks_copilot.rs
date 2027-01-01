//! Self-contained Copilot activity/hook, Claude hook/Stop/failure, Codex hook/turn-end,
//! and pruned-engine exclusion tests.

use std::fs::{OpenOptions, write};
use std::io::Write;

use indexmap::IndexMap;
use ovis_core_status::{
    AgentStatus, ClaudeTurnEnd, CopilotActivityProvider, HerdrPane, PushEvent, RawPane,
    RawSnapshot, StatusHub, StatusHubConfig, StatusHubHost, StatusServerMessage, TurnEndOutcome,
    TurnEvent, WENT_ON_READ, is_retained_engine,
};
use tempfile::tempdir;

#[derive(Default)]
struct MockCopilotActivity {
    states: IndexMap<String, bool>,
    next_tick_state: Option<(String, bool)>,
    stopped: bool,
}

impl CopilotActivityProvider for MockCopilotActivity {
    fn forget(&mut self, pane_id: &str) {
        self.states.shift_remove(pane_id);
    }

    fn processing_of(&self, pane_id: &str) -> Option<bool> {
        self.states.get(pane_id).copied()
    }

    fn tick(&mut self, _panes: &[HerdrPane], _herdr_lifetime: Option<&str>, watched: bool) -> bool {
        if !watched {
            return false;
        }
        if let Some((pane_id, val)) = self.next_tick_state.take() {
            let prev = self.states.insert(pane_id, val);
            return prev != Some(val);
        }
        false
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

#[derive(Default)]
struct HookHost {
    now: i64,
    frames: Vec<StatusServerMessage>,
    pushes: Vec<PushEvent>,
    claude_session_paths: IndexMap<String, String>,
    codex_threads: IndexMap<String, String>,
    local_refreshes: usize,
    claude_rests: IndexMap<String, bool>,
    claude_loop_holds: IndexMap<String, bool>,
}

impl StatusHubHost for HookHost {
    fn now_ms(&self) -> i64 {
        self.now
    }

    fn broadcast(&mut self, msg: StatusServerMessage) {
        self.frames.push(msg);
    }

    fn push_event(&mut self, event: PushEvent) {
        self.pushes.push(event);
    }

    fn claude_session_live_path(&self, pane_id: &str) -> Option<String> {
        self.claude_session_paths.get(pane_id).cloned()
    }

    fn codex_served_thread(&self, pane_id: &str) -> Option<String> {
        self.codex_threads.get(pane_id).cloned()
    }

    fn refresh_local_machines(&mut self) {
        self.local_refreshes += 1;
    }

    fn claude_rests_on(&self, pane_id: &str) -> bool {
        self.claude_rests.get(pane_id).copied().unwrap_or(false)
    }

    fn claude_loop_holds(&self, pane_id: &str) -> bool {
        self.claude_loop_holds
            .get(pane_id)
            .copied()
            .unwrap_or(false)
    }
}

fn pane_raw(pane_id: &str, agent: &str, status: AgentStatus) -> RawPane {
    RawPane::new(
        HerdrPane {
            pane_id: pane_id.to_owned(),
            workspace_id: "w1".to_owned(),
            tab_id: "w1:t1".to_owned(),
            focused: false,
            cwd: None,
            foreground_cwd: None,
            agent: Some(agent.to_owned()),
            agent_status: status,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
        Some(format!("term-{pane_id}")),
        Some(1),
    )
}

#[test]
fn copilot_badge_change_refreshes_machines_without_session_changed_and_drops_on_work() {
    let mut host = HookHost {
        now: 1_000,
        ..HookHost::default()
    };
    let copilot = MockCopilotActivity {
        next_tick_state: Some(("w1:p1".to_owned(), true)),
        ..MockCopilotActivity::default()
    };
    let mut hub = StatusHub::with_copilot(
        StatusHubConfig::default(),
        Box::new(|| Some("copilot-herdr".to_owned())),
        Box::new(|| false),
        copilot,
    );
    hub.set_live_herdr(Some("copilot-herdr".to_owned()));

    let raw = RawSnapshot {
        panes: vec![pane_raw("w1:p1", "copilot", AgentStatus::Idle)],
        agents: vec![],
        tabs: vec![],
    };
    let _ = hub.client_snapshot(&mut host, raw.clone());
    let before_sc = host
        .frames
        .iter()
        .filter(|m| matches!(m, StatusServerMessage::SessionChanged))
        .count();

    hub.copilot_activity_tick(&mut host, true);
    assert_eq!(host.local_refreshes, 1);
    let snap = hub.client_snapshot(&mut host, raw.clone());
    assert_eq!(snap.panes[0].copilot_processing, Some(true));
    let after_sc = host
        .frames
        .iter()
        .filter(|m| matches!(m, StatusServerMessage::SessionChanged))
        .count();
    assert_eq!(after_sc, before_sc);

    // Herdr reports new work -> cached Copilot sample is dropped.
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("copilot"),
        None,
        None,
    )
    .unwrap();
    let working_raw = RawSnapshot {
        panes: vec![pane_raw("w1:p1", "copilot", AgentStatus::Working)],
        agents: vec![],
        tabs: vec![],
    };
    let snap2 = hub.client_snapshot(&mut host, working_raw);
    assert_eq!(snap2.panes[0].pane.agent_status, AgentStatus::Working);
    assert_eq!(snap2.panes[0].copilot_processing, None);
}

#[test]
fn copilot_hook_turn_rests_early_holds_queue_and_resumes_on_turn_start() {
    let dir = tempdir().unwrap();
    let transcript = dir.path().join("copilot.jsonl");
    write(&transcript, "{\"type\":\"user\"}\n").unwrap();

    let mut host = HookHost {
        now: 5_000,
        ..HookHost::default()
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
        Some("copilot"),
        None,
        None,
    )
    .unwrap();
    hub.hook_turn(&mut host, "w1:p1", "copilot", TurnEvent::began(None));
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "copilot",
        TurnEvent::ended(None, false, Some(transcript.to_string_lossy().into_owned())),
    );
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));
    // Queue stays held while resting on hook alone.
    assert!(hub.queue_held(&host, "w1:p1", false));
    assert!(hub.queue_held(&host, "w1:p1", true));

    // Appending non-continuation JSONL advances offset without ending hook rest.
    {
        let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
        writeln!(f, "{{\"type\":\"meta\"}}").unwrap();
    }
    hub.hook_turn_went_on(&mut host);
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));

    // Appending `assistant.turn_start` ends the hook rest and returns to Working.
    {
        let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
        writeln!(f, "{{\"type\":\"assistant.turn_start\"}}").unwrap();
    }
    hub.hook_turn_went_on(&mut host);
    assert_eq!(
        hub.completions().current("w1:p1"),
        Some(AgentStatus::Working)
    );
    assert!(!hub.queue_held(&host, "w1:p1", true));
}

#[test]
fn claude_hook_stop_oversized_line_ends_rest_and_queued_prompts_order() {
    let dir = tempdir().unwrap();
    let transcript = dir.path().join("claude.jsonl");
    write(&transcript, "{\"type\":\"user\"}\n").unwrap();

    let mut host = HookHost {
        now: 10_000,
        ..HookHost::default()
    };
    host.claude_session_paths.insert(
        "w1:p1".to_owned(),
        transcript.to_string_lossy().into_owned(),
    );
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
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
        TurnEvent::began(Some("p2".to_owned())),
    );

    // Ending p1 leaves p2 open -> still working.
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "claude",
        TurnEvent::ended(Some("p1".to_owned()), false, None),
    );
    assert_eq!(
        hub.completions().current("w1:p1"),
        Some(AgentStatus::Working)
    );

    // Ending p2 leaves none open -> early rest (Done).
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "claude",
        TurnEvent::ended(Some("p2".to_owned()), false, None),
    );
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));

    // Single line > WENT_ON_READ bytes without newline triggers hook_rest_ends.
    {
        let mut f = OpenOptions::new().append(true).open(&transcript).unwrap();
        let big = vec![b'x'; WENT_ON_READ + 16];
        f.write_all(&big).unwrap();
    }
    hub.hook_turn_went_on(&mut host);
    assert_eq!(
        hub.completions().current("w1:p1"),
        Some(AgentStatus::Working)
    );
}

#[test]
fn codex_hook_failure_and_turn_end_reconciliation() {
    let mut host = HookHost {
        now: 20_000,
        ..HookHost::default()
    };
    host.codex_threads
        .insert("w1:p1".to_owned(), "thr-1".to_owned());
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Working,
        Some("codex"),
        None,
        None,
    )
    .unwrap();
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "codex",
        TurnEvent::began(Some("cp1".to_owned())),
    );
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "codex",
        TurnEvent::ended(Some("cp1".to_owned()), true, None),
    );
    assert_eq!(
        hub.display_status("w1:p1", &AgentStatus::Working),
        AgentStatus::Idle
    );
    assert!(
        host.pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Failed { pane_id, .. } if pane_id == "w1:p1"))
    );

    // Thread change clears Codex failure overlay.
    hub.on_codex_served_changed("w1:p1", Some("thr-2"));
    assert_eq!(
        hub.display_status("w1:p1", &AgentStatus::Working),
        AgentStatus::Working
    );

    // Codex rollout failure then answered recovery.
    hub.on_status(
        &mut host,
        "w1:p1",
        AgentStatus::Idle,
        Some("codex"),
        None,
        None,
    )
    .unwrap();
    hub.codex_ended(&mut host, "w1:p1", TurnEndOutcome::Failed);
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Idle));
    assert!(hub.tracked_failure("w1:p1"));

    hub.codex_ended(&mut host, "w1:p1", TurnEndOutcome::Answered);
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));
    assert!(!hub.tracked_failure("w1:p1"));
}

#[test]
fn claude_late_failed_and_answered_transitions() {
    let mut host = HookHost {
        now: 15_000,
        ..HookHost::default()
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

    hub.claude_late(&mut host, "w1:p1", Some(ClaudeTurnEnd::Failed));
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Idle));
    assert!(
        host.pushes
            .iter()
            .any(|p| matches!(p, PushEvent::Failed { pane_id, .. } if pane_id == "w1:p1"))
    );

    hub.claude_late(&mut host, "w1:p1", Some(ClaudeTurnEnd::Answered));
    assert_eq!(hub.completions().current("w1:p1"), Some(AgentStatus::Done));
}

#[test]
fn pruned_engines_are_excluded_while_retained_engines_are_supported() {
    for retained in [
        "agy", "claude", "codex", "copilot", "devin", "grok", "kimi", "muse", "omp", "opencode",
        "pi", "zcode", "gemini",
    ] {
        assert!(is_retained_engine(retained), "{retained} must be retained");
    }
    for pruned in [
        "omo",
        "gjc",
        "hermes",
        "kiro",
        "letta",
        "dsh-tui",
        "cmd",
        "droid",
        "qwen",
        "prime-agent",
    ] {
        assert!(!is_retained_engine(pruned), "{pruned} must be pruned");
    }

    // Pruned `cmd` and `omo` hook turns do nothing.
    let mut host = HookHost::default();
    let mut hub = StatusHub::new(
        StatusHubConfig::default(),
        Box::new(|| None),
        Box::new(|| false),
    );
    hub.hook_turn(&mut host, "w1:p1", "cmd", TurnEvent::began(None));
    hub.hook_turn(
        &mut host,
        "w1:p1",
        "omo",
        TurnEvent::ended(None, false, None),
    );
    assert!(host.frames.is_empty());
    assert!(host.pushes.is_empty());
}
