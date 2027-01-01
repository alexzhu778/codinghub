use std::cell::{Cell, RefCell};
use std::rc::Rc;

use pending_input::{
    submit_not_typed, AgentStatus, Fault, HeldCopyReply, PendingIdentity, PendingInputs,
    PendingState, PendingWaiting, RemovalOutcome, ResendStart, UncertainMode,
    MAX_PENDING_PER_OWNER, MAX_PENDING_PER_PANE,
};

use super::Fixture;

// === describe("an owner counted per pane") ===

#[test]
fn holds_one_message_in_each_pane_so_one_panes_never_fill_the_list_for_the_others() {
    let mut store = PendingInputs::<String, ()>::new(|_, _, _, _| {}, || 1_000)
        .with_per_pane(|owner| owner == "bridge");
    let identity = PendingIdentity::new(Some("claude".to_owned()), "t", None);
    for pane in 0..(MAX_PENDING_PER_OWNER + 8) {
        let _ = store
            .enqueue(
                "bridge".to_owned(),
                format!("p{pane}"),
                -1 - pane as i64,
                "first",
                (),
                identity.clone(),
                false,
                false,
                None,
            )
            .expect("bridge per-pane enqueue");
    }
    assert_eq!(MAX_PENDING_PER_PANE, 1);
    let err = store
        .enqueue(
            "bridge".to_owned(),
            "p0",
            -999,
            "second",
            (),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect_err("expected per-pane limit");
    assert_eq!(err.code, "pending_limit");
    for id in 1..=MAX_PENDING_PER_OWNER {
        let _ = store
            .enqueue(
                "connection".to_owned(),
                format!("q{id}"),
                id as i64,
                "mine",
                (),
                identity.clone(),
                false,
                false,
                None,
            )
            .expect("connection enqueue");
    }
    let err = store
        .enqueue(
            "connection".to_owned(),
            "q-more",
            999,
            "mine",
            (),
            identity,
            false,
            false,
            None,
        )
        .expect_err("expected per-owner limit");
    assert_eq!(err.code, "pending_limit");
}

#[test]
fn holds_one_waiting_message_for_an_explicit_send_with_its_reason() {
    let mut store =
        PendingInputs::<String, ()>::new(|_, _, _, _| {}, || 1_000).with_per_pane(|_| true);
    let item = store
        .enqueue(
            "bridge".to_owned(),
            "p",
            -1,
            "first",
            (),
            PendingIdentity::new(Some("claude".to_owned()), "t", None),
            false,
            false,
            None,
        )
        .expect("enqueue");
    store.status("p", AgentStatus::Idle);
    assert_eq!(
        store.next("p").map(|r| r.message.id.as_str()),
        Some(item.message.id.as_str())
    );
    store.hold_item(&item, Fault::new("first_message_unattended", "gone"));
    let list = store.list(&"bridge".to_owned(), "p");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].state, PendingState::Held);
    assert_eq!(
        list[0].error.as_ref(),
        Some(&Fault::new("first_message_unattended", "gone"))
    );
    assert!(store.next("p").is_none());
}

// === describe("agent-only pending messages") ===

#[test]
fn says_which_held_message_was_accepted_for_an_agent_alone_on_its_own_pane_only() {
    let id = Rc::new(Cell::new(0_u64));
    let id_cb = Rc::clone(&id);
    let mut store = PendingInputs::<String, String>::new(|_, _, _, _| {}, || 0)
        .with_start_timeout_ms(100)
        .with_new_id(move || {
            let next = id_cb.get() + 1;
            id_cb.set(next);
            format!("pending-{next}")
        });
    let identity = PendingIdentity::new(Some("claude".to_owned()), "t1", None);
    let only = store
        .enqueue(
            "a".to_owned(),
            "p",
            1,
            "> quote\ncomment",
            "lease".to_owned(),
            identity.clone(),
            true,
            true,
            None,
        )
        .expect("only");
    let plain = store
        .enqueue(
            "a".to_owned(),
            "p",
            2,
            "plain",
            "lease".to_owned(),
            identity,
            true,
            false,
            None,
        )
        .expect("plain");
    assert_eq!(only.message.agent_only, Some(true));
    assert!(store.agent_only("p", &only.message.id));
    assert!(!store.agent_only("other", &only.message.id));
    assert!(!store.agent_only("p", &plain.message.id));
    assert_eq!(plain.message.agent_only, None);
}

// === describe("a pane moved to a new ID (#1503)") ===

