use pending_input::{
    submit_not_typed, Fault, HeldCopyReply, PendingIdentity, PendingState, RemovalOutcome,
    ResendStart,
};

use super::Fixture;

#[test]
fn overwritten_in_flight_resend_on_pane_move_still_settles_and_matches_js_discard_and_reply() {
    // Case A: overwritten resend completes with ok -> settles record as Sent under new pane
    {
        let mut f = Fixture::new();
        let item = f.enqueue(1);
        f.queue.hold(&"a".to_owned(), None, None);
        let h1 = match f
            .queue
            .begin_resend("p1", &item.message.id, "fp", 0)
            .expect("h1")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        let h2 = match f
            .queue
            .begin_resend("p2", &item.message.id, "fp", 0)
            .expect("h2")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        f.queue
            .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
        f.queue.fail_resend(&h1);
        let reply = f
            .queue
            .complete_resend(&h2, HeldCopyReply::ok(), |c| !submit_not_typed(c));
        assert_eq!(reply, HeldCopyReply::ok());
        assert_eq!(f.queue.resend_reply(&h2), Some(HeldCopyReply::ok()));
        assert_eq!(
            f.queue.outcome(&"a".to_owned(), "p2", &item.message.id),
            Some(RemovalOutcome::Sent)
        );
        assert!(f.queue.list(&"a".to_owned(), "p2").is_empty());
    }

    // Case B: overwritten resend completes with ambiguous failure -> marks record Uncertain
    {
        let mut f = Fixture::new();
        let item = f.enqueue(1);
        f.queue.hold(&"a".to_owned(), None, None);
        let _h1 = match f
            .queue
            .begin_resend("p1", &item.message.id, "fp", 0)
            .expect("h1")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        let h2 = match f
            .queue
            .begin_resend("p2", &item.message.id, "fp", 0)
            .expect("h2")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        f.queue
            .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
        let err_reply = HeldCopyReply::err("submit_changed", Some("check".to_owned()));
        let reply = f
            .queue
            .complete_resend(&h2, err_reply.clone(), |c| !submit_not_typed(c));
        assert_eq!(reply, err_reply);
        assert_eq!(f.queue.resend_reply(&h2), Some(err_reply));
        let listed = f.queue.list(&"a".to_owned(), "p2");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, PendingState::Uncertain);
        assert_eq!(
            listed[0].error.as_ref().map(|e| e.code.as_str()),
            Some("submit_changed")
        );
    }

    // Case C: overwritten in-flight resend does not block discard once active entry settles,
    // and fail_resend on overwritten handle leaves resend_reply None
    {
        let mut f = Fixture::new();
        let item = f.enqueue(1);
        f.queue.hold(&"a".to_owned(), None, None);
        let h1 = match f
            .queue
            .begin_resend("p1", &item.message.id, "fp", 0)
            .expect("h1")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        let h2 = match f
            .queue
            .begin_resend("p2", &item.message.id, "fp", 0)
            .expect("h2")
        {
            ResendStart::Started(h) => h,
            other => panic!("expected Started, got {other:?}"),
        };
        f.queue
            .move_pane("p1", "p2", Fault::new("pane_moved", "moved"));
        // Active h1 is still in flight -> discard blocked
        assert!(!f.queue.discard(&item, false));
        // Once active h1 fails, only detached h2 is in flight -> JS discard sees no active in-flight entry
        f.queue.fail_resend(&h1);
        assert!(f.queue.discard(&item, false));
        assert_eq!(
            f.queue.outcome(&"a".to_owned(), "p2", &item.message.id),
            Some(RemovalOutcome::Discarded)
        );
        f.queue.fail_resend(&h2);
        assert_eq!(f.queue.resend_reply(&h2), None);
    }
}

#[test]
fn js_trim_whitespace_accepts_u0085_and_rejects_all_25_ecmascript_whitespace_chars() {
    let mut f = Fixture::new();
    let identity = PendingIdentity::new(Some("claude".to_owned()), "t1", None);

    // U+0085 (NEL) is whitespace in Rust's char::is_whitespace() but NOT in JS String.prototype.trim()
    let nel = f
        .queue
        .enqueue(
            "a".to_owned(),
            "p1",
            1,
            "\u{0085}",
            "lease".to_owned(),
            identity.clone(),
            false,
            false,
            None,
        )
        .expect("U+0085 must be accepted as non-empty text matching JS trim()");
    assert_eq!(nel.message.text, "\u{0085}");

    let js_ws: [char; 25] = [
        '\u{0009}', '\u{000A}', '\u{000B}', '\u{000C}', '\u{000D}', '\u{0020}', '\u{00A0}',
        '\u{1680}', '\u{2000}', '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}',
        '\u{2006}', '\u{2007}', '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', '\u{2029}',
        '\u{202F}', '\u{205F}', '\u{3000}', '\u{FEFF}',
    ];
    for (idx, ch) in js_ws.into_iter().enumerate() {
        let err = f
            .queue
            .enqueue(
                "a".to_owned(),
                "p1",
                100 + idx as i64,
                ch.to_string(),
                "lease".to_owned(),
                identity.clone(),
                false,
                false,
                None,
            )
            .expect_err("JS whitespace must be rejected");
        assert_eq!(err.code, "invalid_submit_text");
    }
}
