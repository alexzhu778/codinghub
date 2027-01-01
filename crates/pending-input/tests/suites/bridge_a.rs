use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use pending_input::{
    submit_not_typed, time::format_iso_utc_ms, AgentStatus, Fault, HeldCopyReply, PendingIdentity,
    PendingInputs, PendingState, RemovalOutcome, Removed, ResendStart, UncertainMode,
    MAX_PENDING_PER_OWNER,
};

use super::Fixture;
use crate::support::{MemoryStorage, PendingMessageStore, StoragePort};

#[test]
fn holds_the_pane_when_a_joined_turn_behind_a_review_only_send_now_never_shows_working_rather_than_releasing_its_queue_4838(
) {
    let mut f = Fixture::new();
    f.queue.status("p1", AgentStatus::Working);
    let sent = f.enqueue_full(1, "a", "p1", "steered");
    let next = f.enqueue_full(2, "a", "p1", "behind it");
    assert!(f.queue.claim(&sent, false));
    f.queue.committing(&sent, true, false, None);
    // an early ready inside the joined window: the wait goes on leniently for the Send's own turn
    f.queue.status("p1", AgentStatus::Idle);
    f.queue.settle(
        &sent,
        Some(Fault::new("submit_changed", "Check the terminal")),
        UncertainMode::PreserveTurn,
        false,
        None,
    );
    assert_eq!(f.live(&sent).state, PendingState::Uncertain);
    f.advance(150);
    assert!(f.queue.next("p1").is_none());
    assert_eq!(f.live(&next).state, PendingState::Held);
}

#[test]
fn still_releases_a_lenient_wait_with_no_review_only_row_on_its_pane_control_4838() {
    let mut f = Fixture::new();
    f.queue.status("p1", AgentStatus::Working);
    let sent = f.enqueue_full(1, "a", "p1", "steered");
    let next = f.enqueue_full(2, "a", "p1", "behind it");
    assert!(f.queue.claim(&sent, false));
    f.queue.committing(&sent, true, false, None);
    f.queue.status("p1", AgentStatus::Idle);
    f.queue
        .settle(&sent, None, UncertainMode::None, false, None);
    f.advance(150);
    assert_eq!(f.live(&next).state, PendingState::Queued);
    assert_eq!(
        f.queue.next("p1").map(|r| r.message.id.as_str()),
        Some(next.message.id.as_str())
    );
}

