//! Tests for `CommandTranscriptCache`, `transcript_tool_output`, `pi_tool_output`,
//! `output_in_text`, `active_history_text`, `transcript_image`, `codex_prompt_image`,
//! `codex_tool_image`, `pi_transcript_image`, and `omp_transcript_image`.

use std::fs;

use base64::Engine as _;
use ovis_conv_dispatcher::{
    CommandTranscriptCache, RevisionStat, StreamSource, TOOL_OUTPUT_MAX, active_history_text,
    codex_prompt_image, codex_tool_image, is_supported_image_ref, is_valid_tool_ref,
    omp_transcript_image, output_in_text, pi_tool_output, pi_transcript_image, transcript_image,
    transcript_tool_output, trim_tool_output, window_start,
};
use tempfile::tempdir;

fn file_identity(path: &std::path::Path) -> String {
    let st = RevisionStat::from_path(path).expect("stat");
    format!("{}:{}", st.dev, st.ino)
}

#[test]
fn command_transcript_cache_reads_appends_and_enforces_identity() {
    let tmp = tempdir().expect("tempdir");
    let path = tmp.path().join("claude.jsonl");
    let line1 = r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"run test"}}"#;
    let line2 = r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","content":[{"type":"text","text":"running"}]}}"#;
    fs::write(&path, format!("{line1}\n{line2}\n")).expect("write");

    let id = file_identity(&path);
    let mut cache = CommandTranscriptCache::new();

    // Wrong identity fails closed.
    assert!(
        cache
            .read(StreamSource::ClaudeTranscript, &path, Some("999:999"))
            .is_none()
    );

    let first = cache
        .read(StreamSource::ClaudeTranscript, &path, Some(&id))
        .expect("initial read");
    assert!(!first.identity.is_empty());
    assert!(first.records.len() >= 2);

    // Append another assistant turn and re-read incrementally.
    let line3 = r#"{"type":"user","uuid":"u2","parentUuid":"a1","message":{"role":"user","content":"second"}}"#;
    let line4 = r#"{"type":"assistant","uuid":"a2","parentUuid":"u2","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#;
    fs::write(&path, format!("{line1}\n{line2}\n{line3}\n{line4}\n")).expect("append");

    let second = cache
        .read(StreamSource::ClaudeTranscript, &path, Some(&id))
        .expect("incremental read");
    assert!(second.records.len() >= 4);
}

#[test]
fn command_transcript_cache_handles_pi_branch_resumption() {
    let tmp = tempdir().expect("tempdir");
    let path = tmp.path().join("pi.jsonl");
    let content = concat!(
        r#"{"type":"session","id":"s1","cwd":"/work"}"#,
        "\n",
        r#"{"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"first"}}"#,
        "\n",
        r#"{"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","content":[{"type":"text","text":"ans1"}]}}"#,
        "\n"
    );
    fs::write(&path, content).expect("write pi");

    let mut cache = CommandTranscriptCache::new();
    let r1 = cache
        .read(StreamSource::PiTranscript, &path, None)
        .expect("pi read 1");
    assert!(r1.records.len() >= 2);

    // Append a new branch entry from m1 (rewind / fork).
    let content2 = format!(
        "{content}{}\n{}\n",
        r#"{"type":"message","id":"m3","parentId":"m1","message":{"role":"user","content":"forked"}}"#,
        r#"{"type":"message","id":"m4","parentId":"m3","message":{"role":"assistant","content":[{"type":"text","text":"ans2"}]}}"#,
    );
    fs::write(&path, content2).expect("write pi fork");
    let r2 = cache
        .read(StreamSource::PiTranscript, &path, None)
        .expect("pi read 2");
    assert!(r2.records.len() >= 2);
}

#[test]
fn transcript_tool_output_finds_claude_codex_and_omp_outputs() {
    let tmp = tempdir().expect("tempdir");

    // 1. Claude tool_result
    let claude_path = tmp.path().join("claude_tool.jsonl");
    let long_output = "A".repeat(TOOL_OUTPUT_MAX + 500);
    let claude_line = serde_json::json!({
        "type": "user",
        "uuid": "u1",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "toolu_01ABC",
                    "content": long_output
                }
            ]
        }
    });
    fs::write(&claude_path, format!("{claude_line}\n")).expect("write claude tool");
    let out = transcript_tool_output(
        StreamSource::ClaudeTranscript,
        &claude_path,
        "toolu_01ABC",
        None,
    )
    .expect("claude tool output found");
    assert!(out.ends_with("\n… trimmed") && out.len() == TOOL_OUTPUT_MAX + "\n… trimmed".len());

    // 2. Codex function_call_output
    let codex_path = tmp.path().join("codex_tool.jsonl");
    let codex_line = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "function_call_output",
            "call_id": "call_xyz",
            "output": "codex command succeeded"
        }
    });
    fs::write(&codex_path, format!("{codex_line}\n")).expect("write codex tool");
    let out = transcript_tool_output(StreamSource::CodexTranscript, &codex_path, "call_xyz", None)
        .expect("codex tool output found");
    assert_eq!(out, "codex command succeeded");

    // 3. OMP toolResult
    let omp_path = tmp.path().join("omp_tool.jsonl");
    let omp_line = serde_json::json!({
        "type": "message",
        "id": "m1",
        "message": {
            "role": "toolResult",
            "toolCallId": "omp_call_1",
            "content": [{"type": "text", "text": "omp output ok"}]
        }
    });
    fs::write(&omp_path, format!("{omp_line}\n")).expect("write omp tool");
    let omp_id = file_identity(&omp_path);
    let _ = &omp_id;
    let out = transcript_tool_output(StreamSource::OmpTranscript, &omp_path, "omp_call_1", None)
        .expect("omp tool output found");
    assert_eq!(out, "omp output ok");

    // Invalid ref rejected
    assert!(!is_valid_tool_ref(""));
    assert!(!is_valid_tool_ref("   "));
    assert!(is_valid_tool_ref("toolu_01ABC"));
}

