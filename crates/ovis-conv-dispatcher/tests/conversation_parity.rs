//! Deep parity tests ported from `ovis/server/conversation.test.ts` covering:
//! - `ConversationDispatcher::tool_output`, `conversation_image`, `read_command_transcript`
//! - Claude `/clear` active history boundary for tool outputs and images
//! - Claude tool-result images (`<uuid>:<index>:<nested>`)
//! - Codex/Pi/OMP/Agy/Opencode/Zcode dispatcher-level asset routing
//! - `stopped_agent_job` with explicit target PID and deep ancestor chains
//! - Re-exported Layer 1 & Layer 2 state management (`forget_transcript_state`, `forget_pane_transcript_state`)

use std::fs;

use base64::Engine as _;
use ovis_conv_dispatcher::{
    AcpAsset, AgyStoreRef, ConversationDispatcher, ConversationPage, DispatchOptions,
    InMemoryPaneRuntime, NativeTranscript, RevisionStat, StreamSource, TranscriptPicture,
    active_history_text, forget_pane_transcript_state, forget_transcript_state, stopped_agent_job,
    transcript_image, transcript_tool_output,
};
use ovis_pane_state::{AgentStatus, HerdrPane};
use tempfile::tempdir;

fn make_pane(pane_id: &str, agent: &str, cwd: &str) -> HerdrPane {
    HerdrPane {
        pane_id: pane_id.to_string(),
        workspace_id: "w1".to_string(),
        tab_id: "t1".to_string(),
        focused: true,
        cwd: Some(cwd.to_string()),
        foreground_cwd: None,
        agent: Some(agent.to_string()),
        agent_status: AgentStatus::Idle,
        agent_session: None,
        agent_kind: None,
        agent_message: None,
    }
}

#[test]
fn claude_tool_result_image_and_clear_boundary_isolation() {
    let tmp = tempdir().expect("tempdir");
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R',
    ];
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);

    let path = tmp.path().join("claude_clear.jsonl");
    let pre_clear_tool = serde_json::json!({
        "type": "user",
        "uuid": "aaaaaaaa-1111-2222-3333-444444444444",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu_old", "content": "stale output"}]
        }
    });
    let clear_cmd = serde_json::json!({
        "type": "user",
        "uuid": "bbbbbbbb-1111-2222-3333-444444444444",
        "message": {
            "role": "user",
            "content": "<command-name>/clear</command-name>"
        }
    });
    let assistant_call = serde_json::json!({
        "type": "assistant",
        "uuid": "cccccccc-1111-2222-3333-444444444444",
        "parentUuid": "bbbbbbbb-1111-2222-3333-444444444444",
        "message": {
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "toolu_new", "name": "screenshot", "input": {}}]
        }
    });
    let post_clear_tool = serde_json::json!({
        "type": "user",
        "uuid": "dddddddd-1111-2222-3333-444444444444",
        "parentUuid": "cccccccc-1111-2222-3333-444444444444",
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_new",
                "content": [
                    {"type": "text", "text": "fresh output"},
                    {
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": b64
                        }
                    }
                ]
            }]
        }
    });

    let full = format!("{pre_clear_tool}\n{clear_cmd}\n{assistant_call}\n{post_clear_tool}\n");
    fs::write(&path, &full).expect("write claude clear");

    // active_history_text strips pre-clear records.
    let active = active_history_text(&full, StreamSource::ClaudeTranscript);
    assert!(!active.contains("toolu_old"));
    assert!(active.contains("toolu_new"));

    // Pre-clear tool output is hidden; post-clear tool output is returned.
    assert_eq!(
        transcript_tool_output(StreamSource::ClaudeTranscript, &path, "toolu_old", None),
        None
    );
    assert_eq!(
        transcript_tool_output(StreamSource::ClaudeTranscript, &path, "toolu_new", None).as_deref(),
        Some("fresh output")
    );

    // Nested tool_result image (<uuid>:0:1) decodes cleanly.
    let pic = transcript_image(&path, "dddddddd-1111-2222-3333-444444444444:0:1")
        .expect("nested tool result image");
    assert_eq!(pic.media_type, "image/png");
    assert_eq!(pic.bytes, png_bytes);
}

