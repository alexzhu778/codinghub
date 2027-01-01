use std::cell::RefCell;
use std::rc::Rc;

use ovis_acp_protocol::{
    approval, choices, listed_models, model_selects, parse_line, select_option, AcpApproval,
    AcpOption, AcpToolCall, AnnouncedToolCall, AnswerOutcome, AnswerStart, CallStatus,
    KeeperAnswers, KeeperError, KeeperRequests, PaneModelChoice, ParsedLine, RequestOutcome,
    RequestStart, Row, SubmitOutcome, ANSWER_TIMEOUT_MS, SUBMIT_TIMEOUT_MS,
};
use serde_json::{json, Value};

fn sample_asked() -> AcpApproval {
    AcpApproval {
        keeper_id: "agent-1".to_owned(),
        seq: 1.0,
        raw: "{}".to_owned(),
        session_id: Some("s1".to_owned()),
        tool_call: AcpToolCall {
            title: None,
            kind: None,
            raw_input: Value::Null,
            content: Value::Null,
        },
        options: vec![
            AcpOption {
                option_id: "allow".to_owned(),
                name: "Allow".to_owned(),
                kind: "allow_once".to_owned(),
            },
            AcpOption {
                option_id: "reject".to_owned(),
                name: "Reject".to_owned(),
                kind: "reject_once".to_owned(),
            },
        ],
    }
}

// Original test: "counts an answer the keeper dropped while another client's was on its way to the agent as lost"
#[test]
fn counts_an_answer_the_keeper_dropped_while_another_clients_was_on_its_way_to_the_agent_as_lost() {
    let mut answers = KeeperAnswers::new();
    let asked = sample_asked();
    let start = answers.answer("agent-1", "reject", Some(&asked), 0, |_asked, by| {
        *by = Some("client-2".to_owned());
    });
    let AnswerStart::Pending(handle) = start else {
        panic!("expected pending");
    };
    answers.dropped("agent-1", Some("client-2"), true);
    assert_eq!(answers.outcome(handle), Some(AnswerOutcome::Lost));
}

// Original test: "counts an answer the keeper dropped for an agent that is gone as gone"
#[test]
fn counts_an_answer_the_keeper_dropped_for_an_agent_that_is_gone_as_gone() {
    let mut answers = KeeperAnswers::new();
    let asked = sample_asked();
    let start = answers.answer("agent-1", "reject", Some(&asked), 0, |_asked, by| {
        *by = Some("client-2".to_owned());
    });
    let AnswerStart::Pending(handle) = start else {
        panic!("expected pending");
    };
    answers.dropped("agent-1", Some("client-2"), false);
    assert_eq!(answers.outcome(handle), Some(AnswerOutcome::Gone));
}