#[test]
fn holds_a_message_with_no_reason_only_when_its_sender_asked_for_the_hold_and_the_page_tells_the_two_kinds_apart_by_that_for_the_copys_whole_life(
) {
    let id = Rc::new(Cell::new(0_u64));
    let page = Rc::new(RefCell::new(PendingMessageStore::new(MemoryStorage::new())));
    let page_cb = Rc::clone(&page);
    let id_cb = Rc::clone(&id);
    let mut queue = PendingInputs::<String, String>::new(
        move |owner, pane, messages, removed| {
            page_cb
                .borrow_mut()
                .publish(pane, messages, removed.unwrap_or_default(), owner);
        },
        || 1_000,
    )
    .with_start_timeout_ms(100)
    .with_new_id(move || {
        let next = id_cb.get() + 1;
        id_cb.set(next);
        format!("pending-{next}")
    });

    let identity = PendingIdentity::new(Some("claude".to_owned()), "t1", None);
    let fault = Fault::new(
        "agent_blocked",
        "The agent is waiting for an answer in the terminal",
    );

    let asked = queue
        .enqueue(
            "a".to_owned(),
            "asked",
            1,
            "hold me",
            "lease".to_owned(),
            identity.clone(),
            true,
            false,
            None,
        )
        .expect("enqueue asked");
    assert_eq!(asked.message.state, PendingState::Held);
    assert!(asked.message.error.is_none());

    let lost = queue
        .enqueue(
            "a".to_owned(),
            "lost",
            2,
            "queued, then its lease was lost",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("enqueue lost");
    queue.hold(&"a".to_owned(), Some("lost"), None);

    let one = queue
        .enqueue(
            "a".to_owned(),
            "one",
            3,
            "queued, then held alone",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("enqueue one");
    queue.hold_item(&one, fault.clone());

    let pane = queue
        .enqueue(
            "a".to_owned(),
            "pane",
            4,
            "queued, then its pane was held",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("enqueue pane");
    queue.hold_pane("pane", fault.clone());

    let refused = queue
        .enqueue(
            "a".to_owned(),
            "refused",
            5,
            "queued, then its send was refused",
            "lease".to_owned(),
            identity,
            false,
            false,
            None,
        )
        .expect("enqueue refused");
    assert!(queue.claim(&refused, false));
    queue.settle(
        &refused,
        Some(fault.clone()),
        UncertainMode::None,
        false,
        None,
    );

    for item in [&lost, &one, &pane, &refused] {
        let live = &queue.record(&item.message.id).expect("live record").message;
        assert_eq!(live.text, item.message.text);
        assert_eq!(live.state, PendingState::Held);
        assert!(live.error.is_some());
    }

    let panes = ["asked", "lost", "one", "pane", "refused"];
    let held_by_req: BTreeMap<&str, bool> = panes
        .iter()
        .map(|&each| {
            let v = page
                .borrow_mut()
                .read(each)
                .first()
                .is_some_and(|m| m.held_by_request == Some(true));
            (each, v)
        })
        .collect();
    assert_eq!(
        held_by_req,
        BTreeMap::from([
            ("asked", true),
            ("lost", false),
            ("one", false),
            ("pane", false),
            ("refused", false),
        ])
    );

    assert!(queue.claim(&asked, false));
    queue.settle(
        &asked,
        Some(fault.clone()),
        UncertainMode::None,
        false,
        None,
    );
    let asked_live = &queue.record(&asked.message.id).expect("asked live").message;
    assert_eq!(asked_live.state, PendingState::Held);
    assert_eq!(asked_live.error.as_ref(), Some(&fault));
    let asked_view = page.borrow_mut().read("asked")[0].clone();
    assert_eq!(asked_view.state, PendingState::Held);
    assert_eq!(asked_view.held_by_request, Some(true));
    assert_eq!(asked_view.error.as_ref(), Some(&fault));

    queue.close("a".to_owned());
    let asked_live = &queue.record(&asked.message.id).expect("asked live").message;
    assert_eq!(asked_live.state, PendingState::Held);
    assert_eq!(asked_live.error.as_ref(), Some(&fault));

    page.borrow_mut().suspend_scope("a");
    let states: BTreeMap<&str, Option<PendingState>> = panes
        .iter()
        .map(|&each| {
            let st = page.borrow_mut().read(each).first().map(|m| m.state);
            (each, st)
        })
        .collect();
    assert_eq!(
        states,
        BTreeMap::from([
            ("asked", Some(PendingState::Held)),
            ("lost", Some(PendingState::Uncertain)),
            ("one", Some(PendingState::Uncertain)),
            ("pane", Some(PendingState::Uncertain)),
            ("refused", Some(PendingState::Uncertain)),
        ])
    );
}

#[test]
fn stamps_a_try_with_this_pcs_clock_as_it_goes_out_and_drops_the_stamp_once_the_message_waits_again(
) {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.advance(500);
    assert!(f.queue.claim(&item, false));
    let live = f.live(&item);
    assert_eq!(live.state, PendingState::Sending);
    assert_eq!(
        live.sending_at.as_deref(),
        Some(format_iso_utc_ms(1_500).as_str())
    );
    f.queue.settle(
        &item,
        Some(Fault::new("agent_blocked", "blocked")),
        UncertainMode::None,
        true,
        None,
    );
    let live = f.live(&item);
    assert_eq!(live.state, PendingState::Queued);
    assert!(live.sending_at.is_none());
}

fn run_ambiguous_held_copy_case(code: &str) {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    let mut deliveries = 0;
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            deliveries += 1;
            HeldCopyReply::err(code, Some("Check the terminal".to_owned()))
        })
        .expect("resend 0");
    let live = f.live(&item);
    assert_eq!(live.state, PendingState::Uncertain);
    assert_eq!(live.error.as_ref().map(|e| e.code.as_str()), Some(code));
    assert!(!f.queue.claim(&item, false));
    f.advance(60_001);

    let r1 = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 1, || {
            deliveries += 1;
            HeldCopyReply::ok()
        })
        .expect("resend 1");
    assert!(!r1.ok);
    assert_eq!(r1.code.as_deref(), Some("pending_uncertain"));

    assert!(!f.queue.discard(&item, true));
    let listed = f.queue.list(&"a".to_owned(), "p1");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, item.message.id);
    assert_eq!(listed[0].state, PendingState::Uncertain);

    assert!(f.queue.discard(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Dismissed)
    );
    assert_eq!(
        f.receipts.borrow().last().and_then(|r| r.removed.clone()),
        Some(vec![Removed {
            id: item.message.id.clone(),
            outcome: RemovalOutcome::Dismissed,
            turn_id: None,
            receipt: None,
        }])
    );

    let r2 = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 2, || {
            deliveries += 1;
            HeldCopyReply::ok()
        })
        .expect("resend 2");
    assert!(!r2.ok);
    assert_eq!(r2.code.as_deref(), Some("pending_uncertain"));
    assert_eq!(deliveries, 1);
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_submit_changed() {
    run_ambiguous_held_copy_case("submit_changed");
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_submit_partial() {
    run_ambiguous_held_copy_case("submit_partial");
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_submit_failed() {
    run_ambiguous_held_copy_case("submit_failed");
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_disconnected() {
    run_ambiguous_held_copy_case("disconnected");
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_timeout() {
    run_ambiguous_held_copy_case("timeout");
}

#[test]
fn retains_ambiguous_held_copy_disposition_across_generations_and_dismissal_unknown_failure() {
    run_ambiguous_held_copy_case("unknown_failure");
}

#[test]
fn keeps_an_ambiguous_disposition_when_its_disconnected_owners_row_expires() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            HeldCopyReply::err("submit_changed", None)
        })
        .expect("resend 0");
    f.queue.close("a".to_owned());
    f.advance(60_001);
    assert!(f.queue.list(&"a".to_owned(), "p1").is_empty());
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Dismissed)
    );
    let reply = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 1, HeldCopyReply::ok)
        .expect("resend 1");
    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_uncertain"));
}

