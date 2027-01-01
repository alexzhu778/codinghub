use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

use ovis_conversation_and_ledgers::codex_images::MAX_IMAGE_BYTES;
use ovis_conversation_and_ledgers::protocol::TurnRole;
use ovis_copilot_reader::hmac::{ct_eq, hex_encode, hmac_sha256};
use ovis_copilot_reader::{
    CopilotPicture, RECORD_MAX, copilot_image, copilot_offset_output, copilot_output,
    copilot_prompt_opens, copilot_prompt_pictures, copilot_records, copilot_root_record,
    copilot_set_aside, parse_copilot_transcript,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn event_line(record_type: &str, data: Value, ts: Option<&str>) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("type".to_string(), json!(record_type));
    obj.insert("data".to_string(), data);
    if let Some(t) = ts {
        obj.insert("timestamp".to_string(), json!(t));
    }
    serde_json::to_string(&Value::Object(obj)).unwrap()
}

#[test]
fn hmac_sha256_matches_rfc4231_test_case_2() {
    let key = b"Jefe";
    let data = b"what do ya want for nothing?";
    let mac = hmac_sha256(key, &[data]);
    assert_eq!(
        hex_encode(&mac),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert!(ct_eq(&mac, &mac));
    let mut altered = mac;
    altered[0] ^= 1;
    assert!(!ct_eq(&mac, &altered));
}

#[test]
fn parses_persisted_messages_and_tool_rounds_once_with_failures() {
    let jsonl = [
        event_line(
            "session.start",
            json!({ "sessionId": "12aa83d8-48bc-41f2-a498-7055c5c44a01" }),
            Some("2026-10-21T00:00:00Z"),
        ),
        event_line(
            "user.message",
            json!({ "content": "Run checks", "parentAgentTaskId": "task-root" }),
            Some("2026-10-21T00:00:01Z"),
        ),
        event_line(
            "assistant.message",
            json!({
                "content": "Running now",
                "phase": "commentary",
                "toolRequests": [{
                    "toolCallId": "call-1",
                    "name": "bash",
                    "intentionSummary": "Run tests",
                    "arguments": { "command": "cargo test" }
                }]
            }),
            Some("2026-10-21T00:00:02Z"),
        ),
        event_line(
            "tool.execution_start",
            json!({ "toolCallId": "call-1", "toolName": "bash" }),
            Some("2026-10-21T00:00:03Z"),
        ),
        event_line(
            "tool.execution_complete",
            json!({
                "toolCallId": "call-1",
                "success": false,
                "result": { "content": "exit 1" }
            }),
            Some("2026-10-21T00:00:04Z"),
        ),
        event_line(
            "assistant.message",
            json!({ "content": "Tests failed.", "phase": "final_answer" }),
            Some("2026-10-21T00:00:05Z"),
        ),
        event_line(
            "assistant.turn_end",
            json!({}),
            Some("2026-10-21T00:00:06Z"),
        ),
    ]
    .join("\n");

    let turns = parse_copilot_transcript(&jsonl, None, None).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, TurnRole::User);
    assert_eq!(turns[0].parts[0]["text"], "Run checks");

    assert_eq!(turns[1].role, TurnRole::Assistant);
    assert_eq!(turns[1].end_ts.as_deref(), Some("2026-10-21T00:00:06Z"));
    assert_eq!(turns[1].parts.len(), 3);
    assert_eq!(turns[1].parts[0]["phase"], "commentary");
    assert_eq!(turns[1].parts[1]["kind"], "tool");
    assert_eq!(turns[1].parts[1]["summary"], "Run tests");
    assert_eq!(turns[1].parts[1]["output"], "exit 1");
    assert_eq!(turns[1].parts[1]["error"], true);
    assert_eq!(turns[1].parts[2]["text"], "Tests failed.");
    assert_eq!(turns[1].parts[2]["phase"], "final_answer");
}

#[test]
fn reads_redacted_recorded_cli_session_fixture() {
    let recorded = fs::read_to_string(fixture_path("copilot-recorded.jsonl")).unwrap();
    let turns = parse_copilot_transcript(&recorded, None, None).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].role, TurnRole::User);
    assert_eq!(turns[1].role, TurnRole::Assistant);
    assert!(
        turns[1]
            .parts
            .iter()
            .any(|p| p.get("kind").and_then(Value::as_str) == Some("tool"))
    );
}