#[test]
fn pi_tool_output_extracts_from_active_branch() {
    let tmp = tempdir().expect("tempdir");
    let pi_path = tmp.path().join("pi_tool.jsonl");
    let content = concat!(
        r#"{"type":"session","id":"s1","cwd":"/work"}"#,
        "\n",
        r#"{"type":"message","id":"m1","message":{"role":"user","content":"run"}}"#,
        "\n",
        r#"{"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","content":[{"type":"toolCall","id":"pi_c1","name":"bash","arguments":{"command":"ls"}}]}}"#,
        "\n",
        r#"{"type":"message","id":"m3","parentId":"m2","message":{"role":"toolResult","toolCallId":"pi_c1","content":[{"type":"text","text":"file1.txt\nfile2.txt"}]}}"#,
        "\n"
    );
    fs::write(&pi_path, content).expect("write pi tool");
    let out = pi_tool_output(&pi_path, "pi_c1").expect("pi tool output");
    assert_eq!(out, "file1.txt\nfile2.txt");
}

#[test]
fn transcript_image_decodes_claude_pasted_and_tool_result_images() {
    let tmp = tempdir().expect("tempdir");
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R',
    ];
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);

    let path = tmp.path().join("claude_img.jsonl");
    let user_img = serde_json::json!({
        "type": "user",
        "uuid": "11111111-2222-3333-4444-555555555555",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": b64
                    }
                }
            ]
        }
    });
    fs::write(&path, format!("{user_img}\n")).expect("write claude img");

    assert!(is_supported_image_ref(
        "11111111-2222-3333-4444-555555555555:0"
    ));
    assert!(!is_supported_image_ref("bad-ref"));

    let pic = transcript_image(&path, "11111111-2222-3333-4444-555555555555:0")
        .expect("decode pasted image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);

    // Wrong block index returns None
    assert!(transcript_image(&path, "11111111-2222-3333-4444-555555555555:1").is_none());
}

#[test]
fn codex_pi_and_omp_image_lookups_decode_valid_refs() {
    let tmp = tempdir().expect("tempdir");
    let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    let data_url = format!("data:image/png;base64,{b64}");

    // 1. Codex prompt image
    let codex_path = tmp.path().join("codex_img.jsonl");
    let codex_line = serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "user_message",
            "message": "look at this",
            "images": [data_url]
        }
    });
    fs::write(&codex_path, format!("{codex_line}\n")).expect("write codex img");
    let codex_ref = ovis_conversation_and_ledgers::codex_images::codex_image_parts(&codex_line)[0]
        .ref_id
        .clone();
    let pic =
        codex_prompt_image(&codex_path, &codex_ref, tmp.path(), None).expect("codex prompt image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);

    // 2. Codex tool image
    let codex_tool_path = tmp.path().join("codex_tool_img.jsonl");
    let codex_tool_line = serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "function_call_output",
            "call_id": "call_img_1",
            "output": [
                {
                    "type": "input_image",
                    "image_url": data_url
                }
            ]
        }
    });
    let codex_call_line = serde_json::json!({"type": "response_item", "payload": {"type": "function_call", "call_id": "call_img_1", "name": "view_image", "arguments": "{}"}});
    fs::write(
        &codex_tool_path,
        format!("{codex_call_line}\n{codex_tool_line}\n"),
    )
    .expect("write codex tool img");
    let pic = codex_tool_image(&codex_tool_path, "codex-tool:call_img_1:0", None)
        .expect("codex tool image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);

    // 3. Pi transcript image
    let pi_path = tmp.path().join("pi_img.jsonl");
    let pi_line = serde_json::json!({
        "type": "message",
        "id": "pm1",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": b64
                }
            ]
        }
    });
    fs::write(&pi_path, format!("{pi_line}\n")).expect("write pi img");
    let pic = pi_transcript_image(&pi_path, "pi-prompt:pm1:0").expect("pi image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);

    // 4. OMP transcript image
    let omp_path = tmp.path().join("omp_img.jsonl");
    let omp_line = serde_json::json!({
        "type": "message",
        "id": "om1",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "mimeType": "image/png",
                    "data": b64
                }
            ]
        }
    });
    fs::write(&omp_path, format!("{omp_line}\n")).expect("write omp img");
    let omp_id = file_identity(&omp_path);
    let pic = omp_transcript_image(&omp_path, "pi-prompt:om1:0", Some(Some(omp_id.as_str())))
        .expect("omp image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);
}

#[test]
fn helpers_trim_window_and_active_history_behave_deterministically() {
    assert_eq!(trim_tool_output("hello".to_string()), "hello");
    let over = "x".repeat(TOOL_OUTPUT_MAX + 10);
    assert_eq!(
        trim_tool_output(over).len(),
        TOOL_OUTPUT_MAX + "\n… trimmed".len()
    );

    let text = "line1\nline2\nline3\n";
    assert_eq!(window_start(0), 0);
    assert_eq!(
        active_history_text(text, StreamSource::ClaudeTranscript),
        text
    );

    let snippet = r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"ok"}}"#;
    assert_eq!(
        output_in_text(StreamSource::CodexTranscript, snippet, "c1").as_deref(),
        Some("ok")
    );
}
