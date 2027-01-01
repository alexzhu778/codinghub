//! Thorough boundary unit tests for `src/codex_status.rs` (8 tests).

use ovis_approvals_ext::codex_status::{
    CodexAsk, CodexQuestion, CodexQuestionOption, ServedStatus, ServedThreadSettings, ask_of,
    token_context,
};
use ovis_approvals_ext::types::{MAX_SAFE_INTEGER, PaneContext};
use serde_json::json;

#[test]
fn token_context_reads_last_total_tokens_and_window() {
    let params = json!({
        "tokenUsage": {
            "total": { "totalTokens": 999_999 },
            "last": { "totalTokens": 12_345 },
            "modelContextWindow": 200_000
        }
    });
    assert_eq!(
        token_context(&params),
        Some(PaneContext {
            used: 12_345.0,
            window: Some(200_000.0),
        })
    );
}

#[test]
fn token_context_rejects_zero_negative_fractional_and_unsafe_integers() {
    // used == 0 -> None
    assert_eq!(
        token_context(&json!({
            "tokenUsage": { "last": { "totalTokens": 0 }, "modelContextWindow": 200_000 }
        })),
        None
    );
    // negative used -> None
    assert_eq!(
        token_context(&json!({
            "tokenUsage": { "last": { "totalTokens": -1 }, "modelContextWindow": 200_000 }
        })),
        None
    );
    // fractional used -> None (Number.isSafeInteger is false)
    assert_eq!(
        token_context(&json!({
            "tokenUsage": { "last": { "totalTokens": 10.5 }, "modelContextWindow": 200_000 }
        })),
        None
    );
    // MAX_SAFE_INTEGER passes; MAX_SAFE_INTEGER + 1 fails!
    assert_eq!(
        token_context(&json!({
            "tokenUsage": { "last": { "totalTokens": MAX_SAFE_INTEGER }, "modelContextWindow": MAX_SAFE_INTEGER }
        })),
        Some(PaneContext {
            used: MAX_SAFE_INTEGER as f64,
            window: Some(MAX_SAFE_INTEGER as f64),
        })
    );
    assert_eq!(
        token_context(&json!({
            "tokenUsage": { "last": { "totalTokens": MAX_SAFE_INTEGER + 1 }, "modelContextWindow": 100 }
        })),
        None
    );
}

#[test]
fn token_context_maps_zero_missing_or_invalid_window_to_none() {
    for window_val in [json!(0), json!(-5), json!(12.5), json!("200k"), json!(null)] {
        assert_eq!(
            token_context(&json!({
                "tokenUsage": { "last": { "totalTokens": 42 }, "modelContextWindow": window_val }
            })),
            Some(PaneContext {
                used: 42.0,
                window: None,
            })
        );
    }
    // Missing modelContextWindow key
    assert_eq!(
        token_context(&json!({ "tokenUsage": { "last": { "totalTokens": 1 } } })),
        Some(PaneContext {
            used: 1.0,
            window: None,
        })
    );
}

#[test]
fn token_context_rejects_non_object_shapes() {
    assert_eq!(token_context(&json!(null)), None);
    assert_eq!(token_context(&json!([])), None);
    assert_eq!(token_context(&json!({})), None);
    assert_eq!(token_context(&json!({ "tokenUsage": [] })), None);
    assert_eq!(
        token_context(&json!({ "tokenUsage": { "last": [] } })),
        None
    );
    assert_eq!(
        token_context(&json!({ "tokenUsage": { "last": { "totalTokens": "100" } } })),
        None
    );
}

