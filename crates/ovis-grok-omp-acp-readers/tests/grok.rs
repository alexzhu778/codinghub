//! 1:1 port of Ovis `server/grok.test.ts` (lines 35–328, covering `grok.ts`).
//! (Lines 330+ of `grok.test.ts` test `grok-store.ts`, which is outside the 9 ported modules.)

use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::grok::{
    FileStat, forget_grok_state, grok_image, grok_projection, grok_tool_output,
    parse_grok_transcript,
};
use ovis_grok_omp_acp_readers::protocol::{
    Activity, ConversationMetadata, ConversationPart, ConversationTurn, ToolEdit, ToolImage,
    sha256_hex,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const SESSION: &str = "fictional-session";

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempSession {
    root: PathBuf,
    path: PathBuf,
}

impl TempSession {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("ovis-grok-test-{tag}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let root = fs::canonicalize(&dir).unwrap();
        let path = root
            .join("sessions")
            .join("%2Ffiction")
            .join(SESSION)
            .join("updates.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        Self { root, path }
    }
}

impl Drop for TempSession {
    fn drop(&mut self) {
        forget_grok_state(Some(&self.path.to_string_lossy()));
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("grok")
        .join(name);
    fs::read_to_string(p).unwrap()
}

fn event(update: Value, extension: bool) -> String {
    let method = if extension {
        "_x.ai/session/update"
    } else {
        "session/update"
    };
    let line = json!({
        "timestamp": 1700000000,
        "method": method,
        "params": { "sessionId": SESSION, "update": update }
    });
    format!("{line}\n")
}

fn user(index: i64, text: &str, meta: Option<Value>) -> String {
    let mut m = json!({ "promptIndex": index, "modelId": "fictional-model" });
    if let (Some(obj), Some(extra)) = (m.as_object_mut(), meta.and_then(|v| v.as_object().cloned()))
    {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    event(
        json!({
            "sessionUpdate": "user_message_chunk",
            "content": { "type": "text", "text": text },
            "_meta": m
        }),
        false,
    )
}

fn answer(text: &str) -> String {
    event(
        json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        }),
        false,
    )
}

fn rewind(target: i64) -> String {
    event(
        json!({ "sessionUpdate": "rewind_marker", "target_prompt_index": target }),
        true,
    )
}

fn tool(id: &str) -> String {
    event(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "Read file",
            "rawInput": { "path": "fiction.txt" },
            "content": [],
            "status": "pending"
        }),
        false,
    )
}

fn tool_update(output: &str, id: &str) -> String {
    event(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": output } }]
        }),
        false,
    )
}

fn append_bytes(path: &Path, bytes: &[u8]) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(bytes).unwrap();
}

#[derive(Debug, Clone, PartialEq)]
struct PagedResult {
    turns: Vec<ConversationTurn>,
    metadata: ConversationMetadata,
    history_id: String,
    cursor: Option<String>,
}

