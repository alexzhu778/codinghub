//! Port of `server/core/pending-agy-send-now.test.ts` (Send now on a working agy #4325).

mod common;

use common::{
    MockClient, MockHost, action_frame, fast_controller, make_pane, make_process_info, submit_frame,
};
use ovis_core_composer_input::ClientId;
use ovis_pending_leases::{
    AgentStatus, PendingActionKind, PendingOwner, PendingServerFrame, PendingState, RemovalOutcome,
};

const AGY_STOP_LINE: &str = "  ctrl+c stop · tab queue · enter send";
const AGY_IDLE_LINE: &str = "  > ";

fn setup_agy(
    status: &str,
    screen_lines: Vec<String>,
) -> (MockHost, ovis_pending_leases::PendingController, ClientId) {
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", None);
    let cid = host.add_client(owner);

    let pane = make_pane("p", Some("agy"), Some(status));
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(51001, "agy")]),
    );
    host.screens.insert("p".to_owned(), screen_lines.join("\n"));
    let ctrl = fast_controller();
    (host, ctrl, cid)
}

#[test]
fn queues_on_working_agy_and_steer_sends_immediately_when_input_ready() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));
    let rep = host.client(cid).submit_result(1).expect("submit-result");
    assert!(rep.ok);
    let pending = rep.pending.as_ref().expect("queued row");
    assert_eq!(pending.state, PendingState::Queued);
    assert!(host.writes.is_empty());

    host.on_send_keys = Some(Box::new(|h, _pane_id, keys| {
        let bar = "─".repeat(52);
        if keys.iter().any(|k| k == "Enter") {
            h.screens.insert(
                "p".to_owned(),
                format!("● Running\n▸ follow up (alt+m to send immediately)\n{bar}\n>\n{bar}\n"),
            );
        }
        if keys.iter().any(|k| k == "alt+m") {
            h.screens
                .insert("p".to_owned(), format!("● Running\n{bar}\n>\n{bar}\n"));
        }
        Ok(())
    }));
    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let act_rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(act_rep.ok, "expected ok steer, got {act_rep:?}");
    assert!(!host.writes.is_empty());
    assert!(host.has_enter_key());
    assert!(
        ctrl.pending
            .list(&PendingOwner::Client(cid), "p")
            .is_empty()
    );
}

#[test]
fn agy_working_automatic_drain_waits_until_idle() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "queued msg", "queue"));
    ctrl.drain_pending(&mut host, "p");
    assert!(host.writes.is_empty());
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);

    if let Some(p) = host.panes.get_mut("p") {
        p.agent_status = ovis_pane_state::types::AgentStatus::Idle;
    }
    ctrl.pending.status("p", AgentStatus::Idle);
    ctrl.drain_pending(&mut host, "p");
    assert!(!host.writes.is_empty());
    assert!(
        ctrl.pending
            .list(&PendingOwner::Client(cid), "p")
            .is_empty()
    );
}

#[test]
fn agy_steer_refuses_when_blocking_dialog_is_open() {
    let (mut host, mut ctrl, cid) = setup_agy("idle", vec![AGY_IDLE_LINE.to_owned()]);

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "hold"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    host.screens.insert(
        "p".to_owned(),
        "sudo command requires authentication\nPassword: ".to_owned(),
    );

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let act_rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(!act_rep.ok);
    assert_eq!(act_rep.code.as_deref(), Some("agent_blocked"));
    assert!(host.writes.is_empty());
}

#[test]
fn agy_immediate_submit_delegates_directly_when_no_queue_ahead() {
    let (mut host, mut ctrl, cid) = setup_agy("working", vec![AGY_IDLE_LINE.to_owned()]);
    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(10, "p", "send right now", "immediate"),
    );
    let rep = host.client(cid).submit_result(10).expect("submit-result");
    assert!(rep.ok);
    assert!(rep.pending.is_none());
    assert_eq!(host.immediate_calls.len(), 1);
    assert_eq!(host.immediate_calls[0].2, "send right now");
}

#[test]
fn agy_discard_removes_held_message_without_writing() {
    let (mut host, mut ctrl, cid) = setup_agy("working", vec![AGY_IDLE_LINE.to_owned()]);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "drop me", "hold"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Discard),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(rep.ok);
    assert!(host.writes.is_empty());
    assert!(
        ctrl.pending
            .list(&PendingOwner::Client(cid), "p")
            .is_empty()
    );
}

#[test]
fn agy_steer_after_pane_target_changed_holds_with_target_changed() {
    let (mut host, mut ctrl, cid) = setup_agy("working", vec![AGY_IDLE_LINE.to_owned()]);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "hold"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    if let Some(p) = host.panes.get_mut("p") {
        p.agent = Some("codex".to_owned());
    }
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(99999, "codex")]),
    );

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(!rep.ok);
    assert_eq!(rep.code.as_deref(), Some("pending_target_changed"));
    assert!(host.writes.is_empty());
}

#[test]
fn agy_steer_refuses_when_lease_lost_before_action() {
    let (mut host, mut ctrl, cid) = setup_agy("working", vec![AGY_IDLE_LINE.to_owned()]);
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "hold"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    host.default_facts.attached = false;
    host.default_facts.ready = false;

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(!rep.ok);
    assert_eq!(rep.code.as_deref(), Some("input_not_ready"));
    assert!(host.writes.is_empty());
}

