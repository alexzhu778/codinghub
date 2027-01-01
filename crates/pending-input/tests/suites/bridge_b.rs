use pending_input::{
    AgentStatus, Fault, PendingIdentity, PendingState, RemovalOutcome, Removed, UncertainMode,
};

use super::Fixture;

#[test]
fn lets_automatic_delivery_and_clicking_claim_the_same_id_only_once() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&item, true));
    assert!(!f.queue.claim(&item, false));
    f.queue.committing(&item, false, false, None);
    f.queue
        .settle(&item, None, UncertainMode::None, false, None);
    assert!(!f.queue.claim(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Sent)
    );
    assert_eq!(
        f.queue.outcome(&"b".to_owned(), "p1", &item.message.id),
        None
    );
}

#[test]
fn never_offers_a_held_message_to_automatic_delivery_only_to_an_explicit_send() {
    let mut f = Fixture::new();
    let held = f
        .queue
        .enqueue(
            "a".to_owned(),
            "p1",
            1,
            "later",
            "lease".to_owned(),
            PendingIdentity::new(Some("claude".to_owned()), "t1", None),
            true,
            false,
            None,
        )
        .expect("enqueue held");
    let queued = f.enqueue(2);
    assert_eq!(held.message.state, PendingState::Held);
    f.queue.status("p1", AgentStatus::Idle);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(queued.message.id.as_str())
    );
    assert!(!f.queue.claim(&held, true));
    assert!(f.queue.claim(&held, false));
}

#[test]
fn does_not_flush_a_second_message_from_a_lagging_ready_snapshot() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.claim(&first, true));
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Done);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn waits_for_the_current_work_to_finish_after_an_explicit_steer() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    assert!(f.queue.claim(&first, false));
    f.queue.committing(&first, true, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

fn run_interruption_ready_state(settle_before_idle: bool) {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.claim(&first, false);
    f.queue.committing(&first, true, true, None);
    if settle_before_idle {
        f.queue
            .settle(&first, None, UncertainMode::None, false, None);
    }
    f.queue.status("p1", AgentStatus::Idle);
    if !settle_before_idle {
        f.queue
            .settle(&first, None, UncertainMode::None, false, None);
    }
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Working);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn keeps_the_interruptions_ready_state_from_draining_the_queue_settled() {
    run_interruption_ready_state(true);
}

#[test]
fn keeps_the_interruptions_ready_state_from_draining_the_queue_in_flight() {
    run_interruption_ready_state(false);
}

#[test]
fn holds_remaining_input_when_an_interruption_never_exposes_its_ready_transition() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.claim(&first, false);
    f.queue.committing(&first, true, true, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Working);
    f.advance(101);
    assert_eq!(f.live(&second).state, PendingState::Held);
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
}

#[test]
fn holds_remaining_input_when_the_interrupted_turn_stops_but_its_replacement_never_starts() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.claim(&first, false);
    f.queue.committing(&first, true, true, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Idle);
    f.advance(101);
    let live = f.live(&second);
    assert_eq!(live.state, PendingState::Held);
    assert_eq!(
        live.error.as_ref().map(|e| e.code.as_str()),
        Some("pending_turn_unconfirmed")
    );
}

#[test]
fn retains_a_restarted_turns_completion_observed_before_the_send_settles() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.claim(&first, false);
    f.queue.committing(&first, true, true, None);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn holds_the_remaining_queue_when_no_new_turn_was_confirmed_before_its_deadline() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.advance(101);
    assert_eq!(f.live(&second).state, PendingState::Held);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.next("p1").is_none());
    assert!(f.queue.claim(&second, false));
}

#[test]
fn does_not_apply_the_start_deadline_to_a_confirmed_long_running_turn() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.advance(1_000);
    assert_eq!(f.live(&second).state, PendingState::Queued);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn holds_the_rest_when_the_agent_leaves_its_started_turn_and_herdr_reads_the_pane_unknown_until_the_start_deadline_4144(
) {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Unknown);
    f.advance(101);
    let live = f.live(&second);
    assert_eq!(live.state, PendingState::Held);
    assert_eq!(
        live.error.as_ref().map(|e| e.code.as_str()),
        Some("pending_turn_unconfirmed")
    );
}

#[test]
fn keeps_waiting_for_the_turns_end_when_the_agent_is_read_at_work_again_after_an_unknown_control_4144(
) {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Unknown);
    f.queue.status("p1", AgentStatus::Working);
    f.advance(1_000);
    assert_eq!(f.live(&second).state, PendingState::Queued);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn holds_before_dispatch_on_lease_loss_without_rearming_on_subsequent_status_events() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), Some("p1"), None);
    assert_eq!(f.live(&item).state, PendingState::Held);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.next("p1").is_none());
}

