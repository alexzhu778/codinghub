use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use ovis_herdr_core_proto::connection::{
    AUTOMATIC_INPUT_FEATURE, ConnectionEvent, CreditMode, FRAME_AUTOMATIC_INPUT, FRAME_CLOSE,
    FRAME_CREDIT, FRAME_DATA, FRAME_FACTS, FRAME_FOCUS, FRAME_RESIZE, Frame, FrameReader,
    HC_GENERATION, HEADER_BYTES, HcConnection, HcConnectionOptions, HcError, HcTransport,
    MAX_PAYLOAD_BYTES, MockTransport, ReentrantFrameReader, encode_credit_payload,
    encode_focus_payload, encode_frame, encode_frame_str, encode_resize_payload, logout_warning,
    parse_hello, parse_reason,
};
use serde_json::{Map, Value, json};

fn ok_hello_line(features: &[&str]) -> Vec<u8> {
    let line = json!({
        "id": 0,
        "jsonrpc": "2.0",
        "result": {
            "generation": HC_GENERATION,
            "framed": true,
            "version": "0.1.23",
            "core": { "id": "fake0000", "name": "lab" },
            "methods": ["terminal.list", "terminal.attach"],
            "features": features,
        }
    })
    .to_string();
    format!("{line}\n").into_bytes()
}

// ============================================================================
// 4 original tests ported 1:1 from work/ovis/server/herdr-core/connection.test.ts
// ============================================================================

/// Original test:
/// "times the hello and the calls from when the transport is ready, so a core started first is not cut short"
#[test]
fn times_the_hello_and_the_calls_from_when_the_transport_is_ready() {
    let (transport, handle) = MockTransport::new(false);
    let mut hc = HcConnection::new(
        {
            let transport = transport.clone();
            move || transport.clone()
        },
        HcConnectionOptions {
            timeout_ms: 40,
            hello_timeout_ms: 40,
            on_end: None,
        },
    );

    let call_id = hc.call("terminal.list", json!({}), Some(40), 0);

    // 150ms passes while transport is NOT ready yet: neither hello nor call may time out!
    let ev_before = hc.poll(150);
    assert!(ev_before.is_empty(), "expected no timeout before ready");
    assert!(hc.is_connected());

    // Now transport becomes ready at t = 150; deadlines arm at 150 + 40 = 190.
    handle.set_ready(true);
    assert!(hc.poll(150).is_empty());
    assert!(hc.poll(180).is_empty());

    // Core answers hello and terminal.list at t = 185 (within 40ms of ready).
    handle.push_incoming(ok_hello_line(&[]));
    let reply = json!({
        "jsonrpc": "2.0",
        "id": call_id,
        "result": { "terminals": [] }
    })
    .to_string();
    handle.push_incoming(encode_frame_str(0, FRAME_DATA, &reply));

    let events = hc.poll(185);
    assert_eq!(
        hc.hello_info().map(|h| h.core.id.as_str()),
        Some("fake0000")
    );
    assert!(events.iter().any(|e| matches!(
        e,
        ConnectionEvent::CallResolved { id, result }
            if *id == call_id && result.get("terminals").is_some()
    )));
    hc.close();
}

/// Original test:
/// "ends a line whole though its onEnd throws: the call waiting on it is refused and the transport killed, then the error reaches the caller"
#[test]
fn ends_a_line_whole_though_its_on_end_throws() {
    let (transport, handle) = MockTransport::new(true);
    let mut hc = HcConnection::new(
        {
            let transport = transport.clone();
            move || transport.clone()
        },
        HcConnectionOptions {
            timeout_ms: 10_000,
            hello_timeout_ms: 10_000,
            on_end: Some(Box::new(|_kind, _msg| {
                panic!("the owner broke");
            })),
        },
    );

    let call_id = hc.call("machine.list", json!({}), None, 0);

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _ = hc.close();
    }));
    assert!(panicked.is_err(), "panic from on_end must reach caller");

    // Line must be cleaned up and transport killed exactly once!
    assert!(!hc.is_connected());
    assert_eq!(handle.kill_count(), 1);

    // Subsequent close/poll drains the queued rejection event and does not kill again.
    let remaining = hc.poll(1);
    assert_eq!(handle.kill_count(), 1);
    assert!(remaining.iter().any(|e| matches!(
        e,
        ConnectionEvent::CallRejected { id, error }
            if *id == call_id && error.kind == "closed" && !error.is_reply()
    )));
}

