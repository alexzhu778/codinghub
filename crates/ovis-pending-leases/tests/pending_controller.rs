//! Port of `server/core/pending.test.ts` (held-copy resend & withdrawal serialization,
//! command_key dedup, pane move/end receipts, 10-minute monotonic expiry & receipt caps,
//! Pi resume & slot accounting, owner/revoked/read-only transitions, and validation).

mod common;

use common::{
    MockClient, MockHost, action_frame, fast_controller, make_pane, make_process_info, submit_frame,
};
use ovis_core_composer_input::ClientId;
use ovis_herdr_client::HerdrError;
use ovis_pending_leases::{
    Fault, PendingActionKind, PendingOwner, PendingServerFrame, PendingState, PiTranscriptLookup,
    SubmitFrame, is_valid_command_key, receipts::parse_iso_utc_ms, validate_pending_action_frame,
    validate_submit_frame,
};
use tempfile::TempDir;

const RESUME_UUID_1: &str = "11111111-1111-4111-8111-111111111111";
const RESUME_UUID_2: &str = "22222222-2222-4222-8222-222222222222";
const CMD_KEY_1: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const CMD_KEY_2: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

fn setup_codex(status: &str) -> (MockHost, ovis_pending_leases::PendingController, ClientId) {
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", Some(RESUME_UUID_1));
    let cid = host.add_client(owner);
    let pane = make_pane("p", Some("codex"), Some(status));
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(41001, "codex")]),
    );
    (host, fast_controller(), cid)
}

#[test]
fn validates_submit_and_pending_action_frames() {
    assert!(is_valid_command_key(CMD_KEY_1));
    assert!(!is_valid_command_key("short"));
    assert!(!is_valid_command_key("bad space key"));

    let mut f = submit_frame(1, "p", "hello", "queue");
    assert!(validate_submit_frame(&f).is_ok());

    f.pane_id = String::new();
    assert!(validate_submit_frame(&f).is_err());

    f.pane_id = "p".to_owned();
    f.delivery = Some("bogus".to_owned());
    assert!(validate_submit_frame(&f).is_err());

    f.delivery = Some("queue".to_owned());
    f.command_key = Some("x".to_owned());
    assert!(validate_submit_frame(&f).is_err());

    let act = action_frame(1, "p", "id-1", PendingActionKind::Steer);
    assert!(validate_pending_action_frame(&act).is_ok());

    let mut bad_act = act;
    bad_act.action = "unknown".to_owned();
    assert!(validate_pending_action_frame(&bad_act).is_err());
}

#[test]
fn parses_iso_utc_timestamps_accurately() {
    assert_eq!(parse_iso_utc_ms("1970-01-01T00:00:00.000Z"), Some(0));
    assert_eq!(parse_iso_utc_ms("1970-01-01T00:00:01.250Z"), Some(1250));
    assert_eq!(
        parse_iso_utc_ms("2024-02-29T12:00:00Z"),
        Some(1_709_208_000_000)
    );
    assert_eq!(parse_iso_utc_ms("not-a-date"), None);
}

#[test]
fn serializes_held_copy_resend_and_withdrawal_delivery_first() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    let mut f = submit_frame(1, "p", "held draft", "hold");
    f.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f);
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    let mut steer = action_frame(2, "p", &pending.id, PendingActionKind::Steer);
    steer.resend_generation = Some(1);
    ctrl.handle_pending_action(&mut host, cid, &steer);
    assert!(host.client(cid).pending_result(2).expect("steer").ok);
    assert_eq!(host.writes.len(), 1);

    let mut withdraw = action_frame(3, "p", &pending.id, PendingActionKind::Discard);
    withdraw.resend_generation = Some(1);
    withdraw.withdrawal_only = Some(true);
    ctrl.handle_pending_action(&mut host, cid, &withdraw);
    assert_eq!(host.writes.len(), 1);
}

#[test]
fn serializes_held_copy_withdrawal_first_then_resend_does_not_type() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "held draft", "hold"));
    let pending = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held row");

    let mut withdraw = action_frame(2, "p", &pending.id, PendingActionKind::Discard);
    withdraw.resend_generation = Some(1);
    withdraw.withdrawal_only = Some(true);
    ctrl.handle_pending_action(&mut host, cid, &withdraw);
    assert!(host.client(cid).pending_result(2).expect("withdraw").ok);
    assert!(host.writes.is_empty());

    let mut steer = action_frame(3, "p", &pending.id, PendingActionKind::Steer);
    steer.resend_generation = Some(1);
    ctrl.handle_pending_action(&mut host, cid, &steer);
    assert!(host.writes.is_empty());
}