/// Minimal pager over `grok_projection` + `parse_grok_transcript` matching Ovis's `transcriptPage`.
fn transcript_page(path: &Path, before: Option<&str>) -> Result<PagedResult, ReaderError> {
    const PROMPTS_PER_PAGE: usize = 50;
    let stat = FileStat::from_path(path)?;
    let proj = grok_projection(path, stat)?;
    let history_id = proj.revision.clone();

    let raw = fs::read(path).map_err(|e| ReaderError::io(path.to_string_lossy(), e))?;
    let mut active = Vec::new();
    for seg in &proj.segments {
        let start = usize::try_from(seg.start)
            .unwrap_or(raw.len())
            .min(raw.len());
        let end = usize::try_from(seg.end).unwrap_or(raw.len()).min(raw.len());
        if start < end {
            active.extend_from_slice(&raw[start..end]);
        }
    }

    let limit_end = if let Some(cur) = before {
        let Some((rev, off_str)) = cur.split_once(':') else {
            return Err(ReaderError::HistoryChanged);
        };
        if rev != history_id {
            return Err(ReaderError::HistoryChanged);
        }
        let off: u64 = off_str.parse().map_err(|_| ReaderError::HistoryChanged)?;
        usize::try_from(off)
            .unwrap_or(active.len())
            .min(active.len())
    } else {
        active.len()
    };

    // Map prompt starts into the active byte stream
    let mut active_prompt_starts = Vec::new();
    let mut acc = 0usize;
    for seg in &proj.segments {
        for &ps in &proj.prompt_starts {
            if ps >= seg.start && ps < seg.end {
                let mapped = acc + usize::try_from(ps - seg.start).unwrap_or(0);
                if mapped < limit_end {
                    active_prompt_starts.push(mapped);
                }
            }
        }
        acc += usize::try_from(seg.end.saturating_sub(seg.start)).unwrap_or(0);
    }

    let (slice_start, cursor) = if active_prompt_starts.len() > PROMPTS_PER_PAGE {
        let idx = active_prompt_starts.len() - PROMPTS_PER_PAGE;
        let cut = active_prompt_starts[idx];
        (cut, Some(format!("{history_id}:{cut}")))
    } else {
        (0, None)
    };

    let slice = String::from_utf8_lossy(&active[slice_start..limit_end]).to_string();
    let mut meta = ConversationMetadata::default();
    for line in slice.lines() {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && let Some(m) = v
                .get("params")
                .and_then(|p| p.get("update"))
                .and_then(|u| u.get("_meta"))
                .and_then(|m| m.get("modelId"))
                .and_then(Value::as_str)
        {
            meta.model = Some(m.to_string());
        }
    }
    let turns = parse_grok_transcript(&slice, Some(path), None)?;
    Ok(PagedResult {
        turns,
        metadata: meta,
        history_id,
        cursor,
    })
}

fn last_tool(path: &Path) -> ConversationPart {
    transcript_page(path, None)
        .unwrap()
        .turns
        .into_iter()
        .flat_map(|t| t.parts)
        .find(|p| matches!(p, ConversationPart::Tool { .. }))
        .expect("expected a tool part")
}

// =========================================================================
// describe("Grok native event adapter")
// =========================================================================

#[test]
fn grok_native_activity_follows_thoughts_tools_completion_and_rewind() {
    // Original: "native activity follows thoughts, tools, completion and rewind without pane status"
    let t = TempSession::new("activity");
    let activity = || {
        grok_projection(&t.path, FileStat::from_path(&t.path).unwrap())
            .unwrap()
            .activity
    };
    fs::write(&t.path, user(0, "prompt 0", None)).unwrap();
    assert_eq!(activity(), Activity::Working);
    append_bytes(
        &t.path,
        event(
            json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "fictional thought" } }),
            false,
        )
        .as_bytes(),
    );
    assert_eq!(activity(), Activity::Thinking);
    assert_eq!(transcript_page(&t.path, None).unwrap().turns.len(), 1);
    append_bytes(&t.path, tool("call-1").as_bytes());
    assert_eq!(activity(), Activity::Working);
    append_bytes(
        &t.path,
        event(json!({ "sessionUpdate": "turn_completed" }), false).as_bytes(),
    );
    assert_eq!(activity(), Activity::Idle);
    append_bytes(
        &t.path,
        tool_update("late background result", "call-1").as_bytes(),
    );
    assert_eq!(activity(), Activity::Idle);
    append_bytes(&t.path, user(1, "prompt 1", None).as_bytes());
    assert_eq!(activity(), Activity::Working);
    append_bytes(&t.path, rewind(1).as_bytes());
    assert_eq!(activity(), Activity::Idle);
}

