//! Port of `server/core/pending-identity-race.test.ts` (mid-flight identity shifts,
//! foreground process replacement/disappearance, PID reuse, and Pi session proof races).

mod common;

use common::{
    MockClient, MockHost, action_frame, fast_controller, make_pane, make_process_info, submit_frame,
};
use ovis_core_composer_input::ClientId;
use ovis_pending_leases::{
    AgentStatus, FIRST_MESSAGE_OWNER, FirstMessageRequester, PendingActionKind, PendingOwner,
    PendingState, PiTranscriptLookup,
};
use tempfile::TempDir;

fn make_pi_lookup(dir: &TempDir, name: &str, id: &str) -> PiTranscriptLookup {
    let path = dir.path().join(name);
    std::fs::write(
        &path,
        format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\"}}\n"),
    )
    .expect("write pi session file");
    PiTranscriptLookup::Existing {
        path: path.to_string_lossy().into_owned(),
        file_identity: Some(format!("dev:{id}")),
    }
}

fn setup_agent(
    agent: &str,
    status: &str,
    pid: u64,
) -> (MockHost, ovis_pending_leases::PendingController, ClientId) {
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", None);
    let cid = host.add_client(owner);
    let mut pane = make_pane("p", Some(agent), Some(status));
    if agent != "pi" {
        pane.agent_session = Some(ovis_pane_state::types::AgentSessionInfo {
            agent: agent.to_owned(),
            kind: "session".to_owned(),
            source: "test".to_owned(),
            value: "sess-1".to_owned(),
        });
    }
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(pid, agent)]),
    );
    host.process_starts.insert(pid as i64, 100);
    (host, fast_controller(), cid)
}

#[test]
fn codex_holds_when_foreground_process_changes_before_drain() {
    let (mut host, mut ctrl, cid) = setup_agent("codex", "working", 41001);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(41002, "codex")]),
    );
    host.process_starts.insert(41002, 200);

    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("pending_target_changed")
    );
}

#[test]
fn codex_holds_when_pid_reused_with_new_birth_time() {
    let (mut host, mut ctrl, cid) = setup_agent("codex", "working", 41001);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));

    host.process_starts.insert(41001, 999);
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("pending_target_changed")
    );
}

#[test]
fn codex_holds_when_session_changes_before_drain() {
    let (mut host, mut ctrl, cid) = setup_agent("codex", "working", 41001);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
        p.agent_session = Some(ovis_pane_state::types::AgentSessionInfo {
            agent: "codex".to_owned(),
            kind: "session".to_owned(),
            source: "test".to_owned(),
            value: "sess-2".to_owned(),
        });
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("pending_target_changed")
    );
}

#[test]
fn codex_marks_uncertain_when_foreground_changes_during_paste() {
    let (mut host, mut ctrl, cid) = setup_agent("codex", "working", 41001);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    host.on_send_text = Some(Box::new(|h, _pane_id, _text| {
        h.processes.insert(
            "p".to_owned(),
            make_process_info("p", 1000, vec![(41099, "codex")]),
        );
        h.process_starts.insert(41099, 555);
        Ok(())
    }));

    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 1);
    assert!(host.keys.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("submit_changed")
    );
}

#[test]
fn codex_marks_uncertain_when_foreground_disappears_during_paste() {
    let (mut host, mut ctrl, cid) = setup_agent("codex", "working", 41001);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    host.on_send_text = Some(Box::new(|h, _pane_id, _text| {
        if let Some(p) = h.panes.get_mut("p") {
            p.agent = None;
        }
        h.processes
            .insert("p".to_owned(), make_process_info("p", 1000, vec![]));
        Ok(())
    }));

    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 1);
    assert!(host.keys.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("submit_changed")
    );
}

#[test]
fn pi_delivers_when_session_proof_unchanged() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    let sess = make_pi_lookup(&tmp, "first.jsonl", "first");
    host.pi_transcripts.insert("p".to_owned(), Some(sess));

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "FOLLOWUP", "queue"));
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
}

#[test]
fn pi_holds_when_same_process_session_changes_before_drain() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    let first = make_pi_lookup(&tmp, "first.jsonl", "first");
    let second = make_pi_lookup(&tmp, "second.jsonl", "second");
    host.pi_transcripts.insert("p".to_owned(), Some(first));

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "FOLLOWUP", "queue"));

    host.pi_transcripts.insert("p".to_owned(), Some(second));
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("pending_target_changed")
    );
}

#[test]
fn pi_marks_uncertain_when_session_switches_during_paste() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    let first = make_pi_lookup(&tmp, "first.jsonl", "first");
    let second = make_pi_lookup(&tmp, "second.jsonl", "second");
    host.pi_transcripts.insert("p".to_owned(), Some(first));

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "FOLLOWUP", "queue"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    host.on_send_text = Some(Box::new(move |h, _pane_id, _text| {
        h.pi_transcripts
            .insert("p".to_owned(), Some(second.clone()));
        Ok(())
    }));

    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 1);
    assert!(host.keys.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("submit_changed")
    );
}

#[test]
fn pi_enqueue_with_unknown_session_holds_until_steer_pins_session() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    host.pi_transcripts.insert("p".to_owned(), None);

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "FOLLOWUP", "queue"));

    let first = make_pi_lookup(&tmp, "first.jsonl", "first");
    host.pi_transcripts.insert("p".to_owned(), Some(first));
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("input_not_ready")
    );

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &rows[0].id, PendingActionKind::Steer),
    );
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
}

#[test]
fn pi_workspace_first_message_without_session_proof_holds_and_can_be_discarded() {
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    host.pi_transcripts.insert("p".to_owned(), None);
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "FIRST",
            "pi",
            FirstMessageRequester::ConnectionId(&conn_id),
            Some(41001),
        )
        .expect("queue_first_message");

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("input_not_ready")
    );

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &msg.id, PendingActionKind::Discard),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(rep.ok);
    assert!(ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p").is_empty());
}

#[test]
fn pi_marks_uncertain_when_lease_lost_during_paste() {
    let tmp = TempDir::new().expect("tempdir");
    let (mut host, mut ctrl, cid) = setup_agent("pi", "working", 41001);
    let first = make_pi_lookup(&tmp, "first.jsonl", "first");
    host.pi_transcripts.insert("p".to_owned(), Some(first));

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "FOLLOWUP", "queue"));
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    host.on_send_text = Some(Box::new(|h, _pane_id, _text| {
        let mut f = h.default_facts.clone();
        f.member = false;
        h.set_all_sightings_facts(f);
        Ok(())
    }));

    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 1);
    assert!(host.keys.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("submit_changed")
    );
}
