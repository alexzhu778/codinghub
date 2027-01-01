//! 1:1 port of `ovis/server/acp/questions.test.ts` plus additional queue state-machine coverage.

use ovis_acp_tasks::{
    AnswerOutcome, KeeperQuestions, QuestionInput, QuestionOutcome, QuestionReply,
    QuestionRespondResult, Row, respond_with,
};
use serde_json::{Value, json};

// Original test: "keeps an expired question with the person when the wall clock moves back"
#[test]
fn keeps_an_expired_question_with_the_person_when_the_wall_clock_moves_back() {
    let opened: i64 = 1_700_000_000_000;
    let mut now = opened;
    let mut sent: Vec<String> = Vec::new();
    let mut questions = KeeperQuestions::new();

    let params = json!({
        "mode": "form",
        "toolCallId": "tool-1",
        "message": "Which color?",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "question_0": {
                    "type": "string",
                    "oneOf": [{ "const": "Blue", "title": "Blue" }]
                }
            }
        }
    });
    let params_obj = params.as_object().unwrap();
    let row = Row {
        seq: 1,
        dir: "from-agent".to_owned(),
        ts: Some(opened),
        client: None,
        raw: params.to_string(),
    };

    questions.add("claude", &row, "question", params_obj, true, now);
    let current = questions.current(now).expect("missing question");
    assert!(current.parent);

    now = opened + 31_000;
    assert_eq!(questions.current(now).map(|q| q.parent), Some(false));

    // Move wall clock backwards; expired question must stay with the person.
    now = opened + 1_000;
    let res = respond_with(
        &mut questions,
        &current.id,
        Some("default"),
        &QuestionInput {
            indices: vec![0],
            text: None,
        },
        now,
        |id, _reply, _mode| {
            sent.push(id.to_owned());
            AnswerOutcome::Won
        },
    );
    assert_eq!(res, QuestionRespondResult::Changed);
    assert_eq!(questions.current(now).map(|q| q.parent), Some(false));
    assert!(sent.is_empty());

    questions.clear();
    assert!(questions.current(now).is_none());
}

#[test]
fn multi_step_question_advances_and_dispatches_accept_payload() {
    let opened: i64 = 1_700_000_000_000;
    let mut questions = KeeperQuestions::new();
    let params = json!({
        "mode": "form",
        "toolCallId": "tool-2",
        "message": "Setup",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "question_0": {
                    "type": "string",
                    "description": "Step 1",
                    "oneOf": [{ "const": "a", "title": "A" }]
                },
                "question_1": {
                    "type": "string",
                    "description": "Step 2",
                    "oneOf": [{ "const": "b", "title": "B" }]
                }
            },
            "required": ["question_0", "question_1"]
        }
    });
    let row = Row {
        seq: 5,
        dir: "from-agent".to_owned(),
        ts: Some(opened),
        client: None,
        raw: params.to_string(),
    };
    questions.add(
        "claude",
        &row,
        "q-multi",
        params.as_object().unwrap(),
        true,
        opened,
    );

    let step0 = questions.current(opened).unwrap();
    let r0 = respond_with(
        &mut questions,
        &step0.id,
        Some("default"),
        &QuestionInput {
            indices: vec![0],
            text: None,
        },
        opened + 100,
        |_, _, _| unreachable!("step 0 should advance locally"),
    );
    assert_eq!(r0, QuestionRespondResult::Answered);
    assert_eq!(
        questions.outcome(&step0.id),
        Some(QuestionOutcome::Answered)
    );

    let step1 = questions.current(opened + 100).unwrap();
    let mut dispatched: Option<(String, QuestionReply, Option<String>)> = None;
    let r1 = respond_with(
        &mut questions,
        &step1.id,
        Some("default"),
        &QuestionInput {
            indices: vec![0],
            text: None,
        },
        opened + 200,
        |id, reply, mode| {
            dispatched = Some((id.to_owned(), reply.clone(), mode.map(str::to_owned)));
            AnswerOutcome::Won
        },
    );
    assert_eq!(r1, QuestionRespondResult::Answered);
    let (id, reply, mode) = dispatched.expect("final step should dispatch");
    assert_eq!(id, "q-multi");
    assert_eq!(mode.as_deref(), Some("default"));
    match reply {
        QuestionReply::Accept { content } => {
            assert_eq!(
                content.get("question_0"),
                Some(&Value::String("a".to_owned()))
            );
            assert_eq!(
                content.get("question_1"),
                Some(&Value::String("b".to_owned()))
            );
        }
        QuestionReply::Cancel => panic!("expected accept"),
    }
}

#[test]
fn handoff_moves_parent_question_to_person_and_unparsed_form_cancels_on_index_zero() {
    let opened: i64 = 1_700_000_000_000;
    let mut questions = KeeperQuestions::new();

    // Unrecognized harness produces an empty field list (cancel-only card for person).
    let params = json!({ "mode": "form", "message": "Raw prompt" });
    let row = Row {
        seq: 9,
        dir: "from-agent".to_owned(),
        ts: Some(opened),
        client: None,
        raw: params.to_string(),
    };
    questions.add(
        "unknown",
        &row,
        "q-raw",
        params.as_object().unwrap(),
        true,
        opened,
    );
    let q = questions.current(opened).unwrap();
    assert!(!q.parent);
    assert!(q.field.is_none());
    assert!(!questions.handoff(&q.id, opened));

    // Index 1 is invalid for cancel-only card.
    assert_eq!(
        respond_with(
            &mut questions,
            &q.id,
            None,
            &QuestionInput {
                indices: vec![1],
                text: None,
            },
            opened,
            |_, _, _| AnswerOutcome::Won,
        ),
        QuestionRespondResult::Invalid
    );

    // Index 0 dispatches cancel.
    let mut got_cancel = false;
    assert_eq!(
        respond_with(
            &mut questions,
            &q.id,
            None,
            &QuestionInput {
                indices: vec![0],
                text: None,
            },
            opened,
            |_id, reply, _mode| {
                got_cancel = matches!(reply, QuestionReply::Cancel);
                AnswerOutcome::Won
            },
        ),
        QuestionRespondResult::Answered
    );
    assert!(got_cancel);
}
