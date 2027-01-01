use std::fs;
use std::path::PathBuf;

use ovis_copilot_reader::{
    CopilotAskRecord, CopilotRecord, copilot_other_editor, copilot_question,
    copilot_question_command, readers,
};
use ovis_dialogs_core::shared::{ListMode, PromptKind, ReaderContext, RereadMode};
use ovis_dialogs_registry_records::record::AgentRecord;
use serde_json::{Value, json};

fn fixture_str(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(rel);
    fs::read_to_string(path).unwrap()
}

#[test]
fn copilot_question_reader_registration_metadata() {
    let list = readers();
    assert_eq!(list.len(), 1);
    let r = &list[0];
    assert_eq!(r.id, "copilot-question");
    assert_eq!(r.agents, vec!["copilot"]);
    assert_eq!(r.priority, 20);
    assert_eq!(r.reread, RereadMode::EachMove);
    assert_eq!(r.list, ListMode::None);
    assert!(
        r.parse(
            &fixture_str("copilot-1.0.109-ask-32s.txt"),
            &ReaderContext::for_agent("copilot")
        )
        .is_none()
    );
}

#[test]
fn parses_recorded_copilot_109_and_121_question_fixtures() {
    let screen_109 = fixture_str("copilot-1.0.109-ask-32s.txt");
    let card_109 = copilot_question(&screen_109, "call-109").expect("1.0.109 ask should parse");
    assert_eq!(card_109.prompt.kind, PromptKind::Question);
    assert_eq!(card_109.prompt.question, "Which color?");
    let labels_109: Vec<&str> = card_109
        .prompt
        .options
        .iter()
        .map(|o| o.label.as_str())
        .collect();
    assert_eq!(labels_109, vec!["red", "blue", "Decline", "Cancel"]);
    assert_eq!(
        copilot_question_command(&card_109),
        r#"["Which color?",["red","blue"]]"#
    );
    assert_eq!(card_109.responder, "copilot-question");
    assert_eq!(card_109.reject_with_escape_index, Some(3));
    assert!(!copilot_other_editor(&screen_109));

    let screen_121 = fixture_str("copilot-1.0.121-ask.txt");
    let card_121 = copilot_question(&screen_121, "call-121").expect("1.0.121 ask should parse");
    assert_eq!(card_121.prompt.question, "Pick a color");
    assert!(card_121.prompt.body.is_some());
    assert_eq!(
        copilot_question_command(&card_121),
        r#"["Pick a color",["Red","Blue"]]"#
    );

    let screen_def = fixture_str("copilot-1.0.121-ask-default.txt");
    let card_def = copilot_question(&screen_def, "call-def").expect("1.0.121 default ask");
    assert_eq!(card_def.selected_index, 0);

    let screen_moved = fixture_str("copilot-1.0.121-ask-default-moved.txt");
    let card_moved = copilot_question(&screen_moved, "call-def").expect("1.0.121 moved ask");
    assert_eq!(card_moved.selected_index, 1);
    assert_eq!(card_def.prompt.id, card_moved.prompt.id);
}

#[test]
fn rejects_non_question_screens_and_detects_other_editor() {
    for non_q in [
        "copilot-1.0.109-composer.txt",
        "copilot-1.0.109-run-command.txt",
        "copilot-1.0.109-trust-logo-a.txt",
    ] {
        assert!(copilot_question(&fixture_str(non_q), "call").is_none());
    }

    let other_screen = concat!(
        "────────────────────────\n",
        " Copilot needs information.\n",
        " Pick one\n",
        "\n",
        " Color:\n",
        "   Red\n",
        " ❯ Other (type your answer below)\n",
        "\n",
        " ↑/↓ select · enter accept · ctrl+d decline · esc cancel\n",
        "────────────────────────\n",
        "────────────────────────\n",
    );
    assert!(copilot_other_editor(other_screen));
    assert!(copilot_question(other_screen, "call").is_none());
}