// Additional unit tests for messages.ts
#[test]
fn parse_line_handles_client_watermark_rows_and_session_update_validation() {
    assert_eq!(
        parse_line(r#"{"through":12,"client":3}"#),
        Some(ParsedLine::Client { client: 3.0 })
    );
    assert_eq!(parse_line("not json"), None);
    assert_eq!(parse_line("[1,2,3]"), None);

    // Valid session/update with tool_call_update allowing null kind/status
    let valid_raw = serde_json::to_string(&json!({
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "tool_call_update",
                "kind": null,
                "status": null,
                "content": [{ "type": "text", "text": "ok" }]
            }
        }
    }))
    .expect("json");
    let line = serde_json::to_string(&json!({
        "seq": 5,
        "dir": "in",
        "ts": 1000,
        "raw": valid_raw
    }))
    .expect("json");
    let parsed = parse_line(&line).expect("parsed");
    match parsed {
        ParsedLine::Row { row, message } => {
            assert_eq!(row.seq, 5.0);
            assert_eq!(row.dir, "in");
            assert_eq!(row.ts, Some(1000.0));
            assert!(message.is_some());
        }
        other => panic!("unexpected {other:?}"),
    }

    // Invalid session/update: non-tool_call_update with null status -> message is None
    let invalid_raw = serde_json::to_string(&json!({
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "status": null
            }
        }
    }))
    .expect("json");
    let line2 = serde_json::to_string(&json!({
        "seq": 6,
        "dir": "in",
        "raw": invalid_raw
    }))
    .expect("json");
    match parse_line(&line2) {
        Some(ParsedLine::Row { message, .. }) => assert!(message.is_none()),
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn approval_merges_announced_tool_call_and_filters_malformed_options() {
    let row = Row {
        seq: 9.0,
        dir: "in".to_owned(),
        ts: None,
        client: None,
        raw: "{}".to_owned(),
    };
    let params = json!({
        "sessionId": "sess-1",
        "toolCall": { "title": "Write File" },
        "options": [
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
            { "optionId": 123, "name": "Bad", "kind": "x" }
        ]
    });
    let announced = AnnouncedToolCall {
        kind: Some(json!("edit")),
        raw_input: Some(json!({ "path": "a.rs" })),
        content: Some(json!([{ "type": "diff" }])),
    };
    let out = approval(
        &row,
        "agent-9",
        params.as_object().expect("obj"),
        Some(&announced),
    );
    assert_eq!(out.keeper_id, "agent-9");
    assert_eq!(out.session_id.as_deref(), Some("sess-1"));
    assert_eq!(out.tool_call.title.as_deref(), Some("Write File"));
    assert_eq!(out.tool_call.kind.as_deref(), Some("edit"));
    assert_eq!(out.tool_call.raw_input, json!({ "path": "a.rs" }));
    assert_eq!(out.options.len(), 1);
    assert_eq!(out.options[0].option_id, "allow");
}

// Additional unit tests for answers.ts
#[test]
fn keeper_answers_acknowledge_win_lose_timeout_and_close() {
    let mut answers = KeeperAnswers::new();
    let asked = sample_asked();

    // Unknown option before resolved -> gone
    assert_eq!(
        answers.answer("a1", "unknown", Some(&asked), 0, |_, _| {}),
        AnswerStart::Immediate(AnswerOutcome::Gone)
    );

    // Reserve and acknowledge as winner
    let AnswerStart::Pending(h1) = answers.answer("a1", "allow", Some(&asked), 100, |_, by| {
        *by = Some("c1".to_owned());
    }) else {
        panic!("expected pending");
    };
    // Duplicate while pending -> lost
    assert_eq!(
        answers.answer("a1", "allow", Some(&asked), 100, |_, _| {}),
        AnswerStart::Immediate(AnswerOutcome::Lost)
    );
    answers.acknowledge("a1", Some("c1"), Some("allow"));
    assert_eq!(answers.outcome(h1), Some(AnswerOutcome::Won));

    // Timeout after ANSWER_TIMEOUT_MS -> gone
    let AnswerStart::Pending(h2) = answers.answer("a2", "reject", Some(&asked), 200, |_, by| {
        *by = Some("c1".to_owned());
    }) else {
        panic!("expected pending");
    };
    answers.tick(200 + ANSWER_TIMEOUT_MS - 1);
    assert_eq!(answers.outcome(h2), None);
    answers.tick(200 + ANSWER_TIMEOUT_MS);
    assert_eq!(answers.outcome(h2), Some(AnswerOutcome::Gone));

    // close() settles remaining pending as gone
    let AnswerStart::Pending(h3) = answers.answer("a3", "allow", Some(&asked), 300, |_, _| {})
    else {
        panic!("expected pending");
    };
    answers.close();
    assert_eq!(answers.outcome(h3), Some(AnswerOutcome::Gone));
}

// Additional unit tests for requests.ts
#[test]
fn keeper_requests_submit_request_answered_timeout_abort_and_dropped() {
    let written: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
    let written_cb = Rc::clone(&written);
    let mut reqs = KeeperRequests::new(move |msg| {
        written_cb.borrow_mut().push(msg);
    });

    // submit with expectedMode -> _keeper/tool_prompt
    let id1 = reqs.submit("s1", &[], Some("plan"), 1000);
    assert_eq!(id1, 1);
    assert_eq!(written.borrow()[0]["method"], "_keeper/tool_prompt");
    assert_eq!(written.borrow()[0]["expectedMode"], "plan");
    reqs.delivered(&json!(1));
    assert_eq!(
        reqs.status(id1),
        CallStatus::Submit(SubmitOutcome::Delivered)
    );
    assert_eq!(reqs.in_flight_count(), 0);

    // submit timeout -> Disconnected
    let id2 = reqs.submit("s1", &[], None, 2000);
    assert_eq!(written.borrow()[1]["method"], "session/prompt");
    reqs.tick(2000 + SUBMIT_TIMEOUT_MS);
    assert_eq!(
        reqs.status(id2),
        CallStatus::Submit(SubmitOutcome::Err(KeeperError::Disconnected))
    );

    // request already aborted -> immediate error
    assert_eq!(
        reqs.request("session/list", json!({}), true),
        RequestStart::ImmediateErr(KeeperError::Disconnected)
    );

    // request answered with result and with error
    let RequestStart::Pending(id3) = reqs.request("session/list", json!({}), false) else {
        panic!("expected pending");
    };
    let ok_msg = json!({ "id": id3, "result": { "ok": true } });
    reqs.answered(ok_msg.as_object().expect("obj"));
    assert_eq!(
        reqs.status(id3),
        CallStatus::Request(RequestOutcome::Ok(json!({ "ok": true })))
    );

    let RequestStart::Pending(id4) = reqs.request("session/set", json!({}), false) else {
        panic!("expected pending");
    };
    let err_msg = json!({ "id": id4, "error": { "code": -32000, "message": "boom" } });
    reqs.answered(err_msg.as_object().expect("obj"));
    assert_eq!(
        reqs.status(id4),
        CallStatus::Request(RequestOutcome::Err(KeeperError::Request {
            code: -32000.0,
            message: "boom".to_owned(),
        }))
    );

    // dropped rejects all in-flight
    let RequestStart::Pending(id5) = reqs.request("session/x", json!({}), false) else {
        panic!("expected pending");
    };
    reqs.dropped();
    assert_eq!(
        reqs.status(id5),
        CallStatus::Request(RequestOutcome::Err(KeeperError::Disconnected))
    );
}

// Additional unit tests for model_choices.ts
#[test]
fn model_choices_flattens_groups_selects_model_and_effort_and_lists_models() {
    let raw = json!([
        {
            "group": "Anthropic",
            "options": [
                { "value": "claude-sonnet", "name": "Claude Sonnet" },
                { "value": "claude-opus" }
            ]
        },
        { "value": "gpt-5", "name": "GPT-5" },
        { "name": "missing-value" }
    ]);
    assert_eq!(
        choices(&raw),
        vec![
            PaneModelChoice {
                id: "claude-sonnet".to_owned(),
                label: "Claude Sonnet".to_owned()
            },
            PaneModelChoice {
                id: "claude-opus".to_owned(),
                label: "claude-opus".to_owned()
            },
            PaneModelChoice {
                id: "gpt-5".to_owned(),
                label: "GPT-5".to_owned()
            },
        ]
    );

    assert!(select_option(&json!({ "id": "x", "type": "boolean" })).is_none());

    let cfg = vec![
        json!({
            "id": "model-opt",
            "type": "select",
            "category": "model",
            "currentValue": "gpt-5",
            "options": [{ "value": "gpt-5", "name": "GPT-5" }]
        }),
        json!({
            "id": "effort-opt",
            "category": "thought_level",
            "currentValue": "high",
            "options": [{ "value": "high", "name": "High" }]
        }),
    ];
    let selects = model_selects(Some(&cfg));
    assert_eq!(
        selects.model.as_ref().map(|m| m.id.as_str()),
        Some("model-opt")
    );
    assert_eq!(
        selects.effort.as_ref().and_then(|e| e.current.as_deref()),
        Some("high")
    );

    let listed = listed_models(Some(&[
        json!({ "modelId": "m1", "name": "Model 1" }),
        json!({ "modelId": "m2" }),
        json!({ "name": "no-id" }),
    ]));
    assert_eq!(
        listed,
        vec![
            PaneModelChoice {
                id: "m1".to_owned(),
                label: "Model 1".to_owned()
            },
            PaneModelChoice {
                id: "m2".to_owned(),
                label: "m2".to_owned()
            },
        ]
    );
}
