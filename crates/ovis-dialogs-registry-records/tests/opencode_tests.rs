use serde_json::{Map, Value};

use ovis_dialogs_registry_records::core_compat::shared::{
    AnswerStep, CardTextVar, ListMode, OpenCodePermissionDecision, PromptKind, ReaderContext,
    RereadMode, TypedEditorAnswer,
};
use ovis_dialogs_registry_records::live::parse_prompt;
use ovis_dialogs_registry_records::opencode::{
    OpenCodePermissionRequest, native_permission_reader, native_question_reader,
    open_code_permission_prompt, opencode_v1_custom_editor_matches, opencode_v1_question_active,
    parse_opencode_v1_question, v1_question_reader,
};
use ovis_dialogs_registry_records::registry::{reader_for, readers_for};

fn load_v1_fixture(name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/opencode-question-1.2.27-{name}.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).expect("fixture should exist")
}

fn load_recorded_permissions() -> Vec<OpenCodePermissionRequest> {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/opencode-permission-2.2.2.json"
    ));
    let v: Value = serde_json::from_str(raw).expect("valid permission fixture json");
    v["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["type"] == "permission.asked")
        .map(|e| serde_json::from_value(e["data"].clone()).expect("valid permission request"))
        .collect()
}

fn recorded_request(action: &str) -> OpenCodePermissionRequest {
    let all = load_recorded_permissions();
    let mut req = all
        .into_iter()
        .find(|r| r.action == action)
        .expect("action present in fixture");
    if action == "shell" {
        let mut input = Map::new();
        input.insert("command".to_string(), Value::String("ls -la .".to_string()));
        req.input = Some(input);
    }
    req
}

#[derive(serde::Deserialize)]
struct CommandFixtureFile {
    cases: Vec<CommandFixtureCase>,
}

#[derive(serde::Deserialize)]
struct CommandFixtureCase {
    condition: String,
    executed: String,
    permission: Value,
    message: Value,
}

fn load_command_cases() -> Vec<CommandFixtureCase> {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/opencode-permission-command-2.2.2.json"
    ));
    let parsed: CommandFixtureFile = serde_json::from_str(raw).expect("valid command fixture");
    parsed.cases
}

// --- OpenCode native question reader ---

#[test]
fn opencode_native_question_reader_for_opencode_only_and_never_reads_screen() {
    let found = reader_for("opencode-question").expect("opencode-question registered");
    let native = native_question_reader();
    assert_eq!(found.id, native.id);
    assert_eq!(found.reread, RereadMode::BeforeCommit);
    assert_eq!(found.list, ListMode::None);
    assert!(
        readers_for("opencode")
            .iter()
            .any(|r| r.id == "opencode-question")
    );
    assert!(
        !readers_for("claude")
            .iter()
            .any(|r| r.id == "opencode-question")
    );
    let ctx = ReaderContext::for_agent("opencode");
    assert!(native.parse("┃ Asked 1 question\n┃ 1. Yes", &ctx).is_none());
}

// --- OpenCode 1.x question prompt read off the screen (#1386) ---

#[test]
fn opencode_v1_reads_recorded_single_question_wide() {
    let prompt = parse_prompt("opencode", &load_v1_fixture("single-wide"), None, false)
        .expect("should parse wide fixture");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    assert_eq!(prompt.prompt.question, "Which color do you prefer?");
    assert!(!prompt.prompt.multi_select);
    assert_eq!(prompt.prompt.custom_option_index, Some(2));
    assert_eq!(prompt.prompt.options.len(), 3);
    assert_eq!(prompt.prompt.options[0].label, "Red");
    assert_eq!(
        prompt.prompt.options[0].description.as_deref(),
        Some("Warm and bold")
    );
    assert_eq!(prompt.prompt.options[1].label, "Blue");
    assert_eq!(
        prompt.prompt.options[1].description.as_deref(),
        Some("Calm and cool")
    );
    assert_eq!(prompt.prompt.options[2].label, "Type your own answer");
    assert_eq!(prompt.prompt.options[2].description, None);
}