#[test]
fn grok_replays_isolated_native_tool_call_and_its_two_updates() {
    // Original: "replays an isolated native tool call and its two updates"
    let t = TempSession::new("native-tool");
    fs::write(&t.path, fixture("native-tool.jsonl")).unwrap();
    let part = last_tool(&t.path);
    match part {
        ConversationPart::Tool {
            name,
            input,
            output,
            ..
        } => {
            assert_eq!(name, "run_terminal_command");
            let parsed: Value = serde_json::from_str(&input).unwrap();
            assert_eq!(parsed["variant"], "Bash");
            assert_eq!(output, "FICTIONAL_TOOL_OUTPUT\n");
        }
        other => panic!("expected tool, got {other:?}"),
    }
    let page = transcript_page(&t.path, None).unwrap();
    assert_eq!(
        page.turns.last().unwrap().parts.last().unwrap(),
        &ConversationPart::Text {
            text: "FICTIONAL_AFTER_TOOL".to_string(),
            phase: Some("final_answer".to_string()),
            failed: None,
        }
    );
}

#[test]
fn grok_names_pictures_from_1_0_67_session_and_reads_each_back_by_digest() {
    // Original: "names the pictures a recorded 1.0.67 session sent and read, and reads each back by its digest"
    let t = TempSession::new("pictures");
    let recorded = fixture("pictures-1.0.67.jsonl");
    let red = "grok-image:db47bba5fe6470a832370fa0ca3cbfd9194dd1e36eaa3d67fdd33bea01d4b66a";
    let blue = "grok-image:c75fe07b33afb7b182fa53cd500727a7cfa1699443a17d87d053d6536ad65438";
    let own = t
        .root
        .join("sessions")
        .join("%2Ftmp%2Fgrok-proj")
        .join("01a19135-9ed8-7802-9f7f-c2c74a10a956")
        .join("updates.jsonl");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    fs::write(&own, &recorded).unwrap();

    let turns = transcript_page(&own, None).unwrap().turns;
    assert_eq!(
        turns.iter().map(|t| t.role.as_str()).collect::<Vec<_>>(),
        vec!["user", "assistant"]
    );
    assert_eq!(
        turns[0].parts[1..],
        [ConversationPart::Image {
            media_type: "image/png".to_string(),
            r#ref: red.to_string(),
        }]
    );
    let read_tool = turns[1]
        .parts
        .iter()
        .find(|p| matches!(p, ConversationPart::Tool { .. }))
        .unwrap();
    match read_tool {
        ConversationPart::Tool { name, images, .. } => {
            assert_eq!(name, "read_file");
            assert_eq!(
                images.as_deref(),
                Some(
                    &[ToolImage {
                        media_type: "image/png".to_string(),
                        r#ref: blue.to_string(),
                    }][..]
                )
            );
        }
        _ => unreachable!(),
    }

    for r in [red, blue] {
        let image = grok_image(&own, r).expect("expected image");
        assert_eq!(image.media_type, "image/png");
        assert_eq!(sha256_hex(&image.bytes), &r["grok-image:".len()..]);
    }
    assert!(grok_image(&own, &format!("grok-image:{}", "0".repeat(64))).is_none());

    // Escaped \u0061 in JSON type
    fs::write(
        &own,
        recorded.replace(
            "\"content\":{\"type\":\"image\",\"data\"",
            "\"content\":{\"type\":\"im\\u0061ge\",\"data\"",
        ),
    )
    .unwrap();
    forget_grok_state(Some(&own.to_string_lossy()));
    assert_eq!(
        transcript_page(&own, None).unwrap().turns[0].parts[1..],
        [ConversationPart::Image {
            media_type: "image/png".to_string(),
            r#ref: red.to_string(),
        }]
    );
    assert_eq!(grok_image(&own, red).unwrap().media_type, "image/png");

    // Rewound prompt leaves active history: its picture is no longer served
    fs::write(&own, &recorded).unwrap();
    forget_grok_state(Some(&own.to_string_lossy()));
    let rewound = format!(
        "{}\n",
        json!({
            "timestamp": 1700000000,
            "method": "_x.ai/session/update",
            "params": {
                "sessionId": "01a19135-9ed8-7802-9f7f-c2c74a10a956",
                "update": { "sessionUpdate": "rewind_marker", "target_prompt_index": 0 }
            }
        })
    );
    append_bytes(&own, rewound.as_bytes());
    assert!(grok_image(&own, red).is_none());
    forget_grok_state(Some(&own.to_string_lossy()));
}