#[test]
fn carries_its_messages_to_the_new_id_held_for_an_explicit_send_and_tells_each_owner_both_ids() {
    let mut f = Fixture::new();
    let queued = f.enqueue(1);
    let other = f.enqueue_full(2, "b", "p1", "message 2");
    let elsewhere = f.enqueue_full(3, "a", "p9", "message 3");
    f.queue.status("p1", AgentStatus::Idle);
    f.receipts.borrow_mut().clear();
    f.queue
        .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));

    assert!(f.queue.list(&"a".to_owned(), "p1").is_empty());
    let a_p2 = f.queue.list(&"a".to_owned(), "p2");
    assert_eq!(a_p2.len(), 1);
    assert_eq!(a_p2[0].id, queued.message.id);
    assert_eq!(a_p2[0].state, PendingState::Held);
    assert_eq!(
        a_p2[0].error.as_ref().map(|e| e.code.as_str()),
        Some("pane_moved")
    );

    let b_p2 = f.queue.list(&"b".to_owned(), "p2");
    assert_eq!(b_p2.len(), 1);
    assert_eq!(b_p2[0].id, other.message.id);
    assert_eq!(b_p2[0].state, PendingState::Held);

    let a_p9 = f.queue.list(&"a".to_owned(), "p9");
    assert_eq!(a_p9.len(), 1);
    assert_eq!(a_p9[0].id, elsewhere.message.id);
    assert_eq!(a_p9[0].state, PendingState::Queued);

    f.queue.status("p2", AgentStatus::Idle);
    assert!(f.queue.next("p2").is_none());
    {
        let receipts = f.receipts.borrow();
        let last_a_p1 = receipts.iter().rfind(|r| r.owner == "a" && r.pane == "p1");
        assert_eq!(last_a_p1.map(|r| r.messages.len()), Some(0));
        let last_a_p2 = receipts.iter().rfind(|r| r.owner == "a" && r.pane == "p2");
        assert_eq!(last_a_p2.map(|r| r.messages.len()), Some(1));
    }
    assert!(f.queue.claim(&queued, false));
    f.queue
        .settle(&queued, None, UncertainMode::None, false, None);
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p2", &queued.message.id),
        Some(RemovalOutcome::Sent)
    );
}

#[test]
fn keeps_a_send_in_flight_across_the_move_uncertain_under_the_new_id() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    assert!(f.queue.claim(&item, false));
    f.queue
        .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
    let list = f.queue.list(&"a".to_owned(), "p2");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, item.message.id);
    assert_eq!(list[0].state, PendingState::Uncertain);
    assert!(!f.queue.waiting("p1"));
    let reply = f
        .queue
        .resend_sync("p2", &item.message.id, "fingerprint", 0, HeldCopyReply::ok)
        .expect("resend");
    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_uncertain"));
}

#[test]
fn keeps_a_withdrawal_under_the_new_id() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    assert!(f.queue.discard(&item, false));
    f.queue
        .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p2", &item.message.id),
        Some(RemovalOutcome::Discarded)
    );
    let reply = f
        .queue
        .resend_sync("p2", &item.message.id, "fingerprint", 0, HeldCopyReply::ok)
        .expect("resend");
    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_discarded"));
}

#[test]
fn never_tries_a_send_the_move_overtook_again_by_itself_even_after_a_retryable_refusal() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.status("p1", AgentStatus::Idle);
    assert!(f.queue.claim(&item, true));
    f.queue
        .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
    f.queue.settle(
        &item,
        Some(Fault::new("input_not_ready", "not ready")),
        UncertainMode::None,
        true,
        None,
    );
    f.queue.status("p2", AgentStatus::Idle);
    assert!(f.queue.next("p2").is_none());
    let list = f.queue.list(&"a".to_owned(), "p2");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, item.message.id);
    assert_eq!(list[0].state, PendingState::Held);
}

fn run_resend_ends_after_move(reply: HeldCopyReply, expect_sent: bool) {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    let handle = match f
        .queue
        .begin_resend("p1", &item.message.id, "fingerprint", 0)
        .expect("begin")
    {
        ResendStart::Started(h) => h,
        other => panic!("expected Started, got {other:?}"),
    };
    f.queue
        .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
    let _ = f
        .queue
        .complete_resend(&handle, reply, |c| !submit_not_typed(c));
    if expect_sent {
        assert_eq!(
            f.queue.outcome(&"a".to_owned(), "p2", &item.message.id),
            Some(RemovalOutcome::Sent)
        );
    } else {
        let list = f.queue.list(&"a".to_owned(), "p2");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, item.message.id);
        assert_eq!(list[0].state, PendingState::Uncertain);
        assert!(!f.queue.discard(&item, true));
    }
}

#[test]
fn settles_a_held_copys_send_that_ends_after_the_move_under_the_new_id_delivered() {
    run_resend_ends_after_move(HeldCopyReply::ok(), true);
}

#[test]
fn settles_a_held_copys_send_that_ends_after_the_move_under_the_new_id_ambiguous() {
    run_resend_ends_after_move(
        HeldCopyReply::err("submit_changed", Some("Check the terminal".to_owned())),
        false,
    );
}

// === describe("what a pane's messages wait for besides their turn") ===

type ToldLog = Rc<RefCell<Vec<(String, Vec<String>)>>>;