#[test]
fn keeps_an_ambiguous_saved_only_resend_uncertain_across_generations_without_an_original_row() {
    let mut f = Fixture::new();
    let _ = f
        .queue
        .resend_sync("p1", "saved", "fingerprint", 0, || {
            HeldCopyReply::err("submit_changed", None)
        })
        .expect("resend 0");
    let mut deliveries = 0;
    let reply = f
        .queue
        .resend_sync("p1", "saved", "fingerprint", 1, || {
            deliveries += 1;
            HeldCopyReply::ok()
        })
        .expect("resend 1");
    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_uncertain"));
    assert_eq!(deliveries, 0);
}

#[test]
fn leaves_a_definitively_refused_held_copy_withdrawable() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            HeldCopyReply::err("agent_blocked", None)
        })
        .expect("resend");
    assert_eq!(f.live(&item).state, PendingState::Held);
    assert!(f.queue.discard(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Discarded)
    );
}

#[test]
fn refuses_withdrawal_after_another_connection_delivered_the_same_held_id() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    let mut deliveries = 0;
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            deliveries += 1;
            HeldCopyReply::ok()
        })
        .expect("resend");
    assert!(!f.queue.discard(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Sent)
    );
    assert_eq!(
        f.receipts.borrow().last().and_then(|r| r.removed.clone()),
        Some(vec![Removed {
            id: item.message.id.clone(),
            outcome: RemovalOutcome::Sent,
            turn_id: None,
            receipt: None,
        }])
    );
    assert!(!f.queue.claim(&item, false));
    assert_eq!(deliveries, 1);
}

#[test]
fn refuses_a_delayed_held_copy_resend_after_authoritative_withdrawal() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    f.queue.hold(&"a".to_owned(), None, None);
    assert!(f.queue.discard(&item, false));
    let mut deliveries = 0;
    let reply = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            deliveries += 1;
            HeldCopyReply::ok()
        })
        .expect("resend");
    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_discarded"));
    assert_eq!(deliveries, 0);
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Discarded)
    );
    assert!(!f.queue.claim(&item, false));
}

#[test]
fn keeps_withdrawal_across_retry_generations_and_owner_expiry() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            HeldCopyReply::err("agent_blocked", None)
        })
        .expect("resend 0");
    assert!(f.queue.discard(&item, false));
    f.queue.close("a".to_owned());
    f.advance(60_001);
    let mut deliveries = 0;
    for generation in [0, 1] {
        let reply = f
            .queue
            .resend_sync("p1", &item.message.id, "fingerprint", generation, || {
                deliveries += 1;
                HeldCopyReply::ok()
            })
            .expect("resend");
        assert!(!reply.ok);
    }
    assert_eq!(deliveries, 0);
}

#[test]
fn lets_a_final_delivery_supersede_an_earlier_retry_refusal() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, || {
            HeldCopyReply::err("agent_blocked", None)
        })
        .expect("resend 0");
    assert!(f.queue.claim(&item, false));
    f.queue
        .settle(&item, None, UncertainMode::None, false, None);
    let mut deliveries = 0;
    for generation in [0, 1] {
        let reply = f
            .queue
            .resend_sync("p1", &item.message.id, "fingerprint", generation, || {
                deliveries += 1;
                HeldCopyReply::ok()
            })
            .expect("resend");
        assert_eq!(reply, HeldCopyReply::ok());
    }
    assert_eq!(deliveries, 0);
}