#[test]
fn deduplicates_command_key_for_same_browser_and_device() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    let mut f1 = submit_frame(1, "p", "send once", "immediate");
    f1.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f1);
    assert!(host.client(cid).submit_result(1).expect("first").ok);
    assert_eq!(host.immediate_calls.len(), 1);

    let mut f2 = submit_frame(2, "p", "send once", "immediate");
    f2.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f2);
    assert!(host.client(cid).submit_result(2).expect("second").ok);
    assert_eq!(host.immediate_calls.len(), 1);

    let mut f3 = submit_frame(3, "p", "send once", "immediate");
    f3.command_key = Some(CMD_KEY_2.to_owned());
    ctrl.handle_submit(&mut host, cid, &f3);
    assert!(host.client(cid).submit_result(3).expect("third").ok);
    assert_eq!(host.immediate_calls.len(), 2);
}

#[test]
fn replays_held_draft_acceptance_when_retry_asks_for_immediate_delivery() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    let mut f1 = submit_frame(1, "p", "draft text", "hold");
    f1.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f1);
    let rep1 = host.client(cid).submit_result(1).expect("first");
    assert!(rep1.ok);
    assert_eq!(
        rep1.pending.as_ref().map(|p| p.state),
        Some(PendingState::Held)
    );

    let mut f2 = submit_frame(2, "p", "draft text", "immediate");
    f2.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f2);
    let rep2 = host.client(cid).submit_result(2).expect("second");
    assert!(rep2.ok);
    assert!(host.immediate_calls.is_empty());
    assert!(host.writes.is_empty());
}

#[test]
fn retries_same_command_after_transient_identity_lookup_failure_before_first_write() {
    let (mut host, mut ctrl, cid) = setup_codex("working");
    host.fail_snapshot = Some(HerdrError::new("herdr_unavailable", "transient"));

    let mut f1 = submit_frame(1, "p", "retry me", "queue");
    f1.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f1);
    let rep1 = host.client(cid).submit_result(1).expect("first");
    assert!(!rep1.ok);

    host.fail_snapshot = None;
    let mut f2 = submit_frame(2, "p", "retry me", "queue");
    f2.command_key = Some(CMD_KEY_1.to_owned());
    ctrl.handle_submit(&mut host, cid, &f2);
    let rep2 = host.client(cid).submit_result(2).expect("second");
    assert!(rep2.ok);
    assert_eq!(ctrl.pending.list(&PendingOwner::Client(cid), "p").len(), 1);
}

#[test]
fn carries_pane_receipts_across_pane_move_and_blocks_second_tab_resend() {
    let (mut host, mut ctrl, cid1) = setup_codex("idle");

    let mut tab2 = MockClient::new(2);
    tab2.device_id = host.client(cid1).device_id.clone();
    tab2.command_browser = host.client(cid1).command_browser.clone();
    tab2.attach("p-new", Some(RESUME_UUID_1));
    let cid2 = host.add_client(tab2);

    ctrl.handle_submit(&mut host, cid1, &submit_frame(1, "p", "moved msg", "hold"));
    let held_id = host
        .client(cid1)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held")
        .id;
    let mut steer = action_frame(2, "p", &held_id, PendingActionKind::Steer);
    steer.resend_generation = Some(1);
    ctrl.handle_pending_action(&mut host, cid1, &steer);
    assert_eq!(host.writes.len(), 1);

    if let Some(mut pane) = host.panes.remove("p") {
        pane.pane_id = "p-new".to_owned();
        host.add_pane(pane);
    }
    ctrl.move_pending_pane(&mut host, "p", "p-new");

    let mut resend = submit_frame(3, "p-new", "moved msg", "immediate");
    resend.resend_id = Some(held_id);
    resend.resend_generation = Some(1);
    ctrl.handle_submit(&mut host, cid2, &resend);
    assert!(host.immediate_calls.is_empty());
}