#[test]
fn opencode_v1_reads_recorded_single_question_narrow() {
    let prompt = parse_prompt("opencode", &load_v1_fixture("single-narrow"), None, false)
        .expect("should parse narrow fixture");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    assert_eq!(prompt.prompt.question, "Which color do you prefer?");
    assert!(!prompt.prompt.multi_select);
    assert_eq!(prompt.prompt.custom_option_index, Some(2));
    assert_eq!(prompt.prompt.options.len(), 3);
    assert_eq!(prompt.prompt.options[0].label, "Red");
    assert_eq!(
        prompt.prompt.options[0].description.as_deref(),
        Some("Warm and bold")
    );
    assert_eq!(prompt.prompt.options[1].label, "Blue");
    assert_eq!(
        prompt.prompt.options[1].description.as_deref(),
        Some("Calm and cool")
    );
    assert_eq!(prompt.prompt.options[2].label, "Type your own answer");
    assert_eq!(prompt.prompt.options[2].description, None);
}

#[test]
fn opencode_v1_answers_with_row_digit_wide() {
    let prompt = parse_prompt("opencode", &load_v1_fixture("single-wide"), None, false)
        .expect("should parse wide");
    assert_eq!(
        prompt.option_steps.as_ref().expect("option_steps")[1],
        vec![AnswerStep::text("2")]
    );
    let custom_steps = prompt.custom_steps.as_ref().expect("custom_steps")("Green", None);
    assert_eq!(
        custom_steps,
        vec![
            AnswerStep::text("3"),
            AnswerStep::text("Green"),
            AnswerStep::keys(vec!["enter".to_string()])
        ]
    );
}

#[test]
fn opencode_v1_answers_with_row_digit_narrow() {
    let prompt = parse_prompt("opencode", &load_v1_fixture("single-narrow"), None, false)
        .expect("should parse narrow");
    assert_eq!(
        prompt.option_steps.as_ref().expect("option_steps")[1],
        vec![AnswerStep::text("2")]
    );
    let custom_steps = prompt.custom_steps.as_ref().expect("custom_steps")("Green", None);
    assert_eq!(
        custom_steps,
        vec![
            AnswerStep::text("3"),
            AnswerStep::text("Green"),
            AnswerStep::keys(vec!["enter".to_string()])
        ]
    );
}

#[test]
fn opencode_v1_reads_nothing_once_answered_wide() {
    assert!(parse_prompt("opencode", &load_v1_fixture("answered-wide"), None, false).is_none());
}

#[test]
fn opencode_v1_reads_nothing_once_answered_narrow() {
    assert!(parse_prompt("opencode", &load_v1_fixture("answered-narrow"), None, false).is_none());
}

#[test]
fn opencode_v1_is_opencode_reader_only() {
    assert_eq!(v1_question_reader().agents, vec!["opencode".to_string()]);
    assert!(parse_prompt("claude", &load_v1_fixture("single-wide"), None, false).is_none());
}

#[test]
fn opencode_v1_refuses_v2_form_with_field_header() {
    let raw = load_v1_fixture("single-wide");
    let mut lines: Vec<String> = raw.split('\n').map(ToString::to_string).collect();
    let q_idx = lines
        .iter()
        .position(|line| line.contains("Which color do you prefer?"))
        .expect("question line present");
    let header_line =
        lines[q_idx].replace("Which color do you prefer?", "Field 1 of 1 · 0/1 completed");
    let spacer = lines[q_idx - 1].clone();
    lines.insert(q_idx, spacer);
    lines.insert(q_idx, header_line);
    assert!(parse_prompt("opencode", &lines.join("\n"), None, false).is_none());
}

#[test]
fn opencode_v1_refuses_trailing_output_or_multi_question_footer() {
    let wide = load_v1_fixture("single-wide");
    let narrow = load_v1_fixture("single-narrow");
    assert!(
        parse_prompt(
            "opencode",
            &format!("{}\n  later output\n", wide.trim_end()),
            None,
            false
        )
        .is_none()
    );
    assert!(
        parse_prompt(
            "opencode",
            &wide.replace("enter submit", "enter confirm"),
            None,
            false
        )
        .is_none()
    );
    assert!(
        parse_prompt(
            "opencode",
            &narrow.replace("submit  ", "toggle  "),
            None,
            false
        )
        .is_none()
    );
}

#[test]
fn opencode_v1_refuses_non_sequential_rows() {
    let wide = load_v1_fixture("single-wide");
    assert!(parse_prompt("opencode", &wide.replace("2. Blue", "4. Blue"), None, false).is_none());
}