fn waiting_store() -> (PendingInputs<String, String>, ToldLog) {
    let told: ToldLog = Rc::new(RefCell::new(Vec::new()));
    let told_cb = Rc::clone(&told);
    let id = Rc::new(Cell::new(0_u64));
    let id_cb = Rc::clone(&id);
    let mut queue = PendingInputs::<String, String>::new(
        move |owner, _pane, messages, _removed| {
            let states = messages
                .iter()
                .map(|m| {
                    let st = match m.state {
                        PendingState::Queued => "queued",
                        PendingState::Sending => "sending",
                        PendingState::Held => "held",
                        PendingState::Uncertain => "uncertain",
                    };
                    match m.waiting {
                        Some(PendingWaiting::OmpStarting) => format!("{st} omp_starting"),
                        None => st.to_owned(),
                    }
                })
                .collect();
            told_cb.borrow_mut().push((owner.clone(), states));
        },
        || 1_000,
    )
    .with_start_timeout_ms(100)
    .with_new_id(move || {
        let next = id_cb.get() + 1;
        id_cb.set(next);
        format!("pending-{next}")
    });
    queue.status("p", AgentStatus::Idle);
    (queue, told)
}

#[test]
fn is_said_on_its_queued_rows_to_each_owner_of_one_and_no_longer_once_it_is_over() {
    let identity = PendingIdentity::new(Some("omp".to_owned()), "t1", None);
    let (mut queue, told) = waiting_store();
    let _ = queue
        .enqueue(
            "a".to_owned(),
            "p",
            1,
            "one",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("1");
    let _ = queue
        .enqueue(
            "b".to_owned(),
            "p",
            2,
            "two",
            "lease".to_owned(),
            identity.clone(),
            true,
            false,
            None,
        )
        .expect("2");
    let _ = queue
        .enqueue(
            "c".to_owned(),
            "q",
            3,
            "elsewhere",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("3");
    told.borrow_mut().clear();

    queue.waiting_for("p", Some(PendingWaiting::OmpStarting));
    assert_eq!(
        *told.borrow(),
        vec![("a".to_owned(), vec!["queued omp_starting".to_owned()])]
    );
    assert_eq!(
        queue
            .list(&"b".to_owned(), "p")
            .iter()
            .map(|m| m.waiting)
            .collect::<Vec<_>>(),
        vec![None]
    );
    assert_eq!(
        queue
            .list(&"c".to_owned(), "q")
            .iter()
            .map(|m| m.waiting)
            .collect::<Vec<_>>(),
        vec![None]
    );

    queue.waiting_for("p", Some(PendingWaiting::OmpStarting));
    assert_eq!(told.borrow().len(), 1);

    let _ = queue
        .enqueue(
            "a".to_owned(),
            "p",
            4,
            "three",
            "lease".to_owned(),
            identity,
            false,
            false,
            None,
        )
        .expect("4");
    assert_eq!(
        queue
            .list(&"a".to_owned(), "p")
            .iter()
            .map(|m| m.waiting)
            .collect::<Vec<_>>(),
        vec![
            Some(PendingWaiting::OmpStarting),
            Some(PendingWaiting::OmpStarting),
        ]
    );

    told.borrow_mut().clear();
    queue.waiting_for("p", None);
    assert_eq!(
        *told.borrow(),
        vec![(
            "a".to_owned(),
            vec!["queued".to_owned(), "queued".to_owned()]
        )]
    );

    queue.waiting_for("p", Some(PendingWaiting::OmpStarting));
    queue.forget("p");
    assert_eq!(
        queue
            .list(&"a".to_owned(), "p")
            .iter()
            .map(|m| m.waiting)
            .collect::<Vec<_>>(),
        vec![None, None]
    );
}

#[test]
fn holds_the_panes_queued_messages_for_their_senders_and_leaves_one_on_its_way_to_its_sends_own_end(
) {
    let identity = PendingIdentity::new(Some("omp".to_owned()), "t1", None);
    let (mut queue, told) = waiting_store();
    let sending = queue
        .enqueue(
            "a".to_owned(),
            "p",
            1,
            "one",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("1");
    let _ = queue
        .enqueue(
            "a".to_owned(),
            "p",
            2,
            "two",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("2");
    let _ = queue
        .enqueue(
            "b".to_owned(),
            "p",
            3,
            "three",
            "lease".to_owned(),
            identity,
            false,
            false,
            None,
        )
        .expect("3");
    assert!(queue.claim(&sending, true));
    queue.sending_waits_for(&sending, Some(PendingWaiting::OmpStarting));
    told.borrow_mut().clear();

    queue.hold_queued("p", Fault::new("typed_while_waiting", "typed"));
    assert_eq!(
        *told.borrow(),
        vec![
            (
                "a".to_owned(),
                vec!["sending omp_starting".to_owned(), "held".to_owned()]
            ),
            ("b".to_owned(), vec!["held".to_owned()]),
        ]
    );
    let b_list = queue.list(&"b".to_owned(), "p");
    assert_eq!(b_list[0].state, PendingState::Held);
    assert_eq!(
        b_list[0].error.as_ref().map(|e| e.code.as_str()),
        Some("typed_while_waiting")
    );

    told.borrow_mut().clear();
    queue.sending_waits_for(&sending, None);
    assert_eq!(
        *told.borrow(),
        vec![(
            "a".to_owned(),
            vec!["sending".to_owned(), "held".to_owned()]
        )]
    );
}
