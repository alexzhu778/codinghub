//! Port of `ovis/server/conversation-push.contract.test.ts`.
//!
//! Verifies attached/detached `conversation-watch` lifecycle, validation errors,
//! detached watch cap (`MAX_DETACHED_WATCHES = 32`), shared monitor reference
//! counting, scoped `conversation-changed` and `conversation-delta` delivery,
//! and post-`stop()` non-revival guarantees.

use ovis_conv_dispatcher::{
    ConvDispatcherError, ConversationDeltaEvent, ConversationWatchCoordinator,
    ConversationWatchRequest, DeltaKind, MAX_DETACHED_WATCHES, PushFrame,
};
use serde_json::json;

#[test]
fn terminal_only_client_never_receives_conversation_push_or_starts_monitor() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.attach(1, "pane-1");

    assert_eq!(coord.monitor_size("pane-1"), 0);
    coord.notify_change("pane-1", "sig-1");
    assert!(coord.drain_frames(1).is_empty());
}

#[test]
fn attached_watch_starts_monitor_delivers_changes_and_stops_on_disable() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.attach(1, "pane-1");

    coord
        .handle_watch_json(1, &json!({ "pane_id": "pane-1", "enabled": true }))
        .expect("watch should succeed");
    assert_eq!(coord.monitor_size("pane-1"), 1);

    let initial = coord.drain_frames(1);
    assert_eq!(initial.len(), 1);
    assert!(matches!(
        &initial[0],
        PushFrame::ConversationChanged { pane_id, .. } if pane_id == "pane-1"
    ));

    coord.notify_change("pane-1", "sig-2");
    let frames = coord.drain_frames(1);
    assert_eq!(
        frames,
        vec![PushFrame::ConversationChanged {
            pane_id: "pane-1".to_string(),
            signature: "sig-2".to_string(),
        }]
    );

    coord
        .handle_watch_json(1, &json!({ "pane_id": "pane-1", "enabled": false }))
        .expect("unwatch should succeed");
    assert_eq!(coord.monitor_size("pane-1"), 0);

    coord.notify_change("pane-1", "sig-3");
    assert!(coord.drain_frames(1).is_empty());
}

#[test]
fn attached_watch_requires_prior_attach_and_emits_not_attached_error() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);

    let err = coord
        .handle_watch_json(1, &json!({ "pane_id": "pane-1", "enabled": true }))
        .expect_err("unattached watch must fail");
    assert!(matches!(err, ConvDispatcherError::NotAttached(ref p) if p == "pane-1"));
    assert_eq!(coord.monitor_size("pane-1"), 0);
    assert_eq!(
        coord.drain_frames(1),
        vec![PushFrame::Error {
            code: "not_attached".to_string(),
        }]
    );
}

#[test]
fn malformed_watch_payloads_emit_invalid_conversation_watch_without_crashing() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.attach(1, "pane-1");

    let bad_payloads = [
        json!(null),
        json!("pane-1"),
        json!({ "enabled": true }),
        json!({ "pane_id": "", "enabled": true }),
        json!({ "pane_id": "   \t\n", "enabled": true }),
        json!({ "pane_id": "pane-1" }),
        json!({ "pane_id": "pane-1", "enabled": "yes" }),
        json!({ "pane_id": "pane-1", "enabled": true, "detached": "no" }),
    ];

    for payload in bad_payloads {
        let err = coord
            .handle_watch_json(1, &payload)
            .expect_err("malformed watch must error");
        assert!(matches!(err, ConvDispatcherError::InvalidWatch(_)));
        let inbox = coord.drain_frames(1);
        assert_eq!(
            inbox,
            vec![PushFrame::Error {
                code: "invalid_conversation_watch".to_string(),
            }]
        );
    }

    // Client remains usable after malformed payloads.
    coord
        .handle_watch_json(1, &json!({ "pane_id": "pane-1", "enabled": true }))
        .expect("valid watch after bad payloads should succeed");
    assert_eq!(coord.monitor_size("pane-1"), 1);
}

#[test]
fn detached_watch_works_without_attach_and_enforces_limit_of_32() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);

    for i in 0..MAX_DETACHED_WATCHES {
        let pane = format!("pane-{i}");
        coord
            .handle_watch(
                1,
                ConversationWatchRequest {
                    pane_id: pane.clone(),
                    enabled: true,
                    detached: true,
                },
            )
            .expect("detached watch within cap");
        assert_eq!(coord.monitor_size(&pane), 1);
    }
    let _ = coord.drain_frames(1);

    // Re-enabling an already-watched detached pane is idempotent and does not hit the cap.
    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-0".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect("re-enabling existing detached watch is idempotent");
    let _ = coord.drain_frames(1);

    // The 33rd distinct detached watch must fail with too_many_conversation_watches.
    let err = coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-overflow".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect_err("33rd detached watch must fail");
    assert!(matches!(
        err,
        ConvDispatcherError::TooManyWatches {
            limit: MAX_DETACHED_WATCHES
        }
    ));
    assert_eq!(coord.monitor_size("pane-overflow"), 0);
    assert_eq!(
        coord.drain_frames(1),
        vec![PushFrame::Error {
            code: "too_many_conversation_watches".to_string(),
        }]
    );

    // Disabling one detached watch frees a slot.
    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-0".to_string(),
                enabled: false,
                detached: true,
            },
        )
        .expect("disable detached watch");
    assert_eq!(coord.monitor_size("pane-0"), 0);

    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-overflow".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect("slot freed for new detached watch");
    assert_eq!(coord.monitor_size("pane-overflow"), 1);
}

