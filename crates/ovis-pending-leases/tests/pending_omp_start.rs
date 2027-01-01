//! Port of `server/core/pending-omp-start.test.ts` (OMP startup wait, report arrival,
//! typing while waiting, Send now / Discard during wait, pane ended, deadlines, duplicate frames).

mod common;

use common::{
    MockClient, MockHost, action_frame, fast_controller, make_pane, make_process_info, submit_frame,
};
use ovis_core_composer_input::ClientId;
use ovis_herdr_client::HerdrError;
use ovis_pending_leases::{
    AgentStatus, FIRST_MESSAGE_OWNER, Fault, FirstMessageRequester, PendingActionKind,
    PendingOwner, PendingState,
};

const OMP_PID: u64 = 41001;

fn report_omp(host: &mut MockHost) {
    host.omp_starting_deadlines.insert("p".to_owned(), None);
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_session = Some(ovis_pane_state::types::AgentSessionInfo {
            agent: "omp".to_owned(),
            kind: "session".to_owned(),
            source: "herdr:omp".to_owned(),
            value: "omp-sess-1".to_owned(),
        });
    }
}

fn queue_and_rest(
    host: &mut MockHost,
    ctrl: &mut ovis_pending_leases::PendingController,
    cid: ClientId,
    text: &str,
) -> ovis_pending_leases::PendingMessage {
    let conn_id = host.client(cid).connection_id.clone().unwrap();
    let msg = ctrl
        .queue_first_message(
            host,
            "p",
            text,
            "omp",
            FirstMessageRequester::ConnectionId(&conn_id),
            Some(OMP_PID as i64),
        )
        .expect("queue_first_message");
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(host, "p");
    msg
}

fn setup_omp(reported: bool) -> (MockHost, ovis_pending_leases::PendingController, ClientId) {
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", None);
    let cid = host.add_client(owner);

    let pane = make_pane("p", Some("omp"), Some("idle"));
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(OMP_PID, "omp")]),
    );
    host.process_starts.insert(OMP_PID as i64, 100);
    if reported {
        report_omp(&mut host);
    } else {
        let until = host.now_ms + 30_000;
        host.omp_starting_deadlines
            .insert("p".to_owned(), Some(until));
    }
    (host, fast_controller(), cid)
}

#[test]
fn omp_first_message_waits_for_report_then_delivers_on_poll() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    assert_eq!(msg.state, PendingState::Queued);
    assert!(host.writes.is_empty());
    assert!(ctrl.pending.waiting("p"));

    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert!(host.writes.is_empty());
    assert!(ctrl.pending.waiting("p"));

    // Report arrives
    report_omp(&mut host);
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
    assert!(!ctrl.waits.has_omp_wait("p"));
    assert!(ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p").is_empty());
}

#[test]
fn omp_first_message_delivers_immediately_when_already_reported() {
    let (mut host, mut ctrl, cid) = setup_omp(true);
    let _msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
    assert!(!ctrl.waits.has_omp_wait("p"));
}

#[test]
fn omp_holds_first_message_when_omp_quits_while_starting() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");
    assert!(ctrl.pending.waiting("p"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent = None;
    }
    host.processes
        .insert("p".to_owned(), make_process_info("p", 1000, vec![]));
    host.omp_starting_deadlines.insert("p".to_owned(), None);

    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("first_message_launch_ended")
    );
}

#[test]
fn omp_holds_waiting_first_message_when_user_types_into_terminal() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");
    assert!(ctrl.pending.waiting("p"));

    host.advance(50);
    let ts = host.now_ms;
    host.last_typed.insert("p".to_owned(), ts);
    *host.typed_counts.entry("p".to_owned()).or_default() += 1;
    let _ = ctrl.step_omp_wait(&mut host, "p");

    let rows = ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("typed_while_waiting")
    );

    report_omp(&mut host);
    let _ = ctrl.step_omp_wait(&mut host, "p");
    ctrl.drain_pending(&mut host, "p");
    assert!(host.writes.is_empty());
}

#[test]
fn omp_manual_steer_sends_held_message_even_after_terminal_typed() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    host.advance(50);
    host.last_typed.insert("p".to_owned(), host.now_ms);
    *host.typed_counts.entry("p".to_owned()).or_default() += 1;
    let _ = ctrl.step_omp_wait(&mut host, "p");

    report_omp(&mut host);
    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(9, "p", &msg.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(9).expect("pending-result");
    assert!(rep.ok);
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
}

