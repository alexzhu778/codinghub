//! Port of `server/core/pending-left-lease.test.ts` (left/disconnected clients, observe mode,
//! lease revocation, and early pane-ended races for first messages and queued messages).

mod common;

use common::{MockClient, MockHost, fast_controller, make_pane, make_process_info, submit_frame};
use ovis_core_composer_input::ClientId;
use ovis_pending_leases::{
    AgentStatus, FIRST_MESSAGE_OWNER, Fault, FirstMessageRequester, PendingOwner,
    PendingServerFrame, PendingState,
};

fn setup_basic(
    agent: &str,
    status: &str,
) -> (MockHost, ovis_pending_leases::PendingController, ClientId) {
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", None);
    let cid = host.add_client(owner);
    let pane = make_pane("p", Some(agent), Some(status));
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(41001, agent)]),
    );
    (host, fast_controller(), cid)
}

#[test]
fn holds_queued_message_when_sender_leaves_pane_during_automatic_send() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "working");

    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(1, "p", "queued text", "queue"),
    );
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    // Owner leaves the pane (hold_pending revokes authority)
    ctrl.hold_pending(&mut host, cid, Some("p"));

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
        Some("pending_lease_lost")
    );
}

#[test]
fn holds_first_message_when_page_switched_to_observe_and_back_before_pane_created() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    ctrl.hold_pending(&mut host, cid, None);

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "hello world",
            "codex",
            FirstMessageRequester::Ask(ask_id),
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    assert!(host.writes.is_empty());
}

#[test]
fn lists_first_message_that_nobody_will_type_as_held_from_first_listing() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    host.default_facts.ready = false;
    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "unattended first",
            "codex",
            FirstMessageRequester::None,
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    let states: Vec<PendingState> = host
        .client(cid)
        .frames
        .iter()
        .filter_map(|f| match f {
            PendingServerFrame::PendingMessages { messages, .. } => {
                messages.iter().find(|m| m.id == msg.id).map(|m| m.state)
            }
            _ => None,
        })
        .collect();
    assert!(!states.contains(&PendingState::Queued));
    assert!(states.contains(&PendingState::Held));
}

#[test]
fn holds_first_message_when_page_revoked_before_queue_first_message() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    host.client_mut(cid).revoked = true;
    ctrl.hold_pending(&mut host, cid, None);

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "first after revoke",
            "codex",
            FirstMessageRequester::Ask(ask_id),
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    assert!(host.writes.is_empty());
}

#[test]
fn holds_first_message_when_page_detached_from_pane_before_queue_first_message() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    ctrl.hold_pending(&mut host, cid, Some("p"));
    host.client_mut(cid).detach("p");

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "first after detach",
            "codex",
            FirstMessageRequester::Ask(ask_id),
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    assert!(host.writes.is_empty());
}

#[test]
fn lists_no_first_message_for_pane_that_ended_while_agent_was_launched() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    ctrl.ask_first_message_at(ask_id, "p");
    ctrl.hold_pending_pane(
        &mut host,
        "p",
        Fault::new(ovis_pending_leases::PANE_GONE, "Pane ended"),
    );

    let res = ctrl.queue_first_message(
        &mut host,
        "p",
        "too late",
        "codex",
        FirstMessageRequester::Ask(ask_id),
        Some(41001),
    );

    assert!(res.is_err());
    assert!(ctrl.pending.list(&FIRST_MESSAGE_OWNER, "p").is_empty());
    assert!(host.writes.is_empty());
}

#[test]
fn holds_first_message_when_page_becomes_read_only_before_queue_first_message() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    host.client_mut(cid).read_only = true;
    ctrl.hold_pending(&mut host, cid, None);

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "read-only first",
            "codex",
            FirstMessageRequester::Ask(ask_id),
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    assert!(host.writes.is_empty());
}

#[test]
fn holds_first_message_when_requester_closed_connection_before_launch() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "idle");
    let conn_id = host.client(cid).connection_id.clone().unwrap();

    let ask_id = ctrl.ask_first_message(&host, Some(&conn_id));
    ctrl.close_connection(&mut host, cid);
    host.client_mut(cid).closing = true;

    let msg = ctrl
        .queue_first_message(
            &mut host,
            "p",
            "closed requester",
            "codex",
            FirstMessageRequester::Ask(ask_id),
            Some(41001),
        )
        .expect("queue_first_message");

    assert_eq!(msg.state, PendingState::Held);
    assert!(host.writes.is_empty());
}

#[test]
fn holds_pending_messages_when_pane_is_held_by_another_client_or_control() {
    let (mut host, mut ctrl, cid) = setup_basic("codex", "working");
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "queued", "queue"));
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    host.held_panes.insert("p".to_owned());
    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");

    assert!(host.writes.is_empty());
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);
}
