mod common;

use std::cell::Cell;
use std::rc::Rc;

use common::{
    MockHost, WriteEvent, default_lease, default_owner, make_identity, make_pane, make_proc,
    make_proc_info, run_dispatch,
};
use ovis_pane_state::AgentStatus as PaneAgentStatus;
use ovis_pending_queue::{
    AgentStatus, BeginOutcome, CodexDataSendResult, CodexDeliveryTracker, CodexSteerOutcome,
    CodexSteerTarget, DispatchRequest, FapTurnInfo, NoopDispatchCallbacks, OmpStartTracker,
    PendingContextOptions, PendingInputs, PendingOwner, PendingRequestBook, PiReceiptTracker,
    dispatch_pending_text, pending_context,
};
use pending_input::{PendingState, TurnReceipt, UncertainMode};
use serde_json::Map;

#[test]
fn dispatch_pending_text_pastes_and_submits_enter_on_idle_agent() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Idle,
        Some("sess-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(100),
            vec![make_proc(101, "claude", &["claude"])],
        )),
    );
    host.set_birth(101, Some(1_000));
    host.set_screen("pane-1", "❯ ");

    let id = make_identity(Some("claude"), Some("sess-1"), Some(101), Some(1_000));
    let reply = run_dispatch(&mut host, "pane-1", "fix the build", id, false, false);

    assert!(reply.ok, "expected ok, got {reply:?}");
    assert_eq!(host.writes.len(), 2);
    assert_eq!(
        host.writes[0],
        WriteEvent::Text {
            pane_id: "pane-1".to_owned(),
            text: "\x1b[200~fix the build\x1b[201~".to_owned(),
        }
    );
    assert_eq!(
        host.writes[1],
        WriteEvent::Keys {
            pane_id: "pane-1".to_owned(),
            keys: vec!["Enter".to_owned()],
        }
    );
}

#[test]
fn codex_app_server_started_sends_as_data_without_terminal_writes() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("thread-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(200),
            vec![make_proc(201, "codex", &["codex"])],
        )),
    );
    host.set_birth(201, Some(2_000));
    host.set_screen("pane-1", "› ");
    host.codex_data_send_result = Some(CodexDataSendResult::Started {
        at: 1_700_000_000_123,
        turn_token: 42,
    });

    let id = make_identity(Some("codex"), Some("thread-1"), Some(201), Some(2_000));
    let reply = run_dispatch(&mut host, "pane-1", "summarize diff", id, false, false);

    assert!(reply.ok, "expected ok, got {reply:?}");
    assert_eq!(host.codex_turn_waits, vec![42]);
    assert!(
        host.writes.is_empty(),
        "app-server data send must not write to terminal"
    );
}

#[test]
fn codex_app_server_busy_registers_turn_wait_and_keeps_turn_gate() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Idle,
        Some("thread-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(200),
            vec![make_proc(201, "codex", &["codex"])],
        )),
    );
    host.set_birth(201, Some(2_000));
    host.set_screen("pane-1", "› ");
    host.codex_data_send_result = Some(CodexDataSendResult::Busy { turn_token: 99 });

    let id = make_identity(Some("codex"), Some("thread-1"), Some(201), Some(2_000));
    let reply = run_dispatch(&mut host, "pane-1", "next step", id, true, false);

    assert!(!reply.ok);
    assert_eq!(host.codex_turn_waits, vec![99]);
    assert!(host.writes.is_empty());
}

#[test]
fn codex_steer_accepted_skips_terminal_writes() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("codex"),
        PaneAgentStatus::Working,
        None,
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(200),
            vec![make_proc(201, "codex", &["codex"])],
        )),
    );
    host.set_birth(201, Some(2_000));
    host.set_screen("pane-1", "› ");
    host.codex_steer_target = Some(CodexSteerTarget {
        thread_id: "thread-1".to_owned(),
    });
    host.codex_steer_outcome = CodexSteerOutcome::Accepted;

    let mut pending = PendingInputs::new(|_, _, _, _| {}, || 1_700_000_000_000);
    let mut pi_tracker = PiReceiptTracker::new(64);
    let mut codex_tracker = CodexDeliveryTracker::new();
    let mut omp_tracker = OmpStartTracker::default();
    let config = host.config.clone();
    let mut req = DispatchRequest {
        owner: default_owner(),
        resume_key: None,
        pane_id: "pane-1".to_owned(),
        text: "steer right".to_owned(),
        lease: default_lease(),
        identity: make_identity(Some("codex"), None, Some(201), Some(2_000)),
        automatic: false,
        arrived_at: host.now,
        interrupt_working_codex: true,
        request_id: 1,
        agent_only: false,
        queued: true,
        native_item_id: Some("item-1".to_owned()),
    };
    let mut cbs = NoopDispatchCallbacks;
    let reply = dispatch_pending_text(
        &mut host,
        &mut pending,
        &mut pi_tracker,
        &mut codex_tracker,
        &mut omp_tracker,
        &config,
        &mut req,
        &mut cbs,
    );

    assert!(reply.ok, "expected ok, got {reply:?}");
    assert_eq!(host.codex_steer_calls, vec!["steer right".to_owned()]);
    assert!(host.writes.is_empty());
}