/// Original test:
/// "never sends a call cancelled before hc answered hello, and refuses it as its own cancel, not hc's"
#[test]
fn never_sends_a_call_cancelled_before_hc_answered_hello() {
    let (transport, handle) = MockTransport::new(true);
    let mut hc = HcConnection::new(
        {
            let transport = transport.clone();
            move || transport.clone()
        },
        HcConnectionOptions::default(),
    );

    let call_id = hc.call(
        "terminal.send",
        json!({ "terminal": "t1", "text": "hello" }),
        Some(1_000),
        0,
    );
    hc.cancel_call(call_id);

    handle.push_incoming(ok_hello_line(&[]));
    let events = hc.poll(10);
    hc.close();

    let rejection = events.iter().find_map(|e| match e {
        ConnectionEvent::CallRejected { id, error } if *id == call_id => Some(error),
        _ => None,
    });
    let err = rejection.expect("cancelled call must be rejected");
    assert_eq!(err.kind, "cancelled");
    assert!(!err.is_reply(), "must be local HcError, not HcReplyError");

    let all_written = String::from_utf8_lossy(&handle.written_bytes()).into_owned();
    assert!(!all_written.contains("terminal.send"));
    assert!(!all_written.contains("$/cancelRequest"));
}

/// Original test:
/// "makeFrameReader handles reentrant feeds in order and isolates Buffer payloads from caller mutation"
#[test]
fn make_frame_reader_handles_reentrant_feeds_and_isolates_buffer_payloads() {
    let frame_a = encode_frame(1, 1, b"AAAA");
    let frame_b = encode_frame(1, 1, b"BBBB");
    let received: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let fed_b = Rc::new(RefCell::new(false));
    let reader = Rc::new(ReentrantFrameReader::new());

    let mut on_frame = {
        let received = Rc::clone(&received);
        let fed_b = Rc::clone(&fed_b);
        let reader = Rc::clone(&reader);
        let frame_b = frame_b.clone();
        move |frame: Frame| {
            received
                .borrow_mut()
                .push(String::from_utf8_lossy(&frame.payload).into_owned());
            if !*fed_b.borrow() {
                *fed_b.borrow_mut() = true;
                let mut noop_frame = |_: Frame| {};
                let mut noop_inv = |reason: String| panic!("unexpected invalid: {reason}");
                // Reentrant call is queued and executed by the outer feed loop.
                reader.feed(&frame_b, &mut noop_frame, &mut noop_inv);
            }
        }
    };
    let mut on_invalid = |reason: String| panic!("unexpected invalid: {reason}");

    // Feed frameA fragmented across two chunks so it completes on the pending-buffer path.
    reader.feed(&frame_a[..5], &mut on_frame, &mut on_invalid);
    reader.feed(&frame_a[5..], &mut on_frame, &mut on_invalid);
    assert_eq!(*received.borrow(), vec!["AAAA", "BBBB"]);

    // Direct buffer path must copy payloads so mutating the source buffer does not alter delivered data.
    let mut buf_frame = encode_frame(2, 1, b"HELLO");
    let mut captured: Option<Vec<u8>> = None;
    let reader2 = ReentrantFrameReader::new();
    reader2.feed(
        &buf_frame,
        &mut |frame| captured = Some(frame.payload),
        &mut |reason| panic!("unexpected invalid: {reason}"),
    );
    buf_frame.fill(0);
    assert_eq!(
        String::from_utf8_lossy(&captured.expect("expected frame")),
        "HELLO"
    );
}

// ============================================================================
// Additional thorough protocol, boundary, and mutation-resilience tests
// ============================================================================