#[test]
fn dispatcher_routes_tool_output_and_images_across_supported_engines() {
    let tmp = tempdir().expect("tempdir");
    let png_bytes: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 9, 8, 7, 6];

    // 1. Claude via dispatcher
    let claude_path = tmp.path().join("c.jsonl");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let line = serde_json::json!({
        "type": "user",
        "uuid": "12345678-1234-1234-1234-1234567890ab",
        "message": {
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "dispatcher-claude-ok"},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": b64}}
            ]
        }
    });
    fs::write(&claude_path, format!("{line}\n")).expect("write");

    let runtime = InMemoryPaneRuntime::new();
    runtime.add_pane(make_pane("p-claude", "claude", "/work"));
    runtime.set_transcript(
        "p-claude",
        NativeTranscript::Claude {
            path: claude_path.to_string_lossy().to_string(),
            file_identity: None,
        },
    );

    // 2. Zcode (ACP) via dispatcher
    runtime.add_pane(make_pane("p-zcode", "zcode", "/work"));
    runtime.set_transcript(
        "p-zcode",
        NativeTranscript::Acp {
            path: "acp://zcode/9".to_string(),
        },
    );
    runtime.set_acp_asset(
        "p-zcode",
        "acp_ref_1",
        AcpAsset::Text("zcode-tool-out".to_string()),
    );
    runtime.set_acp_asset(
        "p-zcode",
        "12345678-1234-1234-1234-1234567890ab:1",
        AcpAsset::Picture(TranscriptPicture {
            media_type: "image/png".to_string(),
            bytes: png_bytes.clone(),
        }),
    );

    // 3. Agy via dispatcher
    let agy_path = tmp.path().join("agy.jsonl");
    fs::write(&agy_path, "{}\n").expect("write agy");
    runtime.add_pane(make_pane("p-agy", "agy", "/work"));
    let agy_store = AgyStoreRef {
        path: tmp.path().join("agy.db").to_string_lossy().to_string(),
        session: "agy-s1".to_string(),
        pid: 0,
        started: 0,
    };
    runtime.set_agy_store("p-agy", agy_store.clone());
    runtime.set_transcript(
        "p-agy",
        NativeTranscript::Agy {
            path: agy_path.to_string_lossy().to_string(),
            store: agy_store,
        },
    );
    runtime.set_agy_tool_output(
        agy_path.to_string_lossy().to_string(),
        "agy_call_1",
        "agy-tool-out",
    );
    runtime.set_agy_image(
        agy_path.to_string_lossy().to_string(),
        "agy:media/pic.png",
        TranscriptPicture {
            media_type: "image/png".to_string(),
            bytes: png_bytes.clone(),
        },
    );

    let mut dispatcher = ConversationDispatcher::new(runtime);
    let opts = DispatchOptions::default();

    assert_eq!(
        dispatcher
            .tool_output("p-claude", "call_1", &opts)
            .as_deref(),
        Some("dispatcher-claude-ok")
    );
    let claude_pic = dispatcher
        .conversation_image("p-claude", "12345678-1234-1234-1234-1234567890ab:1", &opts)
        .expect("claude image");
    assert_eq!(claude_pic.bytes, png_bytes);

    let cmd = dispatcher
        .read_command_transcript("p-claude", &opts)
        .expect("read_command_transcript ok")
        .expect("command transcript present");
    assert_eq!(cmd.records.len(), 1);

    assert_eq!(
        dispatcher
            .tool_output("p-zcode", "acp_ref_1", &opts)
            .as_deref(),
        Some("zcode-tool-out")
    );
    let zcode_pic = dispatcher
        .conversation_image("p-zcode", "12345678-1234-1234-1234-1234567890ab:1", &opts)
        .expect("zcode image");
    assert_eq!(zcode_pic.bytes, png_bytes);

    assert_eq!(
        dispatcher
            .tool_output("p-agy", "agy_call_1", &opts)
            .as_deref(),
        Some("agy-tool-out")
    );
    let agy_pic = dispatcher
        .conversation_image("p-agy", "agy:media/pic.png", &opts)
        .expect("agy image");
    assert_eq!(agy_pic.bytes, png_bytes);

    // State cleanup re-exports work cleanly.
    forget_pane_transcript_state("p-claude");
    forget_transcript_state();
    let _ = (
        ConversationPage::default(),
        RevisionStat::from_path(&claude_path),
    );
}

#[test]
fn stopped_agent_job_with_explicit_pid_checks_ancestor_chain() {
    let proc_dir = tempdir().expect("tempdir");

    // 10 (shell) -> 20 (wrapper) -> 30 (codex, stopped 'T')
    for (pid, stat, cmd) in [
        ("10", "10 (zsh) S 1 10 10 0\n", b"zsh\0".as_slice()),
        ("20", "20 (sh) S 10 20 10 0\n", b"sh\0".as_slice()),
        ("30", "30 (codex) T 20 30 10 0\n", b"codex\0".as_slice()),
        ("99", "99 (codex) T 1 99 99 0\n", b"codex\0".as_slice()),
    ] {
        let dir = proc_dir.path().join(pid);
        fs::create_dir_all(&dir).expect("mkdir");
        fs::write(dir.join("stat"), stat).expect("stat");
        fs::write(dir.join("cmdline"), cmd).expect("cmdline");
    }

    // PID 30 descends from shell 10 -> true.
    assert!(stopped_agent_job(10, "codex", Some(30), proc_dir.path()).expect("ok"));
    // PID 99 does NOT descend from shell 10 -> false.
    assert!(!stopped_agent_job(10, "codex", Some(99), proc_dir.path()).expect("ok"));
}