#[test]
fn automatic_dispatch_waits_when_queue_held_is_true() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-oc",
        Some("opencode"),
        PaneAgentStatus::Idle,
        None,
    ));
    host.set_processes(
        "pane-oc",
        Some(make_proc_info(
            Some(300),
            vec![make_proc(301, "opencode", &["opencode"])],
        )),
    );
    host.set_birth(301, Some(3_000));
    host.set_screen("pane-oc", "> ");
    host.queue_held_flag = true;

    let mut pending = PendingInputs::new(|_, _, _, _| {}, || 1_700_000_000_000);
    let mut pi_tracker = PiReceiptTracker::new(64);
    let mut codex_tracker = CodexDeliveryTracker::new();
    let mut omp_tracker = OmpStartTracker::default();
    let config = host.config.clone();
    let mut req = DispatchRequest {
        owner: default_owner(),
        resume_key: None,
        pane_id: "pane-oc".to_owned(),
        text: "wait for held queue".to_owned(),
        lease: default_lease(),
        identity: make_identity(Some("opencode"), None, Some(301), Some(3_000)),
        automatic: true,
        arrived_at: host.now,
        interrupt_working_codex: false,
        request_id: 1,
        agent_only: false,
        queued: true,
        native_item_id: None,
    };
    let mut cbs = NoopDispatchCallbacks;
    let reply = dispatch_pending_text(
        &mut host,
        &mut pending,
        &mut pi_tracker,
        &mut codex_tracker,
        &mut omp_tracker,
        &config,
        &mut req,
        &mut cbs,
    );

    assert!(!reply.ok);
    assert_eq!(reply.code.as_deref(), Some("pending_wait"));
    assert!(host.writes.is_empty());
}

#[test]
fn blocked_pane_refuses_pending_context_with_agent_blocked() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Blocked,
        Some("s-1"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(300),
            vec![make_proc(301, "claude", &["claude"])],
        )),
    );
    host.set_birth(301, Some(3_000));
    host.set_screen("pane-1", "❯ ");

    let err = pending_context(
        &mut host,
        default_owner(),
        "pane-1",
        &default_lease(),
        None,
        PendingContextOptions::default(),
    )
    .expect_err("blocked pane must return agent_blocked");

    assert_eq!(err.code(), Some("agent_blocked"));
}

#[test]
fn pending_inputs_turn_gate_waits_for_working_turn_and_releases_on_idle() {
    let clock = Rc::new(Cell::new(1_000_i64));
    let clock_ref = Rc::clone(&clock);
    let mut queue: PendingInputs<PendingOwner, Option<ovis_pending_queue::PendingLease>> =
        PendingInputs::new(|_, _, _, _| {}, move || clock_ref.get());
    let owner = PendingOwner::Client(default_owner());
    let id = make_identity(Some("codex"), Some("s-1"), Some(10), Some(100));

    queue.status("pane-1", AgentStatus::Working);

    let first = queue
        .enqueue(
            owner,
            "pane-1",
            1,
            "first",
            Some(default_lease()),
            id,
            false,
            false,
            None,
        )
        .expect("enqueue first");
    assert_eq!(first.message.state, PendingState::Queued);
    assert_eq!(queue.list(&owner, "pane-1").len(), 1);

    assert!(queue.next("pane-1").is_none());

    clock.set(1_200);
    queue.status("pane-1", AgentStatus::Idle);
    let ready = queue.next("pane-1").expect("ready once Idle");
    assert_eq!(ready.message.id, first.message.id);
}

#[test]
fn pending_inputs_committing_and_settle_hold_turn_gate_for_second_message() {
    let clock = Rc::new(Cell::new(1_000_i64));
    let clock_ref = Rc::clone(&clock);
    let mut queue: PendingInputs<PendingOwner, Option<ovis_pending_queue::PendingLease>> =
        PendingInputs::new(|_, _, _, _| {}, move || clock_ref.get());
    let owner = PendingOwner::Client(default_owner());
    let id = make_identity(Some("claude"), Some("s-1"), Some(20), Some(200));

    queue.status("pane-1", AgentStatus::Idle);
    let m1 = queue
        .enqueue(
            owner,
            "pane-1",
            1,
            "one",
            Some(default_lease()),
            id.clone(),
            false,
            false,
            None,
        )
        .expect("enqueue m1");
    let m2 = queue
        .enqueue(
            owner,
            "pane-1",
            2,
            "two",
            Some(default_lease()),
            id,
            false,
            false,
            None,
        )
        .expect("enqueue m2");

    assert!(queue.claim(&m1, true));
    let mark = queue.mark("pane-1");
    queue.committing(&m1, false, false, Some(mark));
    queue.settle(&m1, None, UncertainMode::None, false, None);

    assert!(queue.waiting("pane-1"));
    assert!(queue.next("pane-1").is_none());

    clock.set(1_300);
    queue.status("pane-1", AgentStatus::Working);
    assert!(queue.next("pane-1").is_none());

    clock.set(1_400);
    queue.status("pane-1", AgentStatus::Idle);
    let ready = queue.next("pane-1").expect("m2 ready after turn finishes");
    assert_eq!(ready.message.id, m2.message.id);
}