#[test]
fn ask_of_parses_full_question_with_options_and_flags() {
    let params = json!({
        "threadId": "th-1",
        "turnId": "tu-2",
        "itemId": "it-3",
        "questions": [
            {
                "id": "q1",
                "header": "Mode",
                "question": "Which mode?",
                "options": [
                    { "label": "Fast", "description": "Lower latency" },
                    { "label": "Deep", "description": "More reasoning" }
                ],
                "isOther": true,
                "isSecret": false
            },
            {
                "id": "q2",
                "header": "Token",
                "question": "Enter API key",
                "options": null,
                "isSecret": true
            }
        ]
    });
    assert_eq!(
        ask_of("42", &params),
        Some(CodexAsk {
            key: "42".to_owned(),
            thread_id: "th-1".to_owned(),
            turn_id: "tu-2".to_owned(),
            item_id: "it-3".to_owned(),
            questions: vec![
                CodexQuestion {
                    id: "q1".to_owned(),
                    header: "Mode".to_owned(),
                    question: "Which mode?".to_owned(),
                    options: Some(vec![
                        CodexQuestionOption {
                            label: "Fast".to_owned(),
                            description: "Lower latency".to_owned(),
                        },
                        CodexQuestionOption {
                            label: "Deep".to_owned(),
                            description: "More reasoning".to_owned(),
                        },
                    ]),
                    is_other: true,
                    is_secret: false,
                },
                CodexQuestion {
                    id: "q2".to_owned(),
                    header: "Token".to_owned(),
                    question: "Enter API key".to_owned(),
                    options: None,
                    is_other: false,
                    is_secret: true,
                },
            ],
        })
    );
}

#[test]
fn ask_of_distinguishes_absent_null_and_empty_options_and_strict_booleans() {
    // Empty options array is preserved as Some(vec![]), whereas omitted options is None.
    // Non-boolean truthy values (1, "true") for isOther/isSecret must resolve to false.
    let params = json!({
        "threadId": "",
        "turnId": "",
        "itemId": "",
        "questions": [
            {
                "id": "q1",
                "header": "H",
                "question": "Q",
                "options": [],
                "isOther": 1,
                "isSecret": "true"
            },
            {
                "id": "q2",
                "header": "H2",
                "question": "Q2"
            }
        ]
    });
    let parsed = ask_of("\"req-1\"", &params).expect("valid ask");
    assert_eq!(parsed.questions[0].options, Some(vec![]));
    assert!(!parsed.questions[0].is_other);
    assert!(!parsed.questions[0].is_secret);
    assert_eq!(parsed.questions[1].options, None);
}

#[test]
fn ask_of_rejects_empty_questions_missing_fields_or_malformed_options() {
    // Empty questions array -> None
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "turnId": "u", "itemId": "i", "questions": [] })
        ),
        None
    );
    // Missing threadId / turnId / itemId
    assert_eq!(
        ask_of(
            "1",
            &json!({ "turnId": "u", "itemId": "i", "questions": [{ "id": "q", "header": "h", "question": "x" }] })
        ),
        None
    );
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "itemId": "i", "questions": [{ "id": "q", "header": "h", "question": "x" }] })
        ),
        None
    );
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "turnId": "u", "questions": [{ "id": "q", "header": "h", "question": "x" }] })
        ),
        None
    );
    // Non-array options (object/string) -> None
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "turnId": "u", "itemId": "i", "questions": [{ "id": "q", "header": "h", "question": "x", "options": {} }] })
        ),
        None
    );
    // Option missing description -> None
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "turnId": "u", "itemId": "i", "questions": [{ "id": "q", "header": "h", "question": "x", "options": [{ "label": "A" }] }] })
        ),
        None
    );
    // Question missing header -> None
    assert_eq!(
        ask_of(
            "1",
            &json!({ "threadId": "t", "turnId": "u", "itemId": "i", "questions": [{ "id": "q", "question": "x" }] })
        ),
        None
    );
}

#[test]
fn served_status_and_settings_serialize_with_expected_wire_keys() {
    let status = ServedStatus {
        thread_id: "thread-9".to_owned(),
        context: Some(PaneContext {
            used: 500.0,
            window: Some(128_000.0),
        }),
        model: Some("gpt-5".to_owned()),
        settings: Some(ServedThreadSettings {
            model: Some("gpt-5".to_owned()),
            effort: Some("high".to_owned()),
            plan: Some(false),
            initial: Some(true),
        }),
    };
    let v = serde_json::to_value(&status).expect("serialize");
    assert_eq!(v["threadId"], "thread-9");
    assert_eq!(v["context"]["used"], 500);
    assert_eq!(v["context"]["window"], 128_000);
    assert_eq!(v["settings"]["plan"], false);
    assert_eq!(v["settings"]["initial"], true);
}