#[test]
fn marks_loss_during_input_uncertain_and_never_retries_an_ambiguous_commit() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.claim(&first, false);
    f.queue.close("a".to_owned());
    assert_eq!(f.live(&first).state, PendingState::Uncertain);
    assert_eq!(f.live(&second).state, PendingState::Held);
    f.queue.settle(
        &first,
        Some(Fault::new("submit_changed", "check terminal")),
        UncertainMode::Uncertain,
        false,
        None,
    );
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
    assert!(!f.queue.claim(&first, false));
}

#[test]
fn discards_without_sending_and_replays_only_the_explicit_removal_outcome() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    assert!(f.queue.discard(&item, false));
    assert!(!f.queue.discard(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Discarded)
    );
    assert_eq!(
        f.receipts.borrow().last().and_then(|r| r.removed.clone()),
        Some(vec![Removed {
            id: item.message.id.clone(),
            outcome: RemovalOutcome::Discarded,
            turn_id: None,
            receipt: None,
        }])
    );
}

#[test]
fn never_drains_blocked_or_unknown_states() {
    let mut f = Fixture::new();
    let _ = f.enqueue(1);
    f.queue.status("p1", AgentStatus::Blocked);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Unknown);
    assert!(f.queue.next("p1").is_none());
}

#[test]
fn keeps_an_earlier_sends_unconfirmed_turn_when_a_later_explicit_send_is_refused_before_its_key() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    let third = f.enqueue(3);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&first, true));
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert!(f.queue.claim(&second, false));
    f.queue.settle(
        &second,
        Some(Fault::new("pending_lease_lost", "lost")),
        UncertainMode::None,
        false,
        None,
    );
    assert_eq!(f.live(&second).state, PendingState::Held);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(third.message.id.as_str())
    );
}

#[test]
fn counts_the_earlier_turns_cycle_seen_while_a_later_explicit_send_was_being_checked() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    let third = f.enqueue(3);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&first, true));
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert!(f.queue.claim(&second, false));
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert!(f.queue.next("p1").is_none());
    f.queue.settle(
        &second,
        Some(Fault::new("agent_blocked", "menu")),
        UncertainMode::None,
        false,
        None,
    );
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(third.message.id.as_str())
    );
}

#[test]
fn still_holds_the_rest_when_the_earlier_turn_never_starts_whatever_a_refused_explicit_send_did() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    let third = f.enqueue(3);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&first, true));
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert!(f.queue.claim(&second, false));
    f.queue.settle(
        &second,
        Some(Fault::new("pending_lease_lost", "lost")),
        UncertainMode::None,
        false,
        None,
    );
    f.advance(100);
    let live = f.live(&third);
    assert_eq!(live.state, PendingState::Held);
    assert_eq!(
        live.error.as_ref().map(|e| e.code.as_str()),
        Some("pending_turn_unconfirmed")
    );
}

#[test]
fn keeps_a_completion_the_collector_reported_while_a_snapshot_that_still_said_working_was_being_read(
) {
    let mut f = Fixture::new();
    f.queue.status("p1", AgentStatus::Working);
    let mark = f.queue.mark("p1");
    f.queue.status("p1", AgentStatus::Done);
    f.queue.observe("p1", AgentStatus::Working, mark);
    let item = f.enqueue(1);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(item.message.id.as_str())
    );
}

#[test]
fn takes_a_snapshots_status_when_no_event_came_since_also_as_the_first_word_on_a_pane() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let mark = f.queue.mark("p1");
    f.queue.observe("p1", AgentStatus::Idle, mark);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(item.message.id.as_str())
    );
    let mark = f.queue.mark("p1");
    f.queue.observe("p1", AgentStatus::Working, mark);
    assert!(f.queue.next("p1").is_none());
}

#[test]
fn knows_a_pane_where_a_message_still_waits_its_turn() {
    let mut f = Fixture::new();
    let _ = f.enqueue(1);
    assert!(f.queue.waiting("p1"));
    assert!(!f.queue.waiting("p2"));
    f.queue.hold(&"a".to_owned(), None, None);
    assert!(!f.queue.waiting("p1"));
}

#[test]
fn forgets_an_ended_panes_status_and_its_turn_gate() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&first, true));
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.forget("p1");
    let second = f.enqueue(2);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Idle);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn ignores_another_turns_pre_key_cycle_and_waits_for_the_committed_messages_own_cycle() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    f.queue.committing(&first, false, false, None);
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Done);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}