#[test]
fn reads_interned_105_pictures_and_verifies_digests() {
    let path = fixture_path("copilot-pictures-1.0.105-events.jsonl");
    let raw = fs::read_to_string(&path).unwrap();
    let turns = parse_copilot_transcript(&raw, None, None).unwrap();
    let mut refs = Vec::new();
    for turn in &turns {
        for part in &turn.parts {
            if part.get("kind").and_then(Value::as_str) == Some("image")
                && let Some(r) = part.get("ref").and_then(Value::as_str)
            {
                refs.push((
                    part.get("media_type")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_string(),
                    r.to_string(),
                ));
            }
            if let Some(imgs) = part.get("images").and_then(Value::as_array) {
                for img in imgs {
                    refs.push((
                        img.get("media_type")
                            .and_then(Value::as_str)
                            .unwrap()
                            .to_string(),
                        img.get("ref").and_then(Value::as_str).unwrap().to_string(),
                    ));
                }
            }
        }
    }
    assert!(!refs.is_empty());

    let canonical = fs::canonicalize(&path).unwrap();
    for (media_type, ref_id) in &refs {
        let img = copilot_image(&canonical, ref_id).expect("fixture image must decode");
        assert_eq!(&img.media_type, media_type);
        let digest = hex_encode(&Sha256::digest(&img.bytes));
        assert_eq!(format!("copilot:{digest}"), *ref_id);
    }

    assert!(copilot_image(&canonical, "copilot:not-a-digest").is_none());
    assert!(copilot_image(&canonical, &format!("copilot:{}", "0".repeat(64))).is_none());
}

#[test]
fn prompt_pictures_and_opens_deduplicate_and_enforce_limits() {
    let digest = "a".repeat(64);
    let data = json!({
        "content": "   ",
        "attachments": [
            { "assetId": format!("sha256:{digest}"), "mimeType": "image/png", "byteLength": 128 },
            { "assetId": format!("sha256:{digest}"), "mimeType": "image/png", "byteLength": 128 },
            { "assetId": format!("sha256:{}", "b".repeat(64)), "mimeType": "image/svg+xml", "byteLength": 128 },
            { "assetId": format!("sha256:{}", "c".repeat(64)), "mimeType": "image/png", "byteLength": MAX_IMAGE_BYTES + 1 }
        ]
    });
    assert_eq!(
        copilot_prompt_pictures(&data),
        vec![CopilotPicture {
            media_type: "image/png".to_string(),
            ref_id: format!("copilot:{digest}"),
        }]
    );
    assert!(copilot_prompt_opens(&data));
    assert!(!copilot_prompt_opens(&json!({ "content": "\u{00A0}\t " })));
    assert!(copilot_prompt_opens(&json!({ "content": "\u{0085}" })));
}

#[test]
fn skips_child_agent_records_and_preserves_autopilot_summary_without_duplication() {
    let jsonl = [
        event_line(
            "user.message",
            json!({ "content": "Ship it" }),
            Some("2026-10-21T00:00:00Z"),
        ),
        event_line(
            "assistant.message",
            json!({ "content": "Child noise", "agentId": "sub-1" }),
            Some("2026-10-21T00:00:01Z"),
        ),
        event_line(
            "assistant.message",
            json!({
                "content": "All done",
                "toolRequests": [{
                    "toolCallId": "tc-1",
                    "name": "task_complete",
                    "arguments": { "summary": "All done" }
                }]
            }),
            Some("2026-10-21T00:00:02Z"),
        ),
        event_line(
            "tool.execution_complete",
            json!({ "toolCallId": "tc-1", "success": true, "result": { "content": "ok" } }),
            Some("2026-10-21T00:00:03Z"),
        ),
    ]
    .join("\n");

    let turns = parse_copilot_transcript(&jsonl, None, None).unwrap();
    assert_eq!(turns.len(), 2);
    let text_parts: Vec<&Value> = turns[1]
        .parts
        .iter()
        .filter(|p| p.get("kind").and_then(Value::as_str) == Some("text"))
        .collect();
    assert_eq!(text_parts.len(), 1);
    assert_eq!(text_parts[0]["text"], "All done");
    assert_eq!(text_parts[0]["phase"], "final_answer");

    assert!(copilot_root_record(&json!({ "type": "x", "data": {} })));
    assert!(!copilot_root_record(
        &json!({ "type": "x", "agentId": "a", "data": {} })
    ));
    assert!(!copilot_root_record(
        &json!({ "type": "x", "data": { "agentId": "a" } })
    ));
}