#[test]
fn grok_serves_real_session_picture_but_not_symlinked_session() {
    // Original: "serves a real session file's picture but not a symlinked session file's"
    let t = TempSession::new("symlink");
    let recorded =
        fixture("pictures-1.0.67.jsonl").replace("01a19135-9ed8-7802-9f7f-c2c74a10a956", SESSION);
    let r = "grok-image:db47bba5fe6470a832370fa0ca3cbfd9194dd1e36eaa3d67fdd33bea01d4b66a";
    let real = fs::canonicalize(t.path.parent().unwrap())
        .unwrap()
        .join("real.jsonl");
    fs::write(&real, &recorded).unwrap();
    symlink(&real, &t.path).unwrap();
    let image = grok_image(&real, r).expect("real file should serve picture");
    assert_eq!(image.media_type, "image/png");
    assert_eq!(sha256_hex(&image.bytes), &r["grok-image:".len()..]);
    assert!(grok_image(&t.path, r).is_none());
}

#[test]
fn grok_text_chunks_hidden_boundaries_and_synthetic_prompts() {
    // Original: "text chunks, hidden boundaries and synthetic prompts"
    let input = format!(
        "{}{}{}{}{}{}{}",
        user(0, "hello ", None),
        user(0, "world", None),
        answer("one "),
        answer("two"),
        user(1, "hidden", Some(json!({ "hideFromScrollback": true }))),
        answer("separate answer"),
        user(2, "visible", Some(json!({ "syntheticPrompt": true }))),
    );
    let turns = parse_grok_transcript(&input, None, None).unwrap();
    let parts: Vec<Vec<ConversationPart>> = turns.iter().map(|t| t.parts.clone()).collect();
    assert_eq!(
        parts,
        vec![
            vec![ConversationPart::Text {
                text: "hello world".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "one two".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "separate answer".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "visible".to_string(),
                phase: None,
                failed: None,
            }],
        ]
    );
    assert_eq!(turns[1].end_ts.as_deref(), Some("2023-11-14T22:13:20.000Z"));
}

#[test]
fn grok_omitted_tool_fields_survive_present_output_replaces_and_shrink_removes_expansion() {
    // Original: "omitted tool fields survive, present output replaces, and shrink removes expansion"
    let t = TempSession::new("tool-shrink");
    let big = "x".repeat(6000);
    fs::write(
        &t.path,
        format!(
            "{}{}{}",
            user(0, "prompt 0", None),
            tool("call-1"),
            tool_update(&big, "call-1")
        ),
    )
    .unwrap();
    let first = last_tool(&t.path);
    let first_ref = match &first {
        ConversationPart::Tool {
            output_size,
            output_ref,
            ..
        } => {
            assert_eq!(*output_size, Some(6000));
            output_ref.clone().unwrap()
        }
        _ => panic!("expected tool"),
    };
    assert_eq!(grok_tool_output(&t.path, &first_ref), Some(big));

    append_bytes(
        &t.path,
        event(
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "in_progress" }),
            false,
        )
        .as_bytes(),
    );
    let second_ref = match last_tool(&t.path) {
        ConversationPart::Tool {
            input,
            output_size,
            output_ref,
            ..
        } => {
            assert!(input.contains("fiction.txt"));
            assert_eq!(output_size, Some(6000));
            output_ref.unwrap()
        }
        _ => panic!("expected tool"),
    };

    append_bytes(&t.path, tool_update("short", "call-1").as_bytes());
    match last_tool(&t.path) {
        ConversationPart::Tool {
            output,
            output_ref,
            output_size,
            ..
        } => {
            assert_eq!(output, "short");
            assert!(output_ref.is_none());
            assert!(output_size.is_none());
        }
        _ => panic!("expected tool"),
    }
    assert!(grok_tool_output(&t.path, &second_ref).is_none());
}