#[test]
fn bounds_dispositions_without_evicting_withdrawals_inside_the_resend_retention_window() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    let reserved = f.enqueue(2);
    assert!(f.queue.discard(&first, false));
    for request in 3..=1024 {
        let row = f.enqueue(request);
        assert!(f.queue.discard(&row, false));
    }
    let err = f
        .queue
        .enqueue(
            "a".to_owned(),
            "p1",
            1025,
            "message 1025",
            "lease".to_owned(),
            PendingIdentity::new(Some("claude".to_owned()), "t1", None),
            false,
            false,
            None,
        )
        .expect_err("expected disposition limit error");
    assert_eq!(err.code, "pending_limit");
    assert!(f.queue.discard(&reserved, false));

    let r1 = f
        .queue
        .resend_sync("p1", &first.message.id, "fingerprint", 0, HeldCopyReply::ok)
        .expect("resend before expiry");
    assert!(!r1.ok);
    f.advance(60_001);
    let _ = f.enqueue(1025);
    let r2 = f
        .queue
        .resend_sync("p1", &first.message.id, "fingerprint", 0, HeldCopyReply::ok)
        .expect("resend after expiry");
    assert!(r2.ok);
}

#[test]
fn does_not_withdraw_while_a_held_copy_delivery_is_in_flight() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let handle = match f
        .queue
        .begin_resend("p1", &item.message.id, "fingerprint", 0)
        .expect("begin resend")
    {
        ResendStart::Started(h) => h,
        other => panic!("expected Started, got {other:?}"),
    };
    assert!(!f.queue.discard(&item, false));
    let reply = f
        .queue
        .complete_resend(&handle, HeldCopyReply::ok(), |c| !submit_not_typed(c));
    assert_eq!(reply, HeldCopyReply::ok());
    assert!(!f.queue.discard(&item, false));
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Sent)
    );
}

#[test]
fn regression_shares_one_resend_outcome_across_stale_cross_tab_reads() {
    struct StaleSnapshotPort {
        snapshot: String,
        saved: Rc<RefCell<String>>,
    }
    impl StoragePort for StaleSnapshotPort {
        fn get_item(&self, _key: &str) -> Option<String> {
            Some(self.snapshot.clone())
        }
        fn set_item(&mut self, _key: &str, value: String) {
            *self.saved.borrow_mut() = value;
        }
        fn remove_item(&mut self, _key: &str) {}
    }

    let mut f = Fixture::new();
    let snapshot = r#"{"messages":[{"id":"copy-id","request_id":1,"text":"text","state":"held","created_at":"2026-10-14T00:00:00Z"}]}"#.to_owned();
    let saved = Rc::new(RefCell::new(snapshot.clone()));
    let mut a = PendingMessageStore::new(StaleSnapshotPort {
        snapshot: snapshot.clone(),
        saved: Rc::clone(&saved),
    });
    let mut b = PendingMessageStore::new(StaleSnapshotPort {
        snapshot,
        saved: Rc::clone(&saved),
    });

    let first_copy = a.read("p")[0].clone();
    let second_copy = b.read("p")[0].clone();
    a.begin("p", &first_copy.id);
    b.begin("p", &second_copy.id);
    assert!(a.unconfirm("p", &first_copy.id));
    assert!(b.unconfirm("p", &second_copy.id));

    let mut submitted: Vec<String> = Vec::new();
    let first_handle = match f
        .queue
        .begin_resend("p", &first_copy.id, &first_copy.text, 0)
        .expect("first begin_resend")
    {
        ResendStart::Started(h) => {
            submitted.push("copy-id".to_owned());
            h
        }
        other => panic!("expected Started, got {other:?}"),
    };
    let second_handle = match f
        .queue
        .begin_resend("p", &second_copy.id, &second_copy.text, 0)
        .expect("second begin_resend")
    {
        ResendStart::InFlight(h) => h,
        other => panic!("expected InFlight, got {other:?}"),
    };
    assert_eq!(first_handle, second_handle);

    let first_reply = f
        .queue
        .complete_resend(&first_handle, HeldCopyReply::ok(), |c| !submit_not_typed(c));
    let second_reply = f
        .queue
        .resend_reply(&second_handle)
        .expect("second shares settled reply");
    assert_eq!(
        vec![first_reply, second_reply],
        vec![HeldCopyReply::ok(), HeldCopyReply::ok()]
    );
    assert_eq!(submitted, vec!["copy-id".to_owned()]);
}