#[test]
fn strict_mode_rejects_malformed_records_but_tolerates_torn_tail() {
    let torn = format!(
        "{}\n{{\"type\":\"assistant.message\",",
        event_line("user.message", json!({ "content": "Hi" }), None)
    );
    let turns = parse_copilot_transcript(&torn, None, None).unwrap();
    assert_eq!(turns.len(), 1);

    for bad in [
        format!(
            "{}\nnot json\n{}",
            event_line("user.message", json!({ "content": "Hi" }), None),
            event_line("assistant.turn_end", json!({}), None)
        ),
        event_line(
            "user.message",
            json!({ "content": [{"type": "text"}] }),
            None,
        ),
        event_line(
            "assistant.message",
            json!({ "content": [{"type": "text"}] }),
            None,
        ),
        event_line(
            "assistant.message",
            json!({ "toolRequests": ["bad"] }),
            None,
        ),
        event_line(
            "assistant.message",
            json!({ "content": "", "toolRequests": { "toolCallId": "c", "name": "sh" } }),
            None,
        ),
    ] {
        let err = parse_copilot_transcript(&bad, None, None).unwrap_err();
        assert_eq!(err.unavailable_reason(), Some("transcript_unreadable"));
    }
}

#[test]
fn signed_offset_output_and_legacy_output_enforce_bounds_and_authenticity() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("events.jsonl");
    let big_output = "output ".repeat(900);
    let lines = [
        event_line(
            "user.message",
            json!({ "content": "Check" }),
            Some("2026-10-21T00:00:00Z"),
        ),
        event_line(
            "assistant.message",
            json!({
                "content": "Checking",
                "toolRequests": [{ "toolCallId": "call-1", "name": "shell", "arguments": { "command": "pwd" } }]
            }),
            Some("2026-10-21T00:00:01Z"),
        ),
        event_line(
            "tool.execution_complete",
            json!({ "toolCallId": "call-1", "success": true, "result": { "content": big_output } }),
            Some("2026-10-21T00:00:02Z"),
        ),
    ];
    let content = format!("{}\n", lines.join("\n"));
    fs::write(&path, &content).unwrap();

    let turns = parse_copilot_transcript(&content, None, Some(0)).unwrap();
    let tool = turns[1]
        .parts
        .iter()
        .find(|p| p.get("kind").and_then(Value::as_str) == Some("tool"))
        .unwrap();
    let oref = tool.get("output_ref").and_then(Value::as_str).unwrap();
    assert!(oref.starts_with("call-1@"));

    let mut file = File::open(&path).unwrap();
    assert_eq!(
        copilot_offset_output(&file, oref, 100_000).as_deref(),
        Some(big_output.as_str())
    );
    let trimmed = copilot_offset_output(&file, oref, 10).unwrap();
    assert_eq!(trimmed, "output out\n… trimmed");

    // Forged seal must fail closed
    let mut forged = oref.to_string();
    let last = forged.pop().unwrap();
    forged.push(if last == '0' { '1' } else { '0' });
    assert!(copilot_offset_output(&file, &forged, 100_000).is_none());

    // Legacy direct ID lookup
    assert_eq!(
        copilot_output(&mut file, "call-1", 100_000).as_deref(),
        Some(big_output.as_str())
    );

    // Orphan completion without request must fail closed
    let orphan_path = dir.path().join("orphan.jsonl");
    fs::write(
        &orphan_path,
        format!(
            "{}\n",
            event_line(
                "tool.execution_complete",
                json!({ "toolCallId": "orphan-1", "success": true, "result": { "content": "nope" } }),
                None,
            )
        ),
    )
    .unwrap();
    let mut orphan_file = File::open(&orphan_path).unwrap();
    assert!(copilot_output(&mut orphan_file, "orphan-1", 1000).is_none());

    // Oversized line mentioning ref must fail closed
    let oversized_path = dir.path().join("oversized.jsonl");
    {
        let mut f = File::create(&oversized_path).unwrap();
        writeln!(
            f,
            "{}",
            event_line(
                "tool.execution_start",
                json!({ "toolCallId": "huge-1", "toolName": "bash" }),
                None
            )
        )
        .unwrap();
        writeln!(f, "{{\"type\":\"tool.execution_complete\",\"data\":{{\"toolCallId\":\"huge-1\",\"result\":{{\"content\":\"{}\"}}}}}}", "x".repeat(RECORD_MAX + 64)).unwrap();
    }
    let mut oversized_file = File::open(&oversized_path).unwrap();
    assert!(copilot_output(&mut oversized_file, "huge-1", 1000).is_none());
}