#[test]
fn grok_unknown_cross_prompt_abandoned_and_mid_turn_updates_fail() {
    // Original: "unknown, cross-prompt, abandoned and mid-turn updates fail instead of disappearing"
    let t = TempSession::new("bad-updates");
    let cases = [
        format!(
            "{}{}",
            user(0, "prompt 0", None),
            tool_update("unknown", "call-1")
        ),
        format!(
            "{}{}{}{}",
            user(0, "prompt 0", None),
            tool("call-1"),
            user(1, "prompt 1", None),
            tool_update("late", "call-1")
        ),
        format!(
            "{}{}{}{}{}",
            user(0, "prompt 0", None),
            tool("call-1"),
            rewind(0),
            user(0, "prompt 0", None),
            tool_update("abandoned", "call-1")
        ),
    ];
    for text in cases {
        forget_grok_state(Some(&t.path.to_string_lossy()));
        fs::write(&t.path, text).unwrap();
        assert!(transcript_page(&t.path, None).is_err());
    }
    assert!(matches!(
        parse_grok_transcript(&tool_update("missing seed", "call-1"), None, None),
        Err(ReaderError::GrokUnavailable)
    ));
}

#[test]
fn grok_nullable_raw_fields_preserve_call_while_empty_content_clears_output() {
    // Original: "nullable raw fields preserve the call while an empty content array clears output"
    let input = format!(
        "{}{}{}{}{}",
        user(0, "prompt 0", None),
        tool("call-1"),
        tool_update("old", "call-1"),
        event(
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "name": "read_file" }),
            false,
        ),
        event(
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call-1", "name": Value::Null, "rawInput": Value::Null, "content": [] }),
            false,
        ),
    );
    let turns = parse_grok_transcript(&input, None, None).unwrap();
    let part = turns
        .into_iter()
        .flat_map(|t| t.parts)
        .find(|p| matches!(p, ConversationPart::Tool { .. }))
        .unwrap();
    match part {
        ConversationPart::Tool {
            name,
            input,
            output,
            ..
        } => {
            assert_eq!(name, "read_file");
            assert!(input.contains("fiction.txt"));
            assert_eq!(output, "");
        }
        _ => unreachable!(),
    }
}

#[test]
fn grok_turn_completion_separates_assistant_activity_without_dropping_earlier_messages() {
    // Original: "turn completion separates assistant activity without dropping earlier messages"
    let input = format!(
        "{}{}{}{}",
        user(0, "prompt 0", None),
        answer("first"),
        event(json!({ "sessionUpdate": "turn_completed" }), true),
        answer("later"),
    );
    let turns = parse_grok_transcript(&input, None, None).unwrap();
    let parts: Vec<Vec<ConversationPart>> = turns.into_iter().map(|t| t.parts).collect();
    assert_eq!(
        parts,
        vec![
            vec![ConversationPart::Text {
                text: "prompt 0".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "first".to_string(),
                phase: Some("final_answer".to_string()),
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "later".to_string(),
                phase: None,
                failed: None,
            }],
        ]
    );
}

