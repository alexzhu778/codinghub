use std::cell::RefCell;
use std::rc::Rc;

use ovis_conversation_delta::{
    ConversationDeltaCoalescer, ConversationDeltaEvent, ConversationDeltaHub,
    ConversationDeltaMessage, DeltaKind, CONVERSATION_DELTA_COALESCE_MS,
};

// Original test: "coalesces rapid same-kind deltas into one frame after the coalesce window"
#[test]
fn coalesces_rapid_same_kind_deltas_into_one_frame_after_the_coalesce_window() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let frames_cb = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| {
        frames_cb.borrow_mut().push(frame);
    });

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Hello".to_owned(),
            item_id: None,
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: ", ".to_owned(),
            item_id: None,
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "world!".to_owned(),
            item_id: None,
        },
        0,
    );
    assert_eq!(frames.borrow().len(), 0);

    coalescer.tick(CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_owned(),
            DeltaKind::Text,
            "Hello, world!".to_owned(),
            None,
        )]
    );
    let json = serde_json::to_value(&frames.borrow()[0]).expect("serialize");
    assert_eq!(
        json,
        serde_json::json!({
            "type": "conversation-delta",
            "pane_id": "p1",
            "kind": "text",
            "delta": "Hello, world!"
        })
    );
}

// Original test: "preserves order by flushing immediately when kind or itemId changes"
#[test]
fn preserves_order_by_flushing_immediately_when_kind_or_item_id_changes() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let frames_cb = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| {
        frames_cb.borrow_mut().push(frame);
    });

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Thinking,
            delta: "Checking files...".to_owned(),
            item_id: Some("r1".to_owned()),
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Done.".to_owned(),
            item_id: Some("m1".to_owned()),
        },
        0,
    );
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_owned(),
            DeltaKind::Thinking,
            "Checking files...".to_owned(),
            Some("r1".to_owned()),
        )]
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: " Second block.".to_owned(),
            item_id: Some("m2".to_owned()),
        },
        0,
    );
    assert_eq!(
        *frames.borrow(),
        vec![
            ConversationDeltaMessage::delta(
                "p1".to_owned(),
                DeltaKind::Thinking,
                "Checking files...".to_owned(),
                Some("r1".to_owned()),
            ),
            ConversationDeltaMessage::delta(
                "p1".to_owned(),
                DeltaKind::Text,
                "Done.".to_owned(),
                Some("m1".to_owned()),
            ),
        ]
    );

    coalescer.tick(CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        frames.borrow()[2],
        ConversationDeltaMessage::delta(
            "p1".to_owned(),
            DeltaKind::Text,
            " Second block.".to_owned(),
            Some("m2".to_owned()),
        )
    );
}

// Original test: "flushes trailing buffered tokens before a final reset, but drops stale tokens on a non-final reset"
#[test]
fn flushes_trailing_buffered_tokens_before_a_final_reset_but_drops_stale_tokens_on_a_non_final_reset(
) {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let frames_cb = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::new(move |frame| {
        frames_cb.borrow_mut().push(frame);
    });

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Final words.".to_owned(),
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
        0,
    );
    assert_eq!(
        *frames.borrow(),
        vec![
            ConversationDeltaMessage::delta(
                "p1".to_owned(),
                DeltaKind::Text,
                "Final words.".to_owned(),
                None,
            ),
            ConversationDeltaMessage::reset("p1".to_owned(), None, true),
        ]
    );

    frames.borrow_mut().clear();
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "Stale words from cancelled turn".to_owned(),
            item_id: None,
        },
        0,
    );
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        },
        0,
    );
    coalescer.tick(CONVERSATION_DELTA_COALESCE_MS * 2);
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::reset(
            "p1".to_owned(),
            None,
            false
        )]
    );
}

// Original test: "flushes immediately when a burst hits maxBytes and drops pending timers on stop()"
#[test]
fn flushes_immediately_when_a_burst_hits_max_bytes_and_drops_pending_timers_on_stop() {
    let frames: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let frames_cb = Rc::clone(&frames);
    let mut coalescer = ConversationDeltaCoalescer::with_options(
        move |frame| {
            frames_cb.borrow_mut().push(frame);
        },
        40,
        16,
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "0123456789".to_owned(),
            item_id: None,
        },
        0,
    );
    assert_eq!(frames.borrow().len(), 0);
    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "abcdef".to_owned(),
            item_id: None,
        },
        0,
    );
    assert_eq!(
        *frames.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_owned(),
            DeltaKind::Text,
            "0123456789abcdef".to_owned(),
            None,
        )]
    );

    coalescer.push(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "later".to_owned(),
            item_id: None,
        },
        0,
    );
    coalescer.stop();
    coalescer.tick(100);
    assert_eq!(frames.borrow().len(), 1);
}

// Original test: "broadcasts through module pub/sub only while listeners are registered"
#[test]
fn broadcasts_through_module_pub_sub_only_while_listeners_are_registered() {
    let received: Rc<RefCell<Vec<ConversationDeltaMessage>>> = Rc::new(RefCell::new(Vec::new()));
    let mut hub = ConversationDeltaHub::new();

    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "ignored-without-listeners".to_owned(),
            item_id: None,
        },
        0,
    );

    let recv_cb = Rc::clone(&received);
    let listener = hub.on_conversation_delta(move |frame| {
        recv_cb.borrow_mut().push(frame.clone());
    });

    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "live ".to_owned(),
            item_id: None,
        },
        0,
    );
    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "chunk".to_owned(),
            item_id: None,
        },
        0,
    );
    hub.tick(CONVERSATION_DELTA_COALESCE_MS);
    assert_eq!(
        *received.borrow(),
        vec![ConversationDeltaMessage::delta(
            "p1".to_owned(),
            DeltaKind::Text,
            "live chunk".to_owned(),
            None,
        )]
    );

    hub.off(listener);
    hub.publish_conversation_delta(
        "p1",
        ConversationDeltaEvent::Delta {
            kind: DeltaKind::Text,
            delta: "after-unsubscribe".to_owned(),
            item_id: None,
        },
        CONVERSATION_DELTA_COALESCE_MS,
    );
    hub.tick(CONVERSATION_DELTA_COALESCE_MS * 2);
    assert_eq!(received.borrow().len(), 1);
}
