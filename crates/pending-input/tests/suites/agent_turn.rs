use pending_input::{AgentStatus, PendingRecord, PendingState, TurnWait, UncertainMode};

use super::Fixture;

fn taken() -> (Fixture, PendingRecord<String, String>, TurnWait) {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let second = f.enqueue(2);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    let wait = f.queue.await_turn("p1");
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    (f, second, wait)
}

fn running() -> (Fixture, PendingRecord<String, String>, TurnWait) {
    let mut f = Fixture::new();
    f.queue.status("p1", AgentStatus::Idle);
    let wait = f.queue.await_turn("p1");
    let second = f.enqueue(2);
    (f, second, wait)
}

#[test]
fn gives_out_the_next_message_when_that_end_is_told_and_not_on_the_statuses_or_the_start_timeout_before_it(
) {
    let (mut f, second, wait) = taken();
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Idle);
    f.advance(1_000);
    assert!(f.queue.next("p1").is_none());
    assert_eq!(f.live(&second).state, PendingState::Queued);
    f.queue.turn_over("p1", wait, true);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn ends_the_enters_wait_with_it_whatever_statuses_its_turn_showed() {
    let (mut f, second, wait) = taken();
    f.queue.turn_over("p1", wait, true);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
    f.advance(1_000);
    assert_eq!(f.live(&second).state, PendingState::Queued);
}

fn run_goes_by_statuses_case(
    begun: fn() -> (Fixture, PendingRecord<String, String>, TurnWait),
    statuses: &[AgentStatus],
    after: PendingState,
    offered: bool,
) {
    let (mut f, second, wait) = begun();
    for status in statuses {
        f.queue.status("p1", status.clone());
    }
    f.advance(1_000);
    f.queue.turn_over("p1", wait, false);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()) == Some(second.message.id.as_str()),
        offered
    );
    f.advance(99);
    assert_eq!(f.live(&second).state, PendingState::Queued);
    f.advance(1);
    assert_eq!(f.live(&second).state, after);
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_taken_its_start_and_end_seen() {
    run_goes_by_statuses_case(
        taken,
        &[AgentStatus::Working, AgentStatus::Idle],
        PendingState::Queued,
        true,
    );
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_taken_its_start_seen() {
    run_goes_by_statuses_case(taken, &[AgentStatus::Working], PendingState::Queued, false);
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_taken_nothing_seen() {
    run_goes_by_statuses_case(taken, &[], PendingState::Held, false);
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_running_its_start_and_end_seen() {
    run_goes_by_statuses_case(
        running,
        &[AgentStatus::Working, AgentStatus::Idle],
        PendingState::Queued,
        true,
    );
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_running_its_start_seen() {
    run_goes_by_statuses_case(
        running,
        &[AgentStatus::Working],
        PendingState::Queued,
        false,
    );
}

#[test]
fn goes_by_the_statuses_again_once_the_end_can_no_longer_be_told_running_nothing_seen() {
    run_goes_by_statuses_case(running, &[], PendingState::Held, false);
}

#[test]
fn has_a_message_sent_to_the_queue_wait_behind_it_also_once_statuses_have_passed_for_that_turn() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.claim(&first, true);
    f.queue.committing(&first, false, false, None);
    let wait = f.queue.await_turn("p1");
    f.queue
        .settle(&first, None, UncertainMode::None, false, None);
    f.queue.status("p1", AgentStatus::Working);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.waiting("p1"));
    f.queue.turn_over("p1", wait, true);
    assert!(!f.queue.waiting("p1"));
}

#[test]
fn counts_a_reading_at_work_taken_before_the_wait_began_once_the_end_can_no_longer_be_told() {
    let mut f = Fixture::new();
    f.queue.status("p1", AgentStatus::Working);
    let wait = f.queue.await_turn("p1");
    let second = f.enqueue(2);
    f.queue.turn_over("p1", wait, false);
    f.queue.status("p1", AgentStatus::Idle);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
    f.advance(1_000);
    assert_eq!(f.live(&second).state, PendingState::Queued);
}

#[test]
fn waits_behind_a_turn_the_queue_did_not_start_and_takes_no_end_told_for_a_wait_a_later_one_replaced(
) {
    let (mut f, second, wait) = running();
    let later = f.queue.await_turn("p1");
    f.queue.turn_over("p1", wait, true);
    assert!(f.queue.next("p1").is_none());
    f.queue.turn_over("p1", later, true);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}

#[test]
fn leaves_a_later_enters_wait_alone_when_the_earlier_turns_end_is_told() {
    let (mut f, second, wait) = taken();
    f.queue.status("p1", AgentStatus::Working);
    assert!(f.queue.claim(&second, false));
    f.queue.committing(&second, true, false, None);
    f.queue
        .settle(&second, None, UncertainMode::None, false, None);
    let third = f.enqueue(3);
    f.queue.turn_over("p1", wait, true);
    f.advance(100);
    assert!(f.queue.next("p1").is_none());
    f.queue.status("p1", AgentStatus::Idle);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(third.message.id.as_str())
    );
}

#[test]
fn judges_a_send_nows_start_timeout_only_once_that_turns_wait_is_over_and_holds_what_was_queued_behind_it_since(
) {
    let (mut f, second, wait) = running();
    assert!(f.queue.claim(&second, false));
    f.queue.committing(&second, false, false, None);
    f.queue
        .settle(&second, None, UncertainMode::None, false, None);
    f.advance(1_000);
    let third = f.enqueue(3);
    f.queue.turn_over("p1", wait, true);
    assert!(f.queue.next("p1").is_none());
    f.advance(0);
    assert_eq!(f.live(&third).state, PendingState::Held);
}

#[test]
fn holds_every_pages_messages_of_the_pane_and_goes_on_with_another_pages_once_the_senders_page_has_left(
) {
    let (mut f, second, wait) = taken();
    let other = f.enqueue_full(3, "b", "p1", "message 3");
    f.queue.hold(&"a".to_owned(), None, None);
    assert!(f.queue.next("p1").is_none());
    f.queue.turn_over("p1", wait, true);
    assert_eq!(f.live(&second).state, PendingState::Held);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(other.message.id.as_str())
    );
}

#[test]
fn is_forgotten_with_its_pane() {
    let (mut f, second, _wait) = taken();
    f.queue.forget("p1");
    f.queue.status("p1", AgentStatus::Idle);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(second.message.id.as_str())
    );
}