#[test]
fn frame_encode_decode_sticky_partial_and_limits() {
    let f1 = encode_frame(0, FRAME_DATA, b"");
    let f2 = encode_frame(u32::MAX, FRAME_AUTOMATIC_INPUT, b"payload-2");
    let f3 = encode_frame(42, FRAME_RESIZE, &encode_resize_payload(120, 40));

    assert_eq!(f1.len(), HEADER_BYTES);
    assert_eq!(encode_resize_payload(120, 40), [120, 0, 40, 0]);
    assert_eq!(encode_credit_payload(0x0102_0304), [4, 3, 2, 1]);
    assert_eq!(encode_focus_payload(true), [1]);
    assert_eq!(encode_focus_payload(false), [0]);

    // Sticky packet: all 3 frames in one chunk
    let mut combined = Vec::new();
    combined.extend_from_slice(&f1);
    combined.extend_from_slice(&f2);
    combined.extend_from_slice(&f3);

    let mut reader = FrameReader::new();
    let res = reader.feed(&combined);
    assert!(res.invalid.is_none());
    assert_eq!(res.frames.len(), 3);
    assert_eq!(
        res.frames[0],
        Frame {
            channel: 0,
            kind: FRAME_DATA,
            payload: vec![]
        }
    );
    assert_eq!(
        res.frames[1],
        Frame {
            channel: u32::MAX,
            kind: FRAME_AUTOMATIC_INPUT,
            payload: b"payload-2".to_vec()
        }
    );
    assert_eq!(
        res.frames[2],
        Frame {
            channel: 42,
            kind: FRAME_RESIZE,
            payload: vec![120, 0, 40, 0]
        }
    );
    assert_eq!(reader.pending_len(), 0);

    // Byte-by-byte partial feeding
    let mut reader_bb = FrameReader::new();
    let mut got = Vec::new();
    for b in &combined {
        let r = reader_bb.feed(&[*b]);
        assert!(r.invalid.is_none());
        got.extend(r.frames);
    }
    assert_eq!(got, res.frames);

    // Oversize frame: MAX_PAYLOAD_BYTES + 1 triggers invalid, delivers preceding frame first, then latches failed
    let mut bad_chunk = encode_frame(7, FRAME_DATA, b"before");
    let mut bad_hdr = [0u8; 9];
    bad_hdr[0..4].copy_from_slice(&8u32.to_le_bytes());
    bad_hdr[4] = FRAME_DATA;
    bad_hdr[5..9].copy_from_slice(&((MAX_PAYLOAD_BYTES as u32) + 1).to_le_bytes());
    bad_chunk.extend_from_slice(&bad_hdr);

    let mut reader_bad = FrameReader::new();
    let r = reader_bad.feed(&bad_chunk);
    assert_eq!(r.frames.len(), 1);
    assert_eq!(r.frames[0].payload, b"before");
    assert!(r.invalid.as_deref().unwrap().contains("over hc's"));
    assert!(reader_bad.is_failed());
    // Further chunks are ignored
    let r2 = reader_bad.feed(&encode_frame(1, FRAME_DATA, b"after"));
    assert!(r2.frames.is_empty());
    assert!(r2.invalid.is_none());
}