#[test]
fn grok_native_tool_metadata_search_variants_and_historical_diffs_survive_output_replacement() {
    // Original: "native tool metadata, search variants and historical diffs survive output replacement"
    let t = TempSession::new("native-meta");
    let native = event(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "edit-1",
            "_meta": { "x.ai/tool": { "name": "edit_file" } },
            "content": [{ "type": "diff", "path": "fiction.txt", "oldText": "before", "newText": "after" }]
        }),
        false,
    );
    fs::write(
        &t.path,
        format!(
            "{}{}{}",
            user(0, "prompt 0", None),
            native,
            tool_update("completed", "edit-1")
        ),
    )
    .unwrap();
    match last_tool(&t.path) {
        ConversationPart::Tool {
            name,
            output,
            edits,
            ..
        } => {
            assert_eq!(name, "edit_file");
            assert_eq!(
                output,
                "--- fiction.txt\nbefore\n+++ fiction.txt\nafter\ncompleted"
            );
            assert_eq!(
                edits,
                Some(vec![ToolEdit {
                    path: "fiction.txt".to_string(),
                    before: "before".to_string(),
                    after: "after".to_string(),
                }])
            );
        }
        _ => panic!("expected tool"),
    }

    let search = parse_grok_transcript(
        &format!(
            "{}{}",
            user(0, "prompt 0", None),
            event(
                json!({ "sessionUpdate": "tool_call", "toolCallId": "search-1", "kind": "search", "rawInput": { "variant": "XSearch" } }),
                false,
            )
        ),
        None,
        None,
    )
    .unwrap();
    match &search[1].parts[0] {
        ConversationPart::Tool { name, .. } => assert_eq!(name, "XSearch"),
        _ => panic!("expected tool"),
    }
}

#[test]
fn grok_malformed_known_history_controls_and_mismatched_sessions_fail() {
    // Original: "malformed known history controls and mismatched sessions fail"
    let t = TempSession::new("malformed");
    fs::write(
        &t.path,
        format!(
            "{}{}",
            user(0, "prompt 0", None),
            event(json!({ "sessionUpdate": "rewind_marker" }), true)
        ),
    )
    .unwrap();
    assert!(transcript_page(&t.path, None).is_err());

    forget_grok_state(Some(&t.path.to_string_lossy()));
    fs::write(
        &t.path,
        user(0, "prompt 0", None).replace(SESSION, "other-session"),
    )
    .unwrap();
    assert!(transcript_page(&t.path, None).is_err());
}

// =========================================================================
// describe("shared pager projection")
// =========================================================================

#[test]
fn grok_matches_fictional_native_session_load_replay_after_nested_rewinds() {
    // Original: "matches the fictional native session/load replay after nested rewinds"
    let t = TempSession::new("nested-rewind");
    fs::write(&t.path, fixture("nested-rewind.jsonl")).unwrap();
    let actual: Vec<(String, Vec<ConversationPart>)> = transcript_page(&t.path, None)
        .unwrap()
        .turns
        .into_iter()
        .map(|turn| (turn.role, turn.parts))
        .collect();
    let expected: Vec<(String, Vec<ConversationPart>)> =
        parse_grok_transcript(&fixture("native-replay.jsonl"), None, None)
            .unwrap()
            .into_iter()
            .map(|turn| (turn.role, turn.parts))
            .collect();
    assert_eq!(actual, expected);
    assert_eq!(actual.iter().filter(|(r, _)| r == "user").count(), 1);
}

#[test]
fn grok_ordinary_append_keeps_identity_marker_only_rewind_invalidates_cursor() {
    // Original: "ordinary append keeps identity; marker-only rewind invalidates even a cursor at new EOF"
    let t = TempSession::new("identity");
    let first = format!(
        "{}{}",
        user(0, "prompt 0", None),
        answer("fictional answer")
    );
    fs::write(
        &t.path,
        format!(
            "{first}{}{}",
            user(1, "prompt 1", None),
            answer("fictional answer")
        ),
    )
    .unwrap();
    let before = transcript_page(&t.path, None).unwrap();
    append_bytes(&t.path, answer("streamed").as_bytes());
    assert_eq!(
        transcript_page(&t.path, None).unwrap().history_id,
        before.history_id
    );
    append_bytes(&t.path, rewind(1).as_bytes());
    let after = transcript_page(&t.path, None).unwrap();
    assert_ne!(after.history_id, before.history_id);
    assert_eq!(
        after
            .turns
            .iter()
            .map(|t| t.role.as_str())
            .collect::<Vec<_>>(),
        vec!["user", "assistant"]
    );
    let stale_cursor = format!("{}:{}", before.history_id, first.len());
    assert!(matches!(
        transcript_page(&t.path, Some(&stale_cursor)),
        Err(ReaderError::HistoryChanged)
    ));
    append_bytes(
        &t.path,
        format!(
            "{}{}",
            user(1, "replacement", None),
            answer("fictional answer")
        )
        .as_bytes(),
    );
    assert_eq!(
        transcript_page(&t.path, None).unwrap().history_id,
        after.history_id
    );
}

