//! Port of `ovis/server/muse.test.ts` & `ovis/server/muse.parser.property.test.ts`
//! (100% self-contained using crate-local `tests/fixtures/muse/`).

use std::fs;
use std::path::{Path, PathBuf};

use ovis_conversation_and_ledgers::conversation_shared::{FileIdValue, FileIdentity, read_bound};
use ovis_conversation_and_ledgers::protocol::TurnRole;
use ovis_devin_muse_pack::{
    MuseResult, MuseUnavailable, muse_model, muse_prompt, muse_result, muse_session,
    muse_session_live, muse_tool_output, parse_muse_transcript,
};
use serde_json::{Map, Value, json};
use tempfile::TempDir;

const FICTION: &str = "00000000-0000-7000-8000-000000000001";
const RECORDED: &str = "01a17441-bc95-7e23-b488-988dceb829cd";

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("muse")
        .join(name)
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixture_path(name)).expect("read muse fixture")
}

fn log_at(root: &Path, session: &str, log: &str) -> PathBuf {
    let dir = root.join(session);
    fs::create_dir_all(&dir).expect("mkdir session");
    let path = dir.join("session.jsonl");
    fs::write(&path, log).expect("write log");
    path
}

#[test]
fn reads_prompts_reasoning_answers_tool_results_and_compaction_from_native_records() {
    let fixture = read_fixture("session.jsonl");
    let turns = parse_muse_transcript(&fixture, FICTION).expect("parse fiction");
    let shapes: Vec<(TurnRole, Vec<String>)> = turns
        .iter()
        .map(|t| {
            (
                t.role.clone(),
                t.parts
                    .iter()
                    .map(|p| p["kind"].as_str().unwrap_or("").to_string())
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        shapes,
        vec![
            (TurnRole::User, vec!["text".to_string()]),
            (
                TurnRole::Assistant,
                vec![
                    "thinking", "text", "tool", "tool", "tool", "tool", "tool", "text",
                ]
                .into_iter()
                .map(str::to_string)
                .collect()
            ),
            (TurnRole::User, vec!["text".to_string()]),
            (TurnRole::User, vec!["compact".to_string()]),
            (TurnRole::Assistant, vec!["text".to_string()]),
        ]
    );

    assert_eq!(
        turns[0].parts,
        vec![json!({"kind": "text", "text": "Count the lines in notes.txt"})]
    );
    assert_eq!(
        turns[1].parts[1],
        json!({"kind": "text", "text": "Counting the lines now.", "phase": "commentary"})
    );
    assert_eq!(
        turns[1].parts.last().expect("last part"),
        &json!({"kind": "text", "text": "notes.txt has 3 lines.", "phase": "final_answer"})
    );

    let tools: Vec<&Value> = turns[1]
        .parts
        .iter()
        .filter(|p| p["kind"] == "tool")
        .collect();
    assert_eq!(tools.len(), 5);
    assert_eq!(tools[0]["name"], "bash");
    assert_eq!(tools[0]["summary"], "Count the lines");
    assert_eq!(tools[0]["output"], "3 notes.txt\n");
    assert_eq!(tools[0].get("error"), None);
    assert_eq!(tools[1]["name"], "read_file");
    assert_eq!(tools[1]["summary"], "notes.txt");
    assert_eq!(tools[1]["output"], "one\ntwo\nthree\n");
    assert_eq!(tools[2]["error"], json!(true));
    assert_eq!(
        tools[3]["output"],
        "tool denied: the user declined this command"
    );
    assert_eq!(tools[3]["error"], json!(true));
    let long_out = tools[4]["output"].as_str().expect("long output");
    assert!(long_out.ends_with("\n\u{2026} trimmed"));
    assert_eq!(tools[4]["output_ref"], "call_05");
    let expected_len: usize = (1..=1200).map(|n| format!("{n}\n").len()).sum();
    assert_eq!(tools[4]["output_size"], json!(expected_len));
    assert_eq!(
        turns[3].parts[0],
        json!({"kind": "compact", "text": "The user counted the lines of notes.txt: 3."})
    );
}

#[test]
fn orphan_result_keeps_output_on_its_own_row_and_unnamed_strips_ref() {
    let fixture = read_fixture("session.jsonl");
    let batch = fixture
        .trim_end()
        .split('\n')
        .find(|line| line.contains("\"call_01\"") && line.contains("tool_result_batch_committed"))
        .expect("batch line");
    let turns = parse_muse_transcript(batch, FICTION).expect("parse batch");
    let tools: Vec<&Value> = turns
        .iter()
        .flat_map(|t| t.parts.iter())
        .filter(|p| p["kind"] == "tool")
        .collect();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "Tool output");
    assert_eq!(tools[0]["output"], "3 notes.txt\n");
    assert_eq!(tools[1]["output"], "one\ntwo\nthree\n");

    let unnamed_line = batch
        .replace("\"tool_call_id\":\"call_01\"", "\"tool_call_id\":\"\"")
        .replace("3 notes.txt", &"x".repeat(5000));
    let unnamed_turns = parse_muse_transcript(&unnamed_line, FICTION).expect("parse unnamed");
    let first_tool = unnamed_turns
        .iter()
        .flat_map(|t| t.parts.iter())
        .find(|p| p["kind"] == "tool")
        .expect("tool");
    assert!(first_tool["output"].as_str().expect("str").len() < 5000);
    assert!(first_tool.get("output_ref").is_none());
    assert!(first_tool.get("output_size").is_none());
}

#[test]
fn only_run_completing_on_plain_answer_marks_it_final() {
    let fixture = read_fixture("session.jsonl");
    let lines: Vec<&str> = fixture.trim_end().split('\n').collect();
    let end = lines
        .iter()
        .position(|line| line.contains("\"terminal\":\"completed\""))
        .expect("terminal completed");

    let before_end = parse_muse_transcript(&lines[..end].join("\n"), FICTION).expect("before");
    assert_eq!(
        before_end.last().expect("t").parts.last().expect("p"),
        &json!({"kind": "text", "text": "notes.txt has 3 lines."})
    );

    let failed_end = lines[end].replace("\"terminal\":\"completed\"", "\"terminal\":\"failed\"");
    let mut with_failed = lines[..end].to_vec();
    with_failed.push(&failed_end);
    let failed = parse_muse_transcript(&with_failed.join("\n"), FICTION).expect("failed");
    assert_eq!(
        failed.last().expect("t").parts.last().expect("p"),
        &json!({"kind": "text", "text": "notes.txt has 3 lines."})
    );

    let commentary = lines
        .iter()
        .copied()
        .find(|line| line.contains("\"phase\":\"commentary\""))
        .expect("commentary");
    let comm_turns = parse_muse_transcript(&[lines[2], commentary, lines[end]].join("\n"), FICTION)
        .expect("commentary");
    assert_eq!(
        comm_turns.last().expect("t").parts.last().expect("p"),
        &json!({"kind": "text", "text": "Counting the lines now.", "phase": "commentary"})
    );

    let call = lines
        .iter()
        .copied()
        .find(|line| line.contains("assistant_tool_calls_committed"))
        .expect("call");
    let tool_turns =
        parse_muse_transcript(&[lines[2], call, lines[end]].join("\n"), FICTION).expect("tool");
    assert_eq!(
        tool_turns.last().expect("t").parts.last().expect("p")["kind"],
        "tool"
    );
}

#[test]
fn unwraps_result_envelopes_and_harness_verdicts() {
    assert_eq!(
        muse_result(r#"{"output":"ok","exit_code":0}"#),
        MuseResult {
            text: "ok".to_string(),
            error: false,
        }
    );
    assert_eq!(
        muse_result(r#"{"output":"","exit_code":2}"#),
        MuseResult {
            text: String::new(),
            error: true,
        }
    );
    assert_eq!(
        muse_result(r#"{"status":"done","summary":"found it"}"#),
        MuseResult {
            text: r#"{"status":"done","summary":"found it"}"#.to_string(),
            error: false,
        }
    );
    assert_eq!(
        muse_result("tool failed: timed out"),
        MuseResult {
            text: "tool failed: timed out".to_string(),
            error: true,
        }
    );
    assert_eq!(
        muse_result("plain text"),
        MuseResult {
            text: "plain text".to_string(),
            error: false,
        }
    );
}

#[test]
fn reads_recorded_1_4_13_session_model_tool_output_and_live_flag() {
    let recorded = read_fixture("recorded-1.4.13.jsonl");
    let turns = parse_muse_transcript(&recorded, RECORDED).expect("parse recorded");
    let shapes: Vec<(TurnRole, Vec<String>)> = turns
        .iter()
        .map(|t| {
            (
                t.role.clone(),
                t.parts
                    .iter()
                    .map(|p| {
                        let k = p["kind"].as_str().unwrap_or("");
                        if k == "text"
                            && let Some(phase) = p.get("phase").and_then(Value::as_str)
                        {
                            format!("text:{phase}")
                        } else {
                            k.to_string()
                        }
                    })
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        shapes,
        vec![
            (TurnRole::User, vec!["text".to_string()]),
            (
                TurnRole::Assistant,
                vec![
                    "thinking",
                    "text:commentary",
                    "tool",
                    "tool",
                    "tool",
                    "thinking",
                    "text:final_answer",
                ]
                .into_iter()
                .map(str::to_string)
                .collect()
            ),
            (TurnRole::User, vec!["text".to_string()]),
            (
                TurnRole::Assistant,
                vec!["text:commentary", "tool", "text:final_answer"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            ),
            (TurnRole::User, vec!["text".to_string()]),
            (
                TurnRole::Assistant,
                vec!["tool", "text:final_answer"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            ),
        ]
    );

    let lines: Vec<&str> = recorded.split('\n').collect();
    let switched = lines
        .iter()
        .position(|line| line.contains("\"command\":\"/model\""))
        .expect("model switch");
    assert_eq!(
        muse_model(&lines[..switched].join("\n"), None),
        Some("muse-spark-1.3".to_string())
    );
    assert_eq!(
        muse_model(&recorded, None),
        Some("muse-spark-1.2".to_string())
    );

    let tmp = TempDir::new().expect("tempdir");
    let path = log_at(tmp.path(), RECORDED, &recorded);
    assert_eq!(muse_session(&path), RECORDED);
    assert_eq!(
        muse_tool_output(&path, "call_01a1744243497078923c0e3306f4900d"),
        Some("ls: missing-folder: No such file or directory\n".to_string())
    );
    assert_eq!(muse_tool_output(&path, "call_missing"), None);
    assert!(!muse_session_live(&path));

    // Bound mismatch returns None
    let mismatched = read_bound(
        &[(
            path.clone(),
            FileIdentity::new(FileIdValue::Unsigned(0), FileIdValue::Unsigned(0)),
        )],
        || muse_tool_output(&path, "call_01a1744243497078923c0e3306f4900d"),
    );
    assert_eq!(mismatched, None);

    fs::write(&path, format!("{}\n", lines[..lines.len() - 2].join("\n"))).expect("truncate");
    assert!(muse_session_live(&path));
}

#[test]
fn reads_recorded_1_4_13_main_fork_side_and_rewind_sessions() {
    let brief = |turns: Vec<ovis_conversation_and_ledgers::protocol::ConversationTurn>| {
        turns
            .into_iter()
            .map(|t| {
                let parts: Vec<String> = t
                    .parts
                    .into_iter()
                    .map(|p| {
                        let k = p["kind"].as_str().unwrap_or("");
                        if k == "tool" {
                            format!("tool:{}", p["name"].as_str().unwrap_or(""))
                        } else if k == "text"
                            && p.get("phase").and_then(Value::as_str) != Some("commentary")
                        {
                            p["text"].as_str().unwrap_or("").to_string()
                        } else {
                            k.to_string()
                        }
                    })
                    .collect();
                (t.role, parts)
            })
            .collect::<Vec<_>>()
    };

    let main_log = read_fixture("recorded-1.4.13-main.jsonl");
    assert_eq!(
        brief(parse_muse_transcript(&main_log, "01a17b25-1a12-79d2-85c7-c69a93734997").expect("main")),
        vec![
            (TurnRole::User, vec!["[Image #1]  What color is this picture? Answer in one word.".to_string()]),
            (TurnRole::Assistant, vec!["text", "tool:read_file", "text", "tool:bash", "tool:bash", "tool:bash", "thinking", "Green"].into_iter().map(str::to_string).collect()),
            (TurnRole::User, vec!["How many items does shed.txt list? Answer with the number only.".to_string()]),
            (TurnRole::Assistant, vec!["text", "tool:read_file", "3"].into_iter().map(str::to_string).collect()),
            (TurnRole::User, vec!["Start one subagent that counts the lines in notes.txt, wait for it, then tell me its number.".to_string()]),
            (TurnRole::Assistant, vec!["text", "tool:subagent_spawn", "text", "tool:subagent_wait", "3"].into_iter().map(str::to_string).collect()),
        ]
    );

    let fork_log = read_fixture("recorded-1.4.13-fork.jsonl");
    assert_eq!(
        brief(
            parse_muse_transcript(&fork_log, "01a17b27-16af-7d23-b6e3-359822f02bba").expect("fork")
        ),
        vec![
            (
                TurnRole::User,
                vec!["In this fork, which line of notes.txt mentions water? Quote it.".to_string()]
            ),
            (
                TurnRole::Assistant,
                vec!["text", "tool:read_file", "- water every other day"]
                    .into_iter()
                    .map(str::to_string)
                    .collect()
            ),
        ]
    );

    let side_log = read_fixture("recorded-1.4.13-side.jsonl");
    assert_eq!(
        brief(
            parse_muse_transcript(&side_log, "01a17b28-dbc2-7c40-ac12-4284736f2d0f").expect("side")
        ),
        vec![(
            TurnRole::Assistant,
            vec![
                "A rake gathers leaves and debris into piles and levels or loosens the soil."
                    .to_string()
            ]
        )]
    );

    let rewind_log = read_fixture("recorded-1.4.13-rewind.jsonl");
    assert_eq!(
        brief(parse_muse_transcript(&rewind_log, "01a17b29-b9c6-7f72-ade5-8ccfc373f2f3").expect("rewind")),
        vec![
            (TurnRole::User, vec!["[Image #1]  What color is this picture? Answer in one word.".to_string()]),
            (TurnRole::User, vec!["How many items does shed.txt list? Answer with the number only. Then name them.".to_string()]),
            (TurnRole::Assistant, vec!["text", "tool:read_file", "thinking", "3\nrake, hose, seeds"].into_iter().map(str::to_string).collect()),
        ]
    );
}

#[test]
fn refuses_unknown_log_shapes_and_tolerates_incomplete_final_line() {
    let recorded = read_fixture("recorded-1.4.13.jsonl");
    let fixture = read_fixture("session.jsonl");
    let find_line = |mark: &str| {
        recorded
            .split('\n')
            .find(|line| line.contains(mark))
            .expect("line")
            .to_string()
    };
    let prompt = find_line("\"runtime.user_intent.accepted\"");
    let cut = prompt[..prompt.find("\"model_messages\"").expect("mm")].to_string();
    let compaction = fixture
        .split('\n')
        .find(|line| line.contains("\"context_compaction_installed\""))
        .expect("compaction")
        .replace(FICTION, RECORDED);

    let refused = vec![
        prompt.replace("{\"schema_version\":1,", "{\"schema_version\":2,"),
        "not a record".to_string(),
        cut.clone(),
        find_line("\"payload_type\":\"command.invoked\"")
            .replace("\"command.invoked\"", "\"command.invoked_v2\""),
        find_line("\"assistant_message_committed\"").replace(
            "\"assistant_message_committed\"",
            "\"assistant_message_final\"",
        ),
        find_line("\"assistant_message_committed\"")
            .replace("\"kind\":\"run\"", "\"kind\":\"later\""),
        prompt.replace(
            "\"model_messages\":[",
            "\"model_messages\":\"moved\",\"messages\":[",
        ),
        prompt.replace(
            "\"model_messages\":[{\"content\":[{\"kind\":\"text\"",
            "\"model_messages\":[{\"content\":[{\"kind\":\"video\"",
        ),
        find_line("\"assistant_tool_calls_committed\"").replace("\"name\":", "\"tool_name\":"),
        find_line("\"tool_result_batch_committed\"").replace("\"text\":", "\"output\":"),
        compaction.replace("\"summary_text\"", "\"handoff_text\""),
        compaction.replace("\"text\":", "\"summary\":"),
        prompt.replace(RECORDED, FICTION),
    ];

    for added in &refused {
        let res = parse_muse_transcript(&format!("{recorded}{added}\n"), RECORDED);
        assert_eq!(res, Err(MuseUnavailable), "should refuse: {added}");
    }

    // Valid compaction line is accepted.
    let with_compaction =
        parse_muse_transcript(&format!("{recorded}{compaction}\n"), RECORDED).expect("compaction");
    assert_eq!(
        with_compaction.last().expect("t").parts[0]["kind"],
        "compact"
    );

    // Incomplete final line (no trailing newline) is ignored.
    let expected = parse_muse_transcript(&recorded, RECORDED).expect("base");
    let with_cut = parse_muse_transcript(&format!("{recorded}{cut}"), RECORDED).expect("cut");
    assert_eq!(with_cut, expected);

    // Tool output from mismatched session folder returns None.
    let tmp = TempDir::new().expect("tempdir");
    let other = log_at(tmp.path(), FICTION, &recorded);
    assert_eq!(
        muse_tool_output(&other, "call_01a1744243497078923c0e3306f4900d"),
        None
    );
}

#[test]
fn prompt_of_pictures_alone_shows_muse_image_labels() {
    let recorded = read_fixture("recorded-1.4.13.jsonl");
    let prompt_line = recorded
        .split('\n')
        .find(|line| line.contains("\"runtime.user_intent.accepted\""))
        .expect("prompt");
    let mut prompt: Map<String, Value> = serde_json::from_str(prompt_line).expect("json");
    let picture = json!({
        "kind": "asset",
        "asset": {
            "schema_version": 1,
            "algorithm": "sha256",
            "digest": "0".repeat(64),
            "media_type": "image/png",
            "byte_length": 1,
            "width": 1,
            "height": 1
        }
    });
    prompt["payload"]["model_messages"][0]["content"] =
        json!([{"kind": "text", "text": ""}, picture.clone(), picture]);
    assert_eq!(
        muse_prompt(&prompt),
        Some("[Image #1] [Image #2]".to_string())
    );
    let serialized = format!("{}\n", Value::Object(prompt));
    let turns = parse_muse_transcript(&serialized, RECORDED).expect("parse pictures");
    assert_eq!(
        turns[0].parts,
        vec![json!({"kind": "text", "text": "[Image #1] [Image #2]"})]
    );
}

#[test]
fn property_appending_valid_records_preserves_prefix_turns_and_tool_outputs() {
    let recorded = read_fixture("recorded-1.4.13.jsonl");
    let name_line = recorded
        .split('\n')
        .find(|row| row.contains("\"payload_type\":\"session.name.changed\""))
        .expect("name line");
    let base_turns = parse_muse_transcript(&recorded, RECORDED).expect("base");
    for extra in [1usize, 5, 13, 27, 40] {
        let mut combined = recorded.clone();
        for _ in 0..extra {
            combined.push_str(name_line);
            combined.push('\n');
        }
        let turns = parse_muse_transcript(&combined, RECORDED).expect("appended");
        assert_eq!(turns, base_turns);
    }
}