#[test]
fn parse_hello_and_logout_warning_all_branches() {
    assert_eq!(
        parse_hello("not json"),
        Err("hc answered hello with something that is not JSON".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"error":{"message":"denied"}}"#),
        Err("hc refused hello: denied".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"error":{}}"#),
        Err("hc refused hello: no reason given".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"result":{"generation":2,"framed":true}}"#),
        Err("hc speaks protocol generation 2; Ovis speaks 1".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"result":{"framed":true}}"#),
        Err("hc speaks protocol generation undefined; Ovis speaks 1".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"result":{"generation":1,"framed":false}}"#),
        Err("hc did not switch the connection to framed mode".to_owned())
    );
    assert_eq!(
        parse_hello(r#"{"result":{"generation":1,"framed":true,"version":"1.0"}}"#),
        Err("hc's hello is missing its version or core".to_owned())
    );

    let ok = parse_hello(
        r#"{"result":{"generation":1,"framed":true,"version":"0.2.0","core":{"id":"c1","name":"n1"},"methods":["a",1,null,"b"],"features":["automatic_input",true],"keeps_running_after_logout":false,"logout_linger_user":"alice"}}"#,
    )
    .expect("valid hello");
    assert_eq!(ok.version, "0.2.0");
    assert_eq!(ok.core.id, "c1");
    assert_eq!(ok.core.name, "n1");
    assert_eq!(ok.methods, vec!["a", "b"]);
    assert_eq!(ok.features, vec!["automatic_input"]);
    assert_eq!(
        ok.logout_warning
            .as_ref()
            .and_then(|w| w.linger_user.as_deref()),
        Some("alice")
    );

    // logout_warning edge cases
    let mut m = Map::new();
    assert!(logout_warning(&m).is_none());
    m.insert("keeps_running_after_logout".to_owned(), Value::Bool(true));
    assert!(logout_warning(&m).is_none());
    m.insert("keeps_running_after_logout".to_owned(), Value::Bool(false));
    m.insert(
        "logout_linger_user".to_owned(),
        Value::String(String::new()),
    );
    assert_eq!(logout_warning(&m).unwrap().linger_user, None);
}

#[test]
fn parse_reason_cases() {
    assert!(parse_reason(b"").is_none());
    assert!(parse_reason(b"not-json").is_none());
    assert!(parse_reason(b"[1,2]").is_none());
    assert!(parse_reason(b"123").is_none());
    let obj = parse_reason(br#"{"reason":"eof","code":0}"#).expect("object");
    assert_eq!(obj.get("reason").and_then(Value::as_str), Some("eof"));
}

#[test]
fn stream_lifecycle_early_frames_credits_control_and_close() {
    let (transport, handle) = MockTransport::new(true);
    let mut hc = HcConnection::new(
        {
            let transport = transport.clone();
            move || transport.clone()
        },
        HcConnectionOptions {
            timeout_ms: 100,
            hello_timeout_ms: 100,
            on_end: None,
        },
    );

    let open_id = hc.open(
        "terminal.attach",
        json!({ "terminal": "t1" }),
        CreditMode::Auto,
        None,
        0,
    );

    // Hello + early frame on channel 9 + stream reply all packed into one chunk
    let mut blob = ok_hello_line(&[AUTOMATIC_INPUT_FEATURE]);
    blob.extend_from_slice(&encode_frame(9, FRAME_DATA, b"early-bytes"));
    let reply = json!({
        "jsonrpc": "2.0",
        "id": open_id,
        "result": { "channel": 9, "automatic_input": true }
    })
    .to_string();
    blob.extend_from_slice(&encode_frame_str(0, FRAME_DATA, &reply));
    handle.push_incoming(blob);

    let events = hc.poll(5);
    assert!(events.iter().any(|e| matches!(
        e,
        ConnectionEvent::ChannelData { channel: 9, payload } if payload == b"early-bytes"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        ConnectionEvent::StreamOpened { call_id, channel: 9, automatic_input: true, .. }
            if *call_id == open_id
    )));

    // Control frames
    hc.channel_write(9, b"hi");
    hc.channel_write_automatic(9, b"auto");
    hc.channel_resize(9, 80, 24);
    hc.channel_credit(9, 0); // ignored
    hc.channel_credit(9, 64);
    hc.channel_focus(9, true);
    hc.channel_facts(9, &json!({ "fg": "#ffffff" }));

    // Verify written frames include auto-credit for "early-bytes" (11 bytes) + all control frames
    let chunks = handle.written_chunks();
    assert!(chunks.contains(&encode_frame(9, FRAME_CREDIT, &encode_credit_payload(11))));
    assert!(chunks.contains(&encode_frame(9, FRAME_DATA, b"hi")));
    assert!(chunks.contains(&encode_frame(9, FRAME_AUTOMATIC_INPUT, b"auto")));
    assert!(chunks.contains(&encode_frame(
        9,
        FRAME_RESIZE,
        &encode_resize_payload(80, 24)
    )));
    assert!(chunks.contains(&encode_frame(9, FRAME_CREDIT, &encode_credit_payload(64))));
    assert!(chunks.contains(&encode_frame(9, FRAME_FOCUS, &encode_focus_payload(true))));
    assert!(chunks.contains(&encode_frame_str(
        9,
        FRAME_FACTS,
        &json!({ "fg": "#ffffff" }).to_string()
    )));

    // Graceful close
    hc.channel_close(9, 10);
    // Data received while closing is ignored
    handle.push_incoming(encode_frame(9, FRAME_DATA, b"ignored"));
    handle.push_incoming(encode_frame_str(9, FRAME_CLOSE, r#"{"reason":"detached"}"#));
    let close_events = hc.poll(15);
    assert!(
        !close_events
            .iter()
            .any(|e| matches!(e, ConnectionEvent::ChannelData { .. }))
    );
    assert!(close_events.contains(&ConnectionEvent::ChannelCloseSettled { channel: 9 }));
    assert!(close_events.iter().any(|e| matches!(
        e,
        ConnectionEvent::ChannelClosed { channel: 9, reason: Some(r) }
            if r.get("reason").and_then(Value::as_str) == Some("detached")
    )));
}

#[test]
fn call_timeout_wedged_vs_alive_and_reply_error_and_cancel_after_send() {
    let (transport, handle) = MockTransport::new(true);
    let mut hc = HcConnection::new(
        {
            let transport = transport.clone();
            move || transport.clone()
        },
        HcConnectionOptions {
            timeout_ms: 50,
            hello_timeout_ms: 50,
            on_end: None,
        },
    );

    hc.ensure_line(0);
    handle.push_incoming(ok_hello_line(&[]));
    let _ = hc.poll(5);

    // 1. Reply error -> HcReplyError (is_reply == true)
    let id1 = hc.call("terminal.get", json!({}), None, 10);
    let err_reply = json!({
        "jsonrpc": "2.0",
        "id": id1,
        "error": { "message": "missing", "data": { "kind": "not_found" } }
    })
    .to_string();
    handle.push_incoming(encode_frame_str(0, FRAME_DATA, &err_reply));
    let ev1 = hc.poll(15);
    assert!(ev1.iter().any(|e| matches!(
        e,
        ConnectionEvent::CallRejected { id, error }
            if *id == id1 && error.kind == "not_found" && error.message == "missing" && error.is_reply()
    )));

    // 2. Cancel after send writes $/cancelRequest
    let id2 = hc.call("terminal.wait", json!({}), Some(200), 20);
    hc.cancel_call(id2);
    let written_str = String::from_utf8_lossy(&handle.written_bytes()).into_owned();
    assert!(written_str.contains("$/cancelRequest"));

    // 3. Slow call times out at t=70, but line heard at t=50 (> sent_at=20) so line stays alive!
    let id3 = hc.call("slow.op", json!({}), Some(50), 20);
    // Keep line alive with a harmless notification on channel 0 at t=50
    handle.push_incoming(encode_frame_str(
        0,
        FRAME_DATA,
        r#"{"jsonrpc":"2.0","method":"ping"}"#,
    ));
    let _ = hc.poll(50);
    let ev_tmo = hc.poll(70);
    assert!(ev_tmo.iter().any(|e| matches!(
        e,
        ConnectionEvent::CallRejected { id, error }
            if *id == id3 && error.kind == "timeout" && !error.is_reply()
    )));
    assert!(
        hc.is_connected(),
        "line heard at t=50 >= sent_at=20, must stay alive"
    );

    // 4. Wedged call: sent at t=80, nothing heard since t=50 (< 80), expires at t=130 -> line ends!
    let id4 = hc.call("wedged.op", json!({}), Some(50), 80);
    let ev_wedged = hc.poll(130);
    assert!(ev_wedged.iter().any(|e| matches!(
        e,
        ConnectionEvent::CallRejected { id, error } if *id == id4 && error.kind == "timeout"
    )));
    assert!(ev_wedged.iter().any(|e| matches!(
        e,
        ConnectionEvent::LineEnded { kind, message }
            if kind == "timeout" && message == "hc stopped answering"
    )));
    assert!(!hc.is_connected());

    // Transport error ends line with that error's kind
    let (t2, h2) = MockTransport::new(true);
    let t2_spawn = t2.clone();
    let mut hc2 = HcConnection::new(move || t2_spawn.clone(), HcConnectionOptions::default());
    hc2.ensure_line(0);
    h2.push_error(HcError::new("spawn_failed", "cannot start core"));
    let ev_err = hc2.poll(1);
    assert!(ev_err.iter().any(|e| matches!(
        e,
        ConnectionEvent::LineEnded { kind, message }
            if kind == "spawn_failed" && message == "cannot start core"
    )));
    assert!(t2.has_exited());
}