#[test]
fn omp_discard_takes_first_message_waiting_for_omp() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");
    assert!(ctrl.pending.waiting("p"));

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(9, "p", &msg.id, PendingActionKind::Discard),
    );
    let rep = host.client(cid).pending_result(9).expect("pending-result");
    assert!(rep.ok);
    assert!(host.writes.is_empty());
    assert!(ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p").is_empty());
}

#[test]
fn omp_takes_first_message_with_pane_when_pane_ends_during_wait() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _msg = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    ctrl.hold_pending_pane(
        &mut host,
        "p",
        Fault::new(ovis_pending_leases::PANE_GONE, "Pane ended"),
    );
    assert!(ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p").is_empty());
    assert!(!ctrl.pending.holds("p"));
    assert!(!ctrl.waits.has_omp_wait("p"));
}

#[test]
fn omp_queues_immediate_chat_submit_behind_waiting_first_message_in_order() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _first = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(5, "p", "second words", "immediate"),
    );
    let rep = host.client(cid).submit_result(5).expect("submit-result");
    assert!(rep.ok);
    assert_eq!(
        rep.pending.as_ref().map(|p| p.state),
        Some(PendingState::Queued)
    );
    assert!(host.immediate_calls.is_empty());

    report_omp(&mut host);
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert_eq!(host.writes.len(), 1);
    assert!(host.writes[0].1.contains("first words"));

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Working;
    }
    ctrl.pending.status("p", AgentStatus::Working);
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert_eq!(host.writes.len(), 2);
    assert!(host.writes[1].1.contains("second words"));
}

#[test]
fn omp_sends_immediate_directly_when_nothing_waiting() {
    let (mut host, mut ctrl, cid) = setup_omp(true);
    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(5, "p", "second words", "immediate"),
    );
    let rep = host.client(cid).submit_result(5).expect("submit-result");
    assert!(rep.ok);
    assert!(rep.pending.is_none());
    assert_eq!(host.immediate_calls.len(), 1);
}

#[test]
fn omp_delivers_after_30s_start_wait_timeout() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _first = queue_and_rest(&mut host, &mut ctrl, cid, "first words");
    assert!(ctrl.pending.waiting("p"));

    host.advance(30_001);
    report_omp(&mut host);
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
}

#[test]
fn omp_continues_waiting_when_herdr_temporarily_unavailable_then_delivers() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _first = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    host.fail_processes = Some(HerdrError::new("herdr_unavailable", "herdr did not answer"));
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert!(host.writes.is_empty());
    assert!(ctrl.pending.waiting("p"));

    host.fail_processes = None;
    report_omp(&mut host);
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());
}

#[test]
fn omp_ends_wait_when_pane_not_found() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _first = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    host.panes.remove("p");
    host.processes.remove("p");
    let _ = ctrl.step_omp_wait(&mut host, "p");
    assert!(!ctrl.waits.has_omp_wait("p"));
    assert!(host.writes.is_empty());
}

#[test]
fn omp_duplicate_immediate_frame_queued_behind_omp_does_not_retype_after_discard() {
    let (mut host, mut ctrl, cid) = setup_omp(false);
    let _first = queue_and_rest(&mut host, &mut ctrl, cid, "first words");

    let frame = submit_frame(5, "p", "second words", "immediate");
    ctrl.handle_submit(&mut host, cid, &frame);
    let queued_id = host
        .client(cid)
        .submit_result(5)
        .and_then(|r| r.pending)
        .expect("queued")
        .id;

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(6, "p", &queued_id, PendingActionKind::Discard),
    );
    assert!(host.client(cid).pending_result(6).expect("res").ok);

    ctrl.handle_submit(&mut host, cid, &frame);
    assert!(host.client(cid).submit_result(5).expect("replay").ok);
    assert!(
        ctrl.pending
            .list(&PendingOwner::Client(cid), "p")
            .is_empty()
    );
}

#[test]
fn omp_keeps_connection_message_held_when_pane_ends_while_queued() {
    let (mut host, mut ctrl, cid) = setup_omp(true);
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Working;
    }
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "my msg", "queue"));
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    ctrl.hold_pending_pane(
        &mut host,
        "p",
        Fault::new(ovis_pending_leases::PANE_GONE, "Pane ended"),
    );
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
    assert!(ctrl.pending.holds("p"));
}