#[test]
fn copilot_record_tracks_permission_requests_and_matches_dialog_box() {
    let rec = CopilotRecord;
    let shape = rec.shape();
    assert!(shape.dialog.unwrap().is_match("╭──────────╮"));
    assert!(!shape.dialog.unwrap().is_match("──────────"));

    let open_line = serde_json::to_string(&json!({
        "type": "permission.requested",
        "data": {
            "requestId": "req-1",
            "permissionRequest": { "fullCommandText": "touch am-short.flag" }
        }
    }))
    .unwrap();
    let close_line = serde_json::to_string(&json!({
        "type": "permission.completed",
        "data": { "requestId": "req-1" }
    }))
    .unwrap();
    let user_line = serde_json::to_string(&json!({
        "type": "user.message",
        "data": { "content": "next" }
    }))
    .unwrap();

    let pending = rec.pending(&open_line).expect("open permission");
    assert_eq!(pending.id, "req-1");
    assert_eq!(pending.command, "touch am-short.flag");

    assert!(rec.pending(&format!("{open_line}\n{close_line}")).is_none());
    assert!(rec.pending(&format!("{open_line}\n{user_line}")).is_none());

    // Verify record-cards/copilot.json fixture screens contain the dialog box marker
    let cards: Value = serde_json::from_str(&fixture_str("record-cards/copilot.json")).unwrap();
    let turns = cards["turns"].as_array().unwrap();
    assert!(!turns.is_empty());
    assert!(turns.iter().any(|t| {
        t["screen"]
            .as_str()
            .is_some_and(|s| s.lines().any(|l| shape.dialog.unwrap().is_match(l.trim())))
    }));
}

#[test]
fn copilot_ask_record_supports_choices_enum_enumnames_oneof_and_filters() {
    let ask = CopilotAskRecord;

    // 1. Direct choices + question
    let direct = serde_json::to_string(&json!({
        "type": "tool.execution_start",
        "data": {
            "toolName": "ask_user",
            "toolCallId": "ask-1",
            "arguments": { "question": " Which color? ", "choices": ["red", "blue"] }
        }
    }))
    .unwrap();
    let p1 = ask.pending(&direct).unwrap();
    assert_eq!(p1.id, "ask-1");
    assert_eq!(p1.command, r#"["Which color?",["red","blue"]]"#);

    // 2. requestedSchema with oneOf (title / const)
    let one_of = serde_json::to_string(&json!({
        "type": "tool.execution_start",
        "data": {
            "toolName": "ask_user",
            "toolCallId": "ask-2",
            "arguments": {
                "message": "Pick a color",
                "requestedSchema": {
                    "properties": {
                        "color": {
                            "type": "string",
                            "oneOf": [
                                { "title": "Red", "const": "r" },
                                { "const": "Blue" }
                            ]
                        }
                    }
                }
            }
        }
    }))
    .unwrap();
    let p2 = ask.pending(&one_of).unwrap();
    assert_eq!(p2.id, "ask-2");
    assert_eq!(p2.command, r#"["Pick a color",["Red","Blue"]]"#);

    // 3. Ignores ephemeral, child agentId, parentToolCallId
    let ignored = [
        serde_json::to_string(&json!({
            "type": "tool.execution_start",
            "ephemeral": true,
            "data": { "toolName": "ask_user", "toolCallId": "e1", "arguments": { "question": "Q", "choices": ["A"] } }
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "type": "tool.execution_start",
            "agentId": "child",
            "data": { "toolName": "ask_user", "toolCallId": "e2", "arguments": { "question": "Q", "choices": ["A"] } }
        }))
        .unwrap(),
        serde_json::to_string(&json!({
            "type": "tool.execution_start",
            "data": { "toolName": "ask_user", "toolCallId": "e3", "parentToolCallId": "p1", "arguments": { "question": "Q", "choices": ["A"] } }
        }))
        .unwrap(),
    ]
    .join("\n");
    assert!(ask.pending(&ignored).is_none());

    // 4. Closed by human_response.recorded and cleared by session.abort
    let closed = format!(
        "{direct}\n{}",
        serde_json::to_string(&json!({
            "type": "human_response.recorded",
            "data": { "toolCallId": "ask-1" }
        }))
        .unwrap()
    );
    assert!(ask.pending(&closed).is_none());

    let aborted = format!(
        "{direct}\n{}",
        serde_json::to_string(&json!({
            "type": "session.abort",
            "data": {}
        }))
        .unwrap()
    );
    assert!(ask.pending(&aborted).is_none());
}
