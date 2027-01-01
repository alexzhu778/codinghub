//! Port of `ovis/server/conversation-delta.test.ts` plus `compute_turn_deltas` tests.

use std::cell::RefCell;
use std::rc::Rc;

use ovis_conv_pagination::{
    CONVERSATION_DELTA_COALESCE_MS, ConversationDeltaCoalescer, ConversationDeltaEvent,
    ConversationDeltaHub, ConversationDeltaMessage, ConversationTurn, DeltaKind, TurnRole,
    compute_turn_deltas,
};
use serde_json::json;

#[test]
fn coalesces_rapid_same_kind_deltas_into_one_frame_after_coalesce_window() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| sink.borrow_mut().push(frame));

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Hello".to_string(),
            item_id: None,
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: ", ".to_string(),
            item_id: None,
        },
        10,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "world!".to_string(),
            item_id: None,
        },
        20,
    );
    assert!(frames.borrow().is_empty());

    coalescer.tick(CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_string(),
            DeltaKind::Text,
            "Hello, world!".to_string(),
            None,
        )]
    );
}

#[test]
fn preserves_order_by_flushing_immediately_when_kind_or_item_id_changes() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| sink.borrow_mut().push(frame));

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Thinking,
            delta: "Checking files...".to_string(),
            item_id: Some("r1".to_string()),
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Done.".to_string(),
            item_id: Some("m1".to_string()),
        },
        5,
    );
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_string(),
            DeltaKind::Thinking,
            "Checking files...".to_string(),
            Some("r1".to_string()),
        )]
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: " Second block.".to_string(),
            item_id: Some("m2".to_string()),
        },
        10,
    );
    assert_eq!(
        *frames.borrow(),
        vec![
            ConversationDeltaMessage::delta(
                "p1".to_string(),
                DeltaKind::Thinking,
                "Checking files...".to_string(),
                Some("r1".to_string()),
            ),
            ConversationDeltaMessage::delta(
                "p1".to_string(),
                DeltaKind::Text,
                "Done.".to_string(),
                Some("m1".to_string()),
            ),
        ]
    );

    coalescer.tick(10 + CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        frames.borrow()[2],
        ConversationDeltaMessage::delta(
            "p1".to_string(),
            DeltaKind::Text,
            " Second block.".to_string(),
            Some("m2".to_string()),
        )
    );
}

#[test]
fn flushes_trailing_buffered_tokens_before_final_reset_but_drops_stale_on_non_final_reset() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| sink.borrow_mut().push(frame));

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Final words.".to_string(),
            item_id: None,
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Reset {
            kind: None,
            is_final: true,
        },
        5,
    );
    assert_eq!(
        *frames.borrow(),
        vec![
            ConversationDeltaMessage::delta(
                "p1".to_string(),
                DeltaKind::Text,
                "Final words.".to_string(),
                None,
            ),
            ConversationDeltaMessage::reset("p1".to_string(), None, true),
        ]
    );

    frames.borrow_mut().clear();
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Stale words from cancelled turn".to_string(),
            item_id: None,
        },
        10,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        },
        15,
    );
    coalescer.tick(15 + CONVERSATION_DELTA_COALESCE_MS * 2);
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::reset(
            "p1".to_string(),
            None,
            false
        )]
    );
}

#[test]
fn flushes_immediately_when_burst_hits_max_bytes_and_drops_pending_on_stop() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::with_options(
        move |frame| sink.borrow_mut().push(frame),
        40,
        16,
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "0123456789".to_string(),
            item_id: None,
        },
        0,
    );
    assert!(frames.borrow().is_empty());

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "abcdef".to_string(),
            item_id: None,
        },
        10,
    );
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_string(),
            DeltaKind::Text,
            "0123456789abcdef".to_string(),
            None,
        )]
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "later".to_string(),
            item_id: None,
        },
        20,
    );
    coalescer.stop();
    coalescer.tick(200);
    assert_eq!(frames.borrow().len(), 1);
}

#[test]
fn broadcasts_through_hub_only_while_listeners_are_registered() {
    let mut hub = ConversationDeltaHub::new();
    let received: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));

    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "ignored-without-listeners".to_string(),
            item_id: None,
        },
        0,
    );

    let sink = Rc::clone(&received);
    let id = hub.on_conversation_delta(move |frame| sink.borrow_mut().push(frame.clone()));

    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "live ".to_string(),
            item_id: None,
        },
        10,
    );
    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "chunk".to_string(),
            item_id: None,
        },
        20,
    );
    hub.tick(10 + CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        *received.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_string(),
            DeltaKind::Text,
            "live chunk".to_string(),
            None,
        )]
    );

    hub.off(id);
    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "after-unsubscribe".to_string(),
            item_id: None,
        },
        100,
    );
    hub.tick(100 + CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(received.borrow().len(), 1);
}

#[test]
fn compute_turn_deltas_tracks_appended_text_thinking_and_resets() {
    let t1 = vec![
        ConversationTurn {
            role: TurnRole::User,
            parts: vec![json!({"kind": "text", "text": "hi"})],
            ts: None,
            end_ts: None,
            text_rows: None,
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            parts: vec![json!({"kind": "thinking", "text": "plan"})],
            ts: None,
            end_ts: None,
            text_rows: None,
        },
    ];
    let t2 = vec![
        ConversationTurn {
            role: TurnRole::User,
            parts: vec![json!({"kind": "text", "text": "hi"})],
            ts: None,
            end_ts: None,
            text_rows: None,
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            parts: vec![
                json!({"kind": "thinking", "text": "plan more"}),
                json!({"kind": "text", "text": "answer"}),
            ],
            ts: None,
            end_ts: None,
            text_rows: None,
        },
    ];
    let events = compute_turn_deltas(&t1, &t2);
    assert_eq!(
        events,
        vec![
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Thinking,
                delta: " more".to_string(),
                item_id: None,
            },
            ConversationDeltaEvent::Delta {
                kind: DeltaKind::Text,
                delta: "answer".to_string(),
                item_id: None,
            },
        ]
    );

    // Truncated turn list emits a non-final reset.
    let reset_events = compute_turn_deltas(&t2, &t1[..1]);
    assert_eq!(
        reset_events,
        vec![ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        }]
    );
}