#[test]
fn grok_nested_1_1_0_rewinds_agree_cold_warm_and_with_empty_history() {
    // Original: "nested 1,1,0 rewinds agree cold, warm and with empty history"
    let t = TempSession::new("nested-110");
    fs::write(
        &t.path,
        format!(
            "{}{}{}{}",
            user(0, "prompt 0", None),
            answer("fictional answer"),
            user(1, "prompt 1", None),
            answer("fictional answer")
        ),
    )
    .unwrap();
    let _ = transcript_page(&t.path, None).unwrap();
    append_bytes(
        &t.path,
        format!(
            "{}{}{}{}{}",
            rewind(1),
            user(1, "prompt 1", None),
            answer("fictional answer"),
            user(2, "prompt 2", None),
            answer("fictional answer")
        )
        .as_bytes(),
    );
    let _ = transcript_page(&t.path, None).unwrap();
    append_bytes(
        &t.path,
        format!(
            "{}{}{}",
            rewind(1),
            user(1, "prompt 1", None),
            answer("fictional answer")
        )
        .as_bytes(),
    );
    let _ = transcript_page(&t.path, None).unwrap();
    append_bytes(&t.path, rewind(0).as_bytes());
    assert!(transcript_page(&t.path, None).unwrap().turns.is_empty());
    append_bytes(
        &t.path,
        format!(
            "{}{}",
            user(0, "final active prompt", None),
            answer("fictional answer")
        )
        .as_bytes(),
    );
    let warm = transcript_page(&t.path, None).unwrap();
    forget_grok_state(Some(&t.path.to_string_lossy()));
    assert_eq!(transcript_page(&t.path, None).unwrap(), warm);
    assert_eq!(warm.turns.len(), 2);
}

#[test]
fn grok_irrelevant_extension_records_between_rewind_and_replacement_do_not_reconnect() {
    // Original: "irrelevant extension records between rewind and replacement do not reconnect discarded bytes"
    let t = TempSession::new("ext-between");
    fs::write(
        &t.path,
        format!(
            "{}{}{}{}{}{}{}{}",
            user(0, "prompt 0", None),
            answer("fictional answer"),
            user(1, "prompt 1", None),
            answer("fictional answer"),
            rewind(1),
            event(
                json!({ "sessionUpdate": "background_tasks", "tasks": [] }),
                true
            ),
            user(1, "replacement", None),
            answer("fictional answer"),
        ),
    )
    .unwrap();
    let user_parts: Vec<Vec<ConversationPart>> = transcript_page(&t.path, None)
        .unwrap()
        .turns
        .into_iter()
        .filter(|turn| turn.role == "user")
        .map(|turn| turn.parts)
        .collect();
    assert_eq!(
        user_parts,
        vec![
            vec![ConversationPart::Text {
                text: "prompt 0".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "replacement".to_string(),
                phase: None,
                failed: None,
            }],
        ]
    );
}