#[test]
fn control_retains_refused_outcomes_and_rejects_a_different_message_for_the_same_resend_id() {
    let mut f = Fixture::new();
    assert_eq!(
        f.queue
            .resend_sync("p", "id", "one", 0, || HeldCopyReply::err(
                "agent_blocked",
                None
            ))
            .expect("first"),
        HeldCopyReply::err("agent_blocked", None)
    );
    assert_eq!(
        f.queue
            .resend_sync("p", "id", "one", 0, HeldCopyReply::ok)
            .expect("second"),
        HeldCopyReply::err("agent_blocked", None)
    );
    let err = f
        .queue
        .resend_sync("p", "id", "two", 0, HeldCopyReply::ok)
        .expect_err("different fingerprint");
    assert!(err.message.contains("another message"));
    assert_eq!(
        f.queue
            .resend_sync("p", "id", "one", 1, HeldCopyReply::ok)
            .expect("gen 1"),
        HeldCopyReply::ok()
    );
}

#[test]
fn control_retains_an_in_flight_resend_past_the_lifetime_and_expires_only_settled_receipts() {
    let mut f = Fixture::new();
    let first = match f.queue.begin_resend("p", "id", "text", 0).expect("first") {
        ResendStart::Started(h) => h,
        other => panic!("expected Started, got {other:?}"),
    };
    f.advance(60_001);
    assert_eq!(
        f.queue.begin_resend("p", "id", "text", 0).expect("second"),
        ResendStart::InFlight(first)
    );
    let _ = f
        .queue
        .complete_resend(&first, HeldCopyReply::ok(), |c| !submit_not_typed(c));
    f.advance(60_001);
    let after = f
        .queue
        .resend_sync("p", "id", "text", 0, || HeldCopyReply {
            ok: false,
            code: None,
            message: None,
        })
        .expect("after expiry");
    assert_eq!(
        after,
        HeldCopyReply {
            ok: false,
            code: None,
            message: None
        }
    );
}

#[test]
fn control_settles_the_original_pending_row_and_retains_its_sent_disposition_after_resend_receipt_expiry(
) {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    let _ = f
        .queue
        .resend_sync("p1", &item.message.id, "fingerprint", 0, HeldCopyReply::ok)
        .expect("first");
    f.advance(60_001);
    assert!(f.queue.list(&"a".to_owned(), "p1").is_empty());
    assert_eq!(
        f.queue.outcome(&"a".to_owned(), "p1", &item.message.id),
        Some(RemovalOutcome::Sent)
    );
    assert_eq!(
        f.queue
            .resend_sync("p1", &item.message.id, "fingerprint", 0, || HeldCopyReply {
                ok: false,
                code: None,
                message: None,
            })
            .expect("after expiry"),
        HeldCopyReply::ok()
    );
}

#[test]
fn deduplicates_the_same_connections_request_and_rejects_id_reuse_for_another_message() {
    let mut f = Fixture::new();
    let first = f.enqueue(1);
    assert_eq!(f.enqueue(1), first);
    let err = f
        .queue
        .enqueue(
            "a".to_owned(),
            "p1",
            1,
            "different",
            "lease".to_owned(),
            PendingIdentity::new(Some("claude".to_owned()), "t1", None),
            false,
            false,
            None,
        )
        .expect_err("expected duplicate request_id error");
    assert!(err.message.contains("another message"));
    let list = f.queue.list(&"a".to_owned(), "p1");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].request_id, 1);
}

#[test]
fn keeps_identities_and_receipts_private_to_the_owner_and_pane() {
    let mut f = Fixture::new();
    let item = f.enqueue(1);
    assert!(f
        .queue
        .get(&"b".to_owned(), "p1", &item.message.id)
        .is_none());
    assert!(f
        .queue
        .get(&"a".to_owned(), "p2", &item.message.id)
        .is_none());
    assert!(f.queue.list(&"b".to_owned(), "p1").is_empty());
    assert_eq!(f.receipts.borrow()[0].owner, "a");
}

#[test]
fn bounds_the_retained_queue_without_dropping_a_submitted_message() {
    let mut f = Fixture::new();
    for i in 0..MAX_PENDING_PER_OWNER {
        let _ = f.enqueue(i as i64);
    }
    let err = f
        .queue
        .enqueue(
            "a".to_owned(),
            "p1",
            MAX_PENDING_PER_OWNER as i64,
            format!("message {MAX_PENDING_PER_OWNER}"),
            "lease".to_owned(),
            PendingIdentity::new(Some("claude".to_owned()), "t1", None),
            false,
            false,
            None,
        )
        .expect_err("expected queue full");
    assert!(err.message.contains("full"));
    assert_eq!(
        f.queue.list(&"a".to_owned(), "p1").len(),
        MAX_PENDING_PER_OWNER
    );
}
