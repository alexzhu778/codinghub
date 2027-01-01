//! 1:1 port of `ovis/server/acp/question-form.test.ts` (with 9-engine pruning for `gjc`).

use ovis_acp_tasks::{QuestionAudience, has_question_forms, question_form};
use serde_json::{Map, Value, json};

const COLOR: &str = "Red or blue?";

fn choice(value: &str) -> Value {
    json!({ "const": value, "title": "Blue" })
}

fn select(value: &str) -> Value {
    json!({ "type": "string", "oneOf": [choice(value)] })
}

fn form(properties: Value) -> Map<String, Value> {
    json!({
        "mode": "form",
        "toolCallId": "tool-1",
        "message": COLOR,
        "requestedSchema": {
            "type": "object",
            "properties": properties
        }
    })
    .as_object()
    .cloned()
    .unwrap()
}

// Original test: "keeps the claude question's wire value behind its display label"
#[test]
fn keeps_the_claude_question_wire_value_behind_its_display_label() {
    let req = form(json!({
        "question_0": select("Blue"),
        "question_0_custom": { "type": "string" }
    }));
    let parsed = question_form("claude", &req).expect("claude form should validate");
    assert_eq!(parsed.audience, QuestionAudience::Parent);
    assert_eq!(parsed.fields.len(), 1);
    assert_eq!(parsed.fields[0].prompt, COLOR);
    assert_eq!(parsed.fields[0].choices[0].label, "Blue");
    assert_eq!(parsed.fields[0].choices[0].value, "Blue");
    assert_eq!(
        parsed.fields[0].custom.as_deref(),
        Some("question_0_custom")
    );
}

// Original test: "keeps the agy question's wire value behind its display label"
#[test]
fn keeps_the_agy_question_wire_value_behind_its_display_label() {
    let req = form(json!({
        "q1": {
            "type": "string",
            "oneOf": [choice("2")],
            "title": COLOR
        },
        "q1_other": { "type": "string" }
    }));
    let parsed = question_form("agy", &req).expect("agy form should validate");
    assert_eq!(parsed.audience, QuestionAudience::Parent);
    assert_eq!(parsed.fields.len(), 1);
    assert_eq!(parsed.fields[0].prompt, COLOR);
    assert_eq!(parsed.fields[0].choices[0].label, "Blue");
    assert_eq!(parsed.fields[0].choices[0].value, "2");
    assert_eq!(parsed.fields[0].custom.as_deref(), Some("q1_other"));
}

// Original test: "keeps the gjc question's wire value behind its display label"
// 9-engine pruning: `gjc` is outside the 9 supported engines and is pruned.
#[test]
fn prunes_gjc_question_form_under_nine_engine_rule() {
    let mut req = form(json!({
        "value": select("option:0")
    }));
    req.remove("toolCallId");
    assert!(!has_question_forms("gjc"));
    assert_eq!(question_form("gjc", &req), None);
}

// Original test: "keeps the codex question's wire value behind its display label"
#[test]
fn keeps_the_codex_question_wire_value_behind_its_display_label() {
    let mut req = form(json!({
        "color": {
            "type": "string",
            "oneOf": [choice("Blue")],
            "title": COLOR,
            "_meta": { "codex": { "isSecret": false, "isOther": false } }
        }
    }));
    req.insert(
        "_meta".to_owned(),
        json!({ "codex": { "autoResolutionMs": null } }),
    );
    let parsed = question_form("codex", &req).expect("codex form should validate");
    assert_eq!(parsed.audience, QuestionAudience::Parent);
    assert_eq!(parsed.fields.len(), 1);
    assert_eq!(parsed.fields[0].prompt, COLOR);
    assert_eq!(parsed.fields[0].choices[0].label, "Blue");
    assert_eq!(parsed.fields[0].choices[0].value, "Blue");
}

// Original test: "does not expose Codex secret input even in an otherwise supported free-text field"
#[test]
fn does_not_expose_codex_secret_input_even_in_supported_free_text_field() {
    let make_input = |is_secret: bool| {
        let mut req = form(json!({
            "secret": {
                "type": "string",
                "title": "Your reply",
                "_meta": { "codex": { "isSecret": is_secret, "isOther": false } }
            }
        }));
        req.insert(
            "_meta".to_owned(),
            json!({ "codex": { "autoResolutionMs": null } }),
        );
        req
    };
    assert_eq!(
        question_form("codex", &make_input(false)).map(|f| f.audience),
        Some(QuestionAudience::Parent)
    );
    assert_eq!(question_form("codex", &make_input(true)), None);
}

// Original test: "presents OpenCode fields in numerical order after the keeper sorts object keys"
#[test]
fn presents_opencode_fields_in_numerical_order_after_keeper_sorts_object_keys() {
    let keys: Vec<String> = (0..11).map(|n| format!("q{n}")).collect();
    let mut sorted_keys = keys.clone();
    sorted_keys.sort();
    let mut props = Map::new();
    for key in &sorted_keys {
        props.insert(
            key.clone(),
            json!({
                "type": "string",
                "oneOf": [choice(key)],
                "description": key
            }),
        );
    }
    let req = form(Value::Object(props));
    let parsed = question_form("opencode", &req).expect("opencode form should validate");
    let prompts: Vec<String> = parsed.fields.into_iter().map(|f| f.prompt).collect();
    assert_eq!(prompts, keys);
}

// Original test: "keeps GJC's free-text follow-up with the person who chose Other"
// 9-engine pruning: `gjc` free-text follow-up is pruned.
#[test]
fn prunes_gjc_free_text_follow_up_under_nine_engine_rule() {
    let req = json!({
        "mode": "form",
        "message": "What color?",
        "requestedSchema": {
            "type": "object",
            "properties": { "value": { "type": "string" } },
            "required": ["value"]
        }
    })
    .as_object()
    .cloned()
    .unwrap();
    assert_eq!(question_form("gjc", &req), None);
}