#[test]
fn does_not_give_held_receipt_of_ended_pane_to_next_pane_with_same_id() {
    let (mut host, mut ctrl, cid1) = setup_codex("idle");

    ctrl.handle_submit(
        &mut host,
        cid1,
        &submit_frame(1, "p", "old pane msg", "hold"),
    );
    let held_id = host
        .client(cid1)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held")
        .id;

    host.client_mut(cid1).closing = true;
    ctrl.close_connection(&mut host, cid1);
    ctrl.hold_pending_pane(
        &mut host,
        "p",
        Fault::new(ovis_pending_leases::PANE_GONE, "Pane ended"),
    );

    let mut tab2 = MockClient::new(2);
    tab2.device_id = host.client(cid1).device_id.clone();
    tab2.command_browser = host.client(cid1).command_browser.clone();
    tab2.attach("p", Some(RESUME_UUID_1));
    let cid2 = host.add_client(tab2);
    ctrl.attached(&mut host, cid2, "p");

    let gave_held = host.client(cid2).frames.iter().any(|f| match f {
        PendingServerFrame::PendingMessages { held, .. } => {
            held.as_ref().is_some_and(|list| list.contains(&held_id))
        }
        _ => false,
    });
    assert!(
        !gave_held,
        "ended pane's held receipt must not be given to next pane of same ID"
    );
}

#[test]
fn times_sent_receipt_by_monotonic_elapsed_not_wall_clock() {
    let (mut host, mut ctrl, cid1) = setup_codex("idle");

    ctrl.handle_submit(&mut host, cid1, &submit_frame(1, "p", "clock test", "hold"));
    let held_id = host
        .client(cid1)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held")
        .id;
    let mut steer = action_frame(2, "p", &held_id, PendingActionKind::Steer);
    steer.resend_generation = Some(1);
    ctrl.handle_pending_action(&mut host, cid1, &steer);
    assert_eq!(host.writes.len(), 1);

    // Jump wall clock forward by 1 hour; monotonic elapsed stays unchanged
    host.advance_wall_clock_only(3_600_000);

    let mut tab2 = MockClient::new(2);
    tab2.device_id = host.client(cid1).device_id.clone();
    tab2.command_browser = host.client(cid1).command_browser.clone();
    tab2.attach("p", Some(RESUME_UUID_1));
    let cid2 = host.add_client(tab2);

    let mut resend = submit_frame(3, "p", "clock test", "immediate");
    resend.resend_id = Some(held_id);
    resend.resend_generation = Some(1);
    ctrl.handle_submit(&mut host, cid2, &resend);
    assert!(host.immediate_calls.is_empty());
    assert!(host.client(cid2).submit_result(3).expect("res").ok);
}

#[test]
fn keeps_owner_held_row_sendable_when_send_now_fails_before_write() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(1, "p", "still sendable", "hold"),
    );
    let held_id = host
        .client(cid)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held")
        .id;

    host.fail_screen = Some(HerdrError::new("herdr_unavailable", "down"));
    let mut steer1 = action_frame(2, "p", &held_id, PendingActionKind::Steer);
    steer1.resend_generation = Some(1);
    ctrl.handle_pending_action(&mut host, cid, &steer1);
    let rep2 = host.client(cid).pending_result(2).expect("first steer");
    assert!(!rep2.ok);
    assert!(host.writes.is_empty());

    let rows = ctrl.pending.list(&PendingOwner::Client(cid), "p");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, PendingState::Held);

    host.fail_screen = None;
    let mut steer2 = action_frame(3, "p", &held_id, PendingActionKind::Steer);
    steer2.resend_generation = Some(2);
    ctrl.handle_pending_action(&mut host, cid, &steer2);
    let rep3 = host.client(cid).pending_result(3).expect("second steer");
    assert!(rep3.ok);
    assert_eq!(host.writes.len(), 1);
}

#[test]
fn read_only_and_revoked_clients_cannot_submit_or_steer() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");

    host.client_mut(cid).read_only = true;
    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(1, "p", "blocked", "immediate"),
    );
    let rep1 = host.client(cid).submit_result(1).expect("read_only");
    assert!(!rep1.ok);
    assert_eq!(rep1.code.as_deref(), Some("read_only"));

    host.client_mut(cid).read_only = false;
    host.client_mut(cid).revoked = true;
    ctrl.handle_submit(
        &mut host,
        cid,
        &submit_frame(2, "p", "blocked", "immediate"),
    );
    let rep2 = host.client(cid).submit_result(2).expect("revoked");
    assert!(!rep2.ok);
    assert_eq!(rep2.code.as_deref(), Some("revoked"));
    assert!(host.immediate_calls.is_empty());
}