#[test]
fn opencode_v1_custom_editor_matches_typed_text_and_rejects_placeholder() {
    let wide = load_v1_fixture("single-wide");
    let prompt = parse_opencode_v1_question(&wide).expect("base prompt parses");
    assert!(opencode_v1_question_active(&wide));
    let with_typed = wide.replace(
        "┃  3. Type your own answer",
        "┃  3. Type your own answer\n┃     Emerald green",
    );
    assert!(opencode_v1_custom_editor_matches(
        &with_typed,
        &TypedEditorAnswer {
            prompt: &prompt,
            text: "Emerald green",
        }
    ));
    let with_placeholder = wide.replace(
        "┃  3. Type your own answer",
        "┃  3. Type your own answer\n┃     Type your own answer",
    );
    assert!(!opencode_v1_custom_editor_matches(
        &with_placeholder,
        &TypedEditorAnswer {
            prompt: &prompt,
            text: "Type your own answer",
        }
    ));
}

// --- OpenCode permission card ---

#[test]
fn opencode_permission_is_native_reader_and_reads_no_screen() {
    let found = reader_for("opencode-permission").expect("opencode-permission registered");
    let native = native_permission_reader();
    assert_eq!(found.id, native.id);
    assert_eq!(found.reread, RereadMode::BeforeCommit);
    let card = open_code_permission_prompt(&recorded_request("shell")).expect("shell card");
    assert_eq!(card.responder, "opencode-permission");
    assert!(
        native
            .parse(
                "┃ Permission request",
                &ReaderContext::for_agent("opencode")
            )
            .is_none()
    );
}

#[test]
fn opencode_permission_shows_command_patch_url_and_mcp_input() {
    let shell_card = open_code_permission_prompt(&recorded_request("shell")).expect("shell card");
    assert_eq!(shell_card.prompt.kind, PromptKind::Approval);
    assert_eq!(shell_card.prompt.body.as_deref(), Some("$ ls -la ."));

    let edit_req = recorded_request("edit");
    let edit_card = open_code_permission_prompt(&edit_req).expect("edit card");
    assert_eq!(
        edit_card
            .prompt
            .own_text
            .as_ref()
            .and_then(|o| o.question.as_ref())
            .and_then(|q| q.vars.as_ref())
            .and_then(|v| v.get("file")),
        Some(&CardTextVar::Str("hello.txt".to_string()))
    );
    let expected_patch = edit_req.metadata.as_ref().expect("metadata")["files"][0]["patch"]
        .as_str()
        .expect("patch str");
    assert_eq!(edit_card.prompt.body.as_deref(), Some(expected_patch));

    let fetch_card =
        open_code_permission_prompt(&recorded_request("webfetch")).expect("webfetch card");
    assert_eq!(fetch_card.prompt.body, None);
    assert_eq!(
        fetch_card
            .prompt
            .own_text
            .as_ref()
            .and_then(|o| o.question.as_ref())
            .and_then(|q| q.vars.as_ref())
            .and_then(|v| v.get("url")),
        Some(&CardTextVar::Str("https://example.com".to_string()))
    );

    let mcp_card = open_code_permission_prompt(&recorded_request("ovisfix_echo")).expect("mcp");
    let expected_json =
        serde_json::to_string_pretty(&serde_json::json!({"word": "hello"})).expect("json pretty");
    assert_eq!(
        mcp_card.prompt.body.as_deref(),
        Some(expected_json.as_str())
    );
    assert_eq!(
        mcp_card
            .prompt
            .own_text
            .as_ref()
            .and_then(|o| o.question.as_ref())
            .and_then(|q| q.vars.as_ref())
            .and_then(|v| v.get("tool")),
        Some(&CardTextVar::Str("ovisfix_echo".to_string()))
    );
}