#[test]
fn agy_send_now_without_queued_row_settles_uncertain() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("queued row");
    assert_eq!(pending.state, PendingState::Queued);

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert!(!rep.ok);
    assert_eq!(rep.code.as_deref(), Some("agy_send_now_queued"));

    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(
        rows[0].error.as_ref().map(|e| e.code.as_str()),
        Some("agy_send_now_queued")
    );
    assert!(rows[0].sending_at.is_some());
}

#[test]
fn reconcile_agy_deliveries_ignores_messages_older_than_sending_at() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("queued row");
    let sent_ms = host.now_ms;

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(2, "p", &pending.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(2).expect("pending-result");
    assert_eq!(rep.code.as_deref(), Some("agy_send_now_queued"));

    let removed = ctrl.reconcile_agy_deliveries(
        "p",
        &[(
            "turn-old".to_owned(),
            "follow up".to_owned(),
            Some(sent_ms.saturating_sub(10_000)),
        )],
        &mut host,
    );
    assert_eq!(removed, 0);
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Uncertain);
    assert_eq!(rows[0].id, pending.id);
}

#[test]
fn reconcile_agy_deliveries_consumes_matching_uncertain_row_and_keeps_others() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "follow up", "queue"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("queued row");
    ctrl.handle_submit(&mut host, cid, &submit_frame(2, "p", "other held", "hold"));
    let held = host
        .client(cid)
        .submit_result(2)
        .and_then(|r| r.pending)
        .expect("held row");
    ctrl.handle_submit(&mut host, cid, &submit_frame(3, "p", "other queued", "queue"));
    let queued = host
        .client(cid)
        .submit_result(3)
        .and_then(|r| r.pending)
        .expect("queued row 2");
    let sent_ms = host.now_ms;

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(10, "p", &pending.id, PendingActionKind::Steer),
    );
    let rep = host.client(cid).pending_result(10).expect("pending-result");
    assert_eq!(rep.code.as_deref(), Some("agy_send_now_queued"));

    let removed = ctrl.reconcile_agy_deliveries(
        "p",
        &[(
            "turn-1".to_owned(),
            "  follow   up ".to_owned(),
            Some(sent_ms + 1_000),
        )],
        &mut host,
    );
    assert_eq!(removed, 1);

    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert!(rows.iter().all(|row| row.id != pending.id));
    let held_row = rows.iter().find(|row| row.id == held.id).expect("held row kept");
    assert_eq!(held_row.state, PendingState::Held);
    let queued_row = rows
        .iter()
        .find(|row| row.id == queued.id)
        .expect("queued row kept");
    assert_eq!(queued_row.state, PendingState::Queued);
    assert_eq!(rows.len(), 2);

    let consumed = host.client(cid).frames.iter().any(|frame| {
        matches!(
            frame,
            PendingServerFrame::PendingMessages { removed: Some(list), .. }
                if list
                    .iter()
                    .any(|r| r.id == pending.id && r.outcome == RemovalOutcome::Consumed)
        )
    });
    assert!(consumed, "expected Consumed removal frame for the reconciled row");
}

#[test]
fn reconcile_agy_deliveries_consumes_each_turn_id_at_most_once() {
    let (mut host, mut ctrl, cid) = setup_agy(
        "working",
        vec![AGY_IDLE_LINE.to_owned(), AGY_STOP_LINE.to_owned()],
    );
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "continue", "queue"));
    let first = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("queued row 1");
    ctrl.handle_submit(&mut host, cid, &submit_frame(2, "p", "continue", "queue"));
    let second = host
        .client(cid)
        .submit_result(2)
        .and_then(|r| r.pending)
        .expect("queued row 2");

    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(10, "p", &first.id, PendingActionKind::Steer),
    );
    assert_eq!(
        host.client(cid)
            .pending_result(10)
            .and_then(|r| r.code),
        Some("agy_send_now_queued".to_owned())
    );
    ctrl.handle_pending_action(
        &mut host,
        cid,
        &action_frame(11, "p", &second.id, PendingActionKind::Steer),
    );
    assert_eq!(
        host.client(cid)
            .pending_result(11)
            .and_then(|r| r.code),
        Some("agy_send_now_queued".to_owned())
    );
    let sent_ms = host.now_ms;
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.state == PendingState::Uncertain));
    assert!(rows
        .iter()
        .all(|row| row.error.as_ref().map(|e| e.code.as_str()) == Some("agy_send_now_queued")));

    let snapshot_one = vec![(
        "turn_id_1".to_owned(),
        "continue".to_owned(),
        Some(sent_ms + 1_000),
    )];
    let removed = ctrl.reconcile_agy_deliveries("p", &snapshot_one, &mut host);
    assert_eq!(removed, 1, "first turn_id consumes exactly one row");

    let removed = ctrl.reconcile_agy_deliveries("p", &snapshot_one, &mut host);
    assert_eq!(removed, 0, "repeated snapshot must not consume a second row");
    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Uncertain);

    let snapshot_two = vec![
        (
            "turn_id_1".to_owned(),
            "continue".to_owned(),
            Some(sent_ms + 1_000),
        ),
        (
            "turn_id_2".to_owned(),
            "continue".to_owned(),
            Some(sent_ms + 2_000),
        ),
    ];
    let removed = ctrl.reconcile_agy_deliveries("p", &snapshot_two, &mut host);
    assert_eq!(removed, 1, "second turn_id consumes the remaining row");
    assert!(
        ctrl.pending
            .list(&PendingOwner::Client(cid), "p")
            .is_empty(),
        "pending queue must be empty after both turns are consumed"
    );
}