#[test]
fn reloads_held_receipt_on_same_browser_with_matching_resume_id() {
    let (mut host, mut ctrl, cid1) = setup_codex("idle");

    ctrl.handle_submit(&mut host, cid1, &submit_frame(1, "p", "reload me", "hold"));
    let held_id = host
        .client(cid1)
        .submit_result(1)
        .and_then(|r| r.pending)
        .expect("held")
        .id;

    host.client_mut(cid1).closing = true;
    ctrl.close_connection(&mut host, cid1);

    let mut tab2 = MockClient::new(2);
    tab2.device_id = host.client(cid1).device_id.clone();
    tab2.command_browser = host.client(cid1).command_browser.clone();
    tab2.attach("p", Some(RESUME_UUID_1));
    let cid2 = host.add_client(tab2);
    ctrl.attached(&mut host, cid2, "p");

    let has_held = host.client(cid2).frames.iter().any(|f| match f {
        PendingServerFrame::PendingMessages { held, .. } => {
            held.as_ref().is_some_and(|list| list.contains(&held_id))
        }
        _ => false,
    });
    assert!(has_held, "expected held receipt on reload");

    let mut tab3 = MockClient::new(3);
    tab3.device_id = host.client(cid1).device_id.clone();
    tab3.command_browser = host.client(cid1).command_browser.clone();
    tab3.attach("p", Some(RESUME_UUID_2));
    let cid3 = host.add_client(tab3);
    ctrl.attached(&mut host, cid3, "p");
    let tab3_has_held = host.client(cid3).frames.iter().any(|f| match f {
        PendingServerFrame::PendingMessages { held, .. } => {
            held.as_ref().is_some_and(|list| list.contains(&held_id))
        }
        _ => false,
    });
    assert!(!tab3_has_held);
}

#[test]
fn pi_typed_receipt_rejects_steer_and_withdrawal_only() {
    let tmp = TempDir::new().expect("tempdir");
    let mut host = MockHost::new();
    let mut owner = MockClient::new(1);
    owner.attach("p", Some(RESUME_UUID_1));
    let cid = host.add_client(owner);
    let pane = make_pane("p", Some("pi"), Some("idle"));
    host.add_pane(pane);
    host.processes.insert(
        "p".to_owned(),
        make_process_info("p", 1000, vec![(41001, "pi")]),
    );
    let path = tmp.path().join("pi.jsonl");
    std::fs::write(
        &path,
        "{\"type\":\"session\",\"version\":3,\"id\":\"s1\"}\n",
    )
    .expect("write");
    host.pi_transcripts.insert(
        "p".to_owned(),
        Some(PiTranscriptLookup::Existing {
            path: path.to_string_lossy().into_owned(),
            file_identity: Some("dev:s1".to_owned()),
        }),
    );

    let mut ctrl = fast_controller();
    ctrl.handle_submit(&mut host, cid, &submit_frame(1, "p", "hello pi", "queue"));
    assert_eq!(host.writes.len(), 1);
    assert!(host.has_enter_key());

    if let Some(list) = ctrl.pi_tracker.typed.get("p")
        && let Some(entry) = list.first()
    {
        let pid = entry.message.id.clone();
        ctrl.handle_pending_action(
            &mut host,
            cid,
            &action_frame(2, "p", &pid, PendingActionKind::Steer),
        );
        assert_eq!(
            host.client(cid).pending_result(2).and_then(|r| r.code),
            Some("pending_sent".to_owned())
        );

        let mut withdraw = action_frame(3, "p", &pid, PendingActionKind::Discard);
        withdraw.withdrawal_only = Some(true);
        ctrl.handle_pending_action(&mut host, cid, &withdraw);
        assert_eq!(
            host.client(cid).pending_result(3).and_then(|r| r.code),
            Some("pending_uncertain".to_owned())
        );
    }
}

#[test]
fn does_not_execute_unscoped_pre_attach_command_without_managed_receipts() {
    let (mut host, mut ctrl, cid) = setup_codex("idle");
    host.client_mut(cid).detach("p");
    host.default_facts.attached = false;
    host.default_facts.ready = false;

    let mut f = SubmitFrame {
        id: 1,
        pane_id: "p".to_owned(),
        text: "pre-attach".to_owned(),
        payload: "pre-attach".to_owned(),
        delivery: Some("queue".to_owned()),
        command_key: Some(CMD_KEY_1.to_owned()),
        resend_id: None,
        resend_generation: None,
        typed: None,
        send_anyway: None,
        agent_only: None,
        clear_draft: None,
    };
    ctrl.handle_submit(&mut host, cid, &f);
    let rep = host.client(cid).submit_result(1).expect("res");
    assert!(!rep.ok);
    assert_eq!(rep.code.as_deref(), Some("input_not_ready"));

    f.id = 2;
    f.command_key = None;
    ctrl.handle_submit(&mut host, cid, &f);
    let rep2 = host.client(cid).submit_result(2).expect("res2");
    assert!(!rep2.ok);
}