#[test]
fn shared_monitor_reference_counting_across_attached_and_detached_clients() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.connect(2);
    coord.connect(3); // terminal-only

    coord.attach(1, "pane-shared");
    coord.attach(3, "pane-shared");

    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-shared".to_string(),
                enabled: true,
                detached: false,
            },
        )
        .expect("client 1 attached watch");
    coord
        .handle_watch(
            2,
            ConversationWatchRequest {
                pane_id: "pane-shared".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect("client 2 detached watch");

    // Still a single shared monitor.
    assert_eq!(coord.monitor_size("pane-shared"), 1);
    let _ = coord.drain_frames(1);
    let _ = coord.drain_frames(2);

    coord.notify_change("pane-shared", "sig-shared");
    assert_eq!(coord.drain_frames(1).len(), 1);
    assert_eq!(coord.drain_frames(2).len(), 1);
    assert!(coord.drain_frames(3).is_empty());

    // Detaching client 1 keeps monitor alive because client 2 still watches detached.
    coord.detach(1, "pane-shared");
    assert_eq!(coord.monitor_size("pane-shared"), 1);

    // Disconnecting client 2 drops the shared monitor to 0.
    coord.disconnect(2);
    assert_eq!(coord.monitor_size("pane-shared"), 0);
}

#[test]
fn pane_exit_tears_down_attached_and_detached_monitors() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.connect(2);
    coord.attach(1, "pane-exit");
    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-exit".to_string(),
                enabled: true,
                detached: false,
            },
        )
        .expect("attached watch");
    coord
        .handle_watch(
            2,
            ConversationWatchRequest {
                pane_id: "pane-exit".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect("detached watch");
    assert_eq!(coord.monitor_size("pane-exit"), 1);

    coord.on_pane_exit("pane-exit");
    // Attached watch is cleared on pane exit; client 2's detached watch remains until disabled/disconnected.
    assert!(!coord.is_watching(1, "pane-exit"));
    assert!(coord.is_watching(2, "pane-exit"));
    assert_eq!(coord.monitor_size("pane-exit"), 1);
    coord.disconnect(2);
    assert_eq!(coord.monitor_size("pane-exit"), 0);
}

#[test]
fn coalesced_live_deltas_reach_only_watching_clients() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.connect(2);
    coord.attach(1, "pane-live");
    coord.attach(2, "pane-live");

    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-live".to_string(),
                enabled: true,
                detached: false,
            },
        )
        .expect("client 1 watches");
    let _ = coord.drain_frames(1);

    coord.publish_delta(
        "pane-live",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Hello ".to_string(),
            item_id: Some("t1".to_string()),
        },
    );
    coord.publish_delta(
        "pane-live",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "world".to_string(),
            item_id: Some("t1".to_string()),
        },
    );
    coord.tick_deltas(200);

    let frames1 = coord.drain_frames(1);
    assert!(
        frames1
            .iter()
            .any(|f| matches!(f, PushFrame::ConversationDelta(msg) if msg.pane_id == "pane-live")),
        "watching client must receive coalesced conversation-delta"
    );
    assert!(
        coord.drain_frames(2).is_empty(),
        "terminal-only client must never receive conversation-delta"
    );
}

#[test]
fn stop_prevents_monitor_revival_and_suppresses_notifications() {
    let mut coord = ConversationWatchCoordinator::new();
    coord.connect(1);
    coord.attach(1, "pane-stop");
    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-stop".to_string(),
                enabled: true,
                detached: false,
            },
        )
        .expect("watch before stop");
    assert_eq!(coord.monitor_size("pane-stop"), 1);
    let _ = coord.drain_frames(1);

    coord.stop();
    assert!(coord.is_stopped());
    assert_eq!(coord.monitor_size("pane-stop"), 0);

    // Subsequent watch / notify / delta calls after stop must not revive monitors.
    coord
        .handle_watch(
            1,
            ConversationWatchRequest {
                pane_id: "pane-stop".to_string(),
                enabled: true,
                detached: true,
            },
        )
        .expect("watch after stop is a no-op");
    assert_eq!(coord.monitor_size("pane-stop"), 0);

    coord.notify_change("pane-stop", "sig-after-stop");
    coord.publish_delta(
        "pane-stop",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "nope".to_string(),
            item_id: Some("t1".to_string()),
        },
    );
    coord.tick_deltas(1000);
    assert!(coord.drain_frames(1).is_empty());
}