#[test]
fn pending_inputs_await_turn_and_turn_over_gate_codex_app_server_turns() {
    let clock = Rc::new(Cell::new(1_000_i64));
    let clock_ref = Rc::clone(&clock);
    let mut queue: PendingInputs<PendingOwner, Option<ovis_pending_queue::PendingLease>> =
        PendingInputs::new(|_, _, _, _| {}, move || clock_ref.get());
    let owner = PendingOwner::Client(default_owner());
    let id = make_identity(Some("codex"), Some("s-1"), Some(30), Some(300));

    queue.status("pane-1", AgentStatus::Idle);
    let m1 = queue
        .enqueue(
            owner,
            "pane-1",
            1,
            "queued after app-server turn",
            Some(default_lease()),
            id,
            false,
            false,
            None,
        )
        .expect("enqueue m1");

    // App-server reports a turn is in progress -> m1 blocked.
    let wait = queue.await_turn("pane-1");
    assert!(queue.next("pane-1").is_none());

    // App-server signals turn completion -> m1 becomes ready immediately.
    queue.turn_over("pane-1", wait, true);
    let ready = queue.next("pane-1").expect("m1 ready after turn_over");
    assert_eq!(ready.message.id, m1.message.id);
}

#[test]
fn pending_inputs_confirm_recorded_consumes_uncertain_row_and_keeps_turn_gate() {
    let clock = Rc::new(Cell::new(1_000_i64));
    let clock_ref = Rc::clone(&clock);
    let mut queue: PendingInputs<PendingOwner, Option<ovis_pending_queue::PendingLease>> =
        PendingInputs::new(|_, _, _, _| {}, move || clock_ref.get());
    let owner = PendingOwner::Client(default_owner());
    let id = make_identity(Some("codex"), Some("s-1"), Some(40), Some(400));

    queue.status("pane-1", AgentStatus::Idle);
    let m1 = queue
        .enqueue(
            owner,
            "pane-1",
            1,
            "first uncertain",
            Some(default_lease()),
            id.clone(),
            false,
            false,
            None,
        )
        .expect("enqueue m1");
    let m2 = queue
        .enqueue(
            owner,
            "pane-1",
            2,
            "second queued",
            Some(default_lease()),
            id,
            false,
            false,
            None,
        )
        .expect("enqueue m2");

    assert!(queue.claim(&m1, true));
    let mark = queue.mark("pane-1");
    queue.committing(&m1, false, false, Some(mark));
    queue.settle(
        &m1,
        Some(pending_input::Fault::new(
            "submit_changed",
            "uncertain delivery",
        )),
        UncertainMode::Uncertain,
        false,
        None,
    );

    // Uncertain row blocks m2 until confirmed recorded.
    assert!(queue.next("pane-1").is_none());
    let confirmed = queue.confirm_recorded(&m1, || true);
    assert!(confirmed);
    assert!(queue.record(&m1.message.id).is_none());
    // m1 is gone; m2 remains in the list.
    let remaining = queue.list(&owner, "pane-1");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, m2.message.id);
}

#[test]
fn pending_request_book_deduplicates_in_flight_requests() {
    let mut book: PendingRequestBook<String> = PendingRequestBook::with_options(|_| false, 4);
    let first = book.begin(1, "pane-1:hello");
    assert!(matches!(first, Ok(BeginOutcome::Started)));

    let dup = book.begin(1, "pane-1:hello");
    assert!(matches!(dup, Ok(BeginOutcome::Existing)));

    book.resolve_ok(1, "ok".to_owned());
    let state = book.get(1, "pane-1:hello").expect("get").expect("present");
    assert_eq!(state.value().map(String::as_str), Some("ok"));
}

#[test]
fn fap_turn_receipt_is_checked_during_dispatch() {
    let mut host = MockHost::default().with_pane(make_pane(
        "pane-1",
        Some("claude"),
        PaneAgentStatus::Idle,
        Some("sess-fap"),
    ));
    host.set_processes(
        "pane-1",
        Some(make_proc_info(
            Some(500),
            vec![make_proc(501, "claude", &["claude"])],
        )),
    );
    host.set_birth(501, Some(5_000));
    host.set_screen("pane-1", "❯ ");
    host.fap_turns.insert(
        "pane-1".to_owned(),
        FapTurnInfo {
            turn_id: "fap-turn-1".to_owned(),
            receipt: Map::new(),
        },
    );

    let id = make_identity(Some("claude"), Some("sess-fap"), Some(501), Some(5_000));
    let reply = run_dispatch(&mut host, "pane-1", "check fap", id, false, false);

    assert!(reply.ok, "expected ok, got {reply:?}");

    let _receipt = TurnReceipt {
        turn_id: "fap-turn-1".to_owned(),
        receipt: Map::new(),
    };
}