#[test]
fn opencode_permission_offers_always_allow_only_when_save_nonempty() {
    let shell_card = open_code_permission_prompt(&recorded_request("shell")).expect("shell card");
    assert_eq!(
        shell_card
            .open_code_permission
            .as_ref()
            .expect("meta")
            .decisions,
        vec![
            OpenCodePermissionDecision::Once,
            OpenCodePermissionDecision::Always,
            OpenCodePermissionDecision::Reject
        ]
    );
    assert_eq!(
        shell_card
            .prompt
            .own_text
            .as_ref()
            .and_then(|o| o.descriptions.as_ref())
            .and_then(|d| d.get("1"))
            .and_then(|t| t.vars.as_ref())
            .and_then(|v| v.get("patterns")),
        Some(&CardTextVar::Str("ls *".to_string()))
    );

    let edit_card = open_code_permission_prompt(&recorded_request("edit")).expect("edit card");
    assert_eq!(
        edit_card
            .prompt
            .own_text
            .as_ref()
            .and_then(|o| o.descriptions.as_ref())
            .and_then(|d| d.get("1"))
            .and_then(|t| t.vars.as_ref())
            .and_then(|v| v.get("action")),
        Some(&CardTextVar::Str("edit".to_string()))
    );

    let mut no_save = recorded_request("shell");
    no_save.save = Some(Vec::new());
    let no_save_card = open_code_permission_prompt(&no_save).expect("no-save card");
    assert_eq!(
        no_save_card
            .open_code_permission
            .as_ref()
            .expect("meta")
            .decisions,
        vec![
            OpenCodePermissionDecision::Once,
            OpenCodePermissionDecision::Reject
        ]
    );
}

#[test]
fn opencode_permission_refuses_incomplete_edit_or_oversized_body() {
    let edit = recorded_request("edit");
    let file = edit.metadata.as_ref().expect("meta")["files"][0].clone();
    let mut bad_file = file.clone();
    bad_file["patch"] = Value::Number(7.into());
    let mut bad_edit = edit.clone();
    let mut meta = Map::new();
    meta.insert("files".to_string(), Value::Array(vec![file, bad_file]));
    bad_edit.metadata = Some(meta);
    assert!(open_code_permission_prompt(&bad_edit).is_none());

    let mut empty_edit = edit;
    empty_edit.metadata = Some(Map::new());
    assert!(open_code_permission_prompt(&empty_edit).is_none());

    let mut huge_shell = recorded_request("shell");
    let mut input = Map::new();
    input.insert(
        "command".to_string(),
        Value::String(format!("echo {}", "x".repeat(12_000))),
    );
    huge_shell.input = Some(input);
    assert!(open_code_permission_prompt(&huge_shell).is_none());
}

fn assert_command_case(condition: &str) {
    let cases = load_command_cases();
    let case = cases
        .into_iter()
        .find(|c| c.condition == condition)
        .expect("condition present");
    let source_id = case.permission["source"]["id"]
        .as_str()
        .expect("source id")
        .to_string();
    let input = case.message["data"]["content"]
        .as_array()
        .expect("content array")
        .iter()
        .find(|part| part["id"].as_str() == Some(source_id.as_str()))
        .expect("matching part")["state"]["input"]
        .as_object()
        .expect("input obj")
        .clone();
    let mut perm_obj = case.permission.as_object().expect("perm obj").clone();
    perm_obj.remove("source");
    let mut req: OpenCodePermissionRequest =
        serde_json::from_value(Value::Object(perm_obj)).expect("parse perm");
    req.input = Some(input);
    let card = open_code_permission_prompt(&req).expect("card parses");
    assert_eq!(
        card.prompt.body.as_deref(),
        Some(format!("$ {}", case.executed).as_str())
    );
}

#[test]
fn opencode_permission_shows_short_command_byte_for_byte() {
    assert_command_case("short");
}

#[test]
fn opencode_permission_shows_long_command_byte_for_byte() {
    assert_command_case("long");
}

#[test]
fn opencode_permission_shows_multi_command_byte_for_byte() {
    assert_command_case("multi");
}

#[test]
fn opencode_permission_shows_quote_command_byte_for_byte() {
    assert_command_case("quote");
}

#[test]
fn opencode_permission_makes_no_shell_card_without_call_input() {
    for case in load_command_cases() {
        let mut perm_obj = case.permission.as_object().expect("perm obj").clone();
        perm_obj.remove("source");
        let req: OpenCodePermissionRequest =
            serde_json::from_value(Value::Object(perm_obj)).expect("parse perm");
        assert!(open_code_permission_prompt(&req).is_none());
    }
}

#[test]
fn opencode_permission_distinct_request_id_yields_distinct_card_id() {
    let base = recorded_request("shell");
    let mut other = base.clone();
    other.id = "per_other".to_string();
    let c1 = open_code_permission_prompt(&base).expect("base");
    let c2 = open_code_permission_prompt(&other).expect("other");
    assert_ne!(c1.prompt.id, c2.prompt.id);
}