#[test]
fn grok_older_pages_meet_newest_with_no_duplicates_and_stale_pages_fail_after_rewind() {
    // Original: "older pages meet newest page with no duplicate turns, and stale pages cannot survive rewind"
    let t = TempSession::new("paging");
    let mut content = String::new();
    for i in 0..130 {
        content.push_str(&user(i, &format!("prompt {i}"), None));
        content.push_str(&answer("fictional answer"));
    }
    fs::write(&t.path, content).unwrap();
    let newest = transcript_page(&t.path, None).unwrap();
    let newest_cursor = newest.cursor.clone().expect("expected cursor");
    let older = transcript_page(&t.path, Some(&newest_cursor)).unwrap();
    let older_cursor = older.cursor.clone().expect("expected older cursor");
    let oldest = transcript_page(&t.path, Some(&older_cursor)).unwrap();
    let prompts: Vec<ConversationTurn> = oldest
        .turns
        .into_iter()
        .chain(older.turns)
        .chain(newest.turns)
        .filter(|turn| turn.role == "user")
        .collect();
    assert_eq!(prompts.len(), 130);
    let unique: HashSet<String> = prompts
        .iter()
        .map(|turn| serde_json::to_string(&turn.parts).unwrap())
        .collect();
    assert_eq!(unique.len(), 130);
    append_bytes(&t.path, rewind(1).as_bytes());
    assert!(matches!(
        transcript_page(&t.path, Some(&newest_cursor)),
        Err(ReaderError::HistoryChanged)
    ));
}

#[test]
fn grok_partial_utf8_writes_are_invisible_until_complete_and_metadata_follows_active() {
    // Original: "partial UTF-8 writes are invisible until complete; metadata follows active prompts"
    let t = TempSession::new("partial-utf8");
    fs::write(&t.path, user(0, "prompt 0", None)).unwrap();
    let before = transcript_page(&t.path, None).unwrap();
    let ans = answer("hello 🌍");
    let bytes = ans.as_bytes();
    let emoji = "🌍".as_bytes();
    let pos = bytes.windows(emoji.len()).position(|w| w == emoji).unwrap() + 2;
    append_bytes(&t.path, &bytes[..pos]);
    assert_eq!(transcript_page(&t.path, None).unwrap().turns, before.turns);
    append_bytes(&t.path, &bytes[pos..]);
    let after = transcript_page(&t.path, None).unwrap();
    assert_eq!(
        after.turns.last().unwrap().parts,
        vec![ConversationPart::Text {
            text: "hello 🌍".to_string(),
            phase: None,
            failed: None,
        }]
    );
    assert_eq!(after.metadata.model.as_deref(), Some("fictional-model"));
}

#[test]
fn grok_truncation_resets_history_and_tool_refs_and_refs_cannot_cross_stores() {
    // Original: "truncation resets history and tool refs; refs cannot cross stores"
    let t = TempSession::new("truncate");
    let big = "a".repeat(6000);
    fs::write(
        &t.path,
        format!(
            "{}{}{}",
            user(0, "prompt 0", None),
            tool("call-1"),
            tool_update(&big, "call-1")
        ),
    )
    .unwrap();
    let first = transcript_page(&t.path, None).unwrap();
    let r = match last_tool(&t.path) {
        ConversationPart::Tool { output_ref, .. } => output_ref.unwrap(),
        _ => panic!("expected tool"),
    };
    let other = t.root.join("other").join(SESSION).join("updates.jsonl");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(
        &other,
        format!(
            "{}{}{}",
            user(0, "prompt 0", None),
            tool("call-1"),
            tool_update(&big, "call-1")
        ),
    )
    .unwrap();
    assert!(grok_tool_output(&other, &r).is_none());
    fs::write(&t.path, user(0, "prompt 0", None)).unwrap();
    let after = transcript_page(&t.path, None).unwrap();
    assert_eq!(after.turns.len(), 1);
    assert_ne!(after.turns.len(), first.turns.len());
    assert!(grok_tool_output(&t.path, &r).is_none());
    forget_grok_state(Some(&other.to_string_lossy()));
}