#[test]
fn set_aside_preserves_offsets_across_interned_binary_assets() {
    let recorded = fs::read_to_string(fixture_path("copilot-recorded.jsonl")).unwrap();
    let lines: Vec<&str> = recorded.trim_end().split('\n').collect();
    let asset_line = format!(
        r#"{{"type":"session.binary_asset","id":"asset-1","timestamp":"2026-01-01T00:00:00.000Z","parentId":null,"data":{{"assetId":"sha256:{}","type":"image","mimeType":"image/png","byteLength":1024,"data":"{}"}}}}"#,
        "1".repeat(64),
        "A".repeat(4096),
    );

    let mut padded_raw = Vec::new();
    padded_raw.push(lines[0].to_string());
    padded_raw.push(asset_line.clone());
    for l in &lines[1..] {
        padded_raw.push((*l).to_string());
    }
    let full_text = padded_raw.join("\n");
    let set_aside_text = padded_raw
        .iter()
        .map(|l| copilot_set_aside(l))
        .collect::<Vec<_>>()
        .join("\n");

    let full_records = copilot_records(&full_text, true, Some(0)).unwrap();
    let compact_records = copilot_records(&set_aside_text, true, Some(0)).unwrap();
    let full_non_asset: Vec<(String, Option<usize>)> = full_records
        .iter()
        .filter(|r| r.record_type != "session.binary_asset")
        .map(|r| (r.record_type.clone(), r.offset))
        .collect();
    let compact_non_asset: Vec<(String, Option<usize>)> = compact_records
        .iter()
        .map(|r| (r.record_type.clone(), r.offset))
        .collect();
    assert_eq!(full_non_asset, compact_non_asset);

    let expected_turns = parse_copilot_transcript(&recorded, None, None).unwrap();
    let padded_turns = parse_copilot_transcript(&set_aside_text, None, None).unwrap();
    assert_eq!(padded_turns, expected_turns);
}

#[test]
fn property_preserves_exact_string_tool_arguments_json_or_opaque() {
    let samples = [
        "",
        "hello",
        "line1\nline2",
        "with \"quotes\" and \\backslash\\",
        "unicode 🚀 café \u{0085}",
        "{not: valid json}",
    ];
    for sample in samples {
        for is_json in [false, true] {
            let args = if is_json {
                format!(
                    "{{\n  \"command\" : {}\n}}\n",
                    serde_json::to_string(sample).unwrap()
                )
            } else {
                format!("opaque:{sample}")
            };
            let jsonl = [
                event_line("user.message", json!({ "content": "Read a file" }), Some("2026-10-26T00:00:00Z")),
                event_line(
                    "assistant.message",
                    json!({
                        "content": "On it",
                        "toolRequests": [{ "toolCallId": "call-a", "name": "bash", "arguments": args }]
                    }),
                    Some("2026-10-26T00:00:00Z"),
                ),
            ]
            .join("\n");
            let turns = parse_copilot_transcript(&jsonl, None, None).unwrap();
            let inputs: Vec<&str> = turns
                .iter()
                .flat_map(|t| t.parts.iter())
                .filter_map(|p| {
                    (p.get("kind").and_then(Value::as_str) == Some("tool"))
                        .then(|| p.get("input").and_then(Value::as_str))
                        .flatten()
                })
                .collect();
            assert_eq!(inputs, vec![args.as_str()]);
        }
    }
}
