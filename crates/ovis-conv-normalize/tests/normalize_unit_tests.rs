//! Comprehensive boundary unit tests for `ovis-conv-normalize`.

use ovis_conv_normalize::{
    CLAUDE_LONG_WINDOW, ConvNormalizeError, ConversationMetadata, ConversationPage,
    ConversationSource, ConversationTurn, DEFAULT_PAGE_PROMPTS, MAX_PAGE_PROMPTS, MetadataFold,
    NormalizeLimits, PaneContext, ParseTurnsOptions, RecognizedConversation, ServedThreadSettings,
    StreamSource, SupportedEngine, ToldMode, ToldSession, TurnRole, apply_part_and_byte_limits,
    canonicalize_part_map, claude_setting, context_of, count_before, dedup_turns, format_cursor,
    hide_off_branch, is_valid_session_id, merge_tool_call_results, merged_ranges, normalize_turns,
    page_prompts, parse_conversation_metadata, parse_cursor, parse_turns, scan_history_boundary,
    serialize_canonical_part, truncate_tool_output, truncate_utf8_bytes, truncate_utf8_chars,
    validate_session_id, with_served_codex_with_salt, with_told_mode_with_salt,
};
use serde_json::json;

#[test]
fn engine_filtering_allows_exact_thirteen_and_rejects_pruned_engines() {
    assert_eq!(SupportedEngine::ALL.len(), 13);
    for engine in SupportedEngine::ALL {
        assert!(SupportedEngine::is_supported(engine.as_str()));
        assert_eq!(SupportedEngine::parse(engine.as_str()).unwrap(), engine);
    }

    let pruned = [
        "hermes", "dsh", "kiro", "letta", "omo", "omo-slim", "gjc", "", "   ",
    ];
    for name in pruned {
        assert!(
            !SupportedEngine::is_supported(name),
            "pruned engine {name:?} must be rejected"
        );
        assert!(SupportedEngine::parse(name).is_err());
        assert!(ConversationSource::parse(&format!("{name}-transcript")).is_err());
        assert!(StreamSource::parse(&format!("{name}-transcript")).is_err());
    }

    assert_eq!(SupportedEngine::Opencode.stream_source(), None);
    assert_eq!(SupportedEngine::Zcode.stream_source(), None);
    assert_eq!(
        SupportedEngine::Opencode.conversation_source(),
        ConversationSource::OpencodeTranscript
    );
    assert_eq!(
        SupportedEngine::Zcode.conversation_source(),
        ConversationSource::Acp
    );
}

#[test]
fn utf8_multibyte_truncation_never_splits_codepoints() {
    // 3-byte CJK chars ("你好世界" = 12 bytes) + 4-byte emoji ("🚀" = 4 bytes)
    let text = "你好世界🚀";
    assert_eq!(text.len(), 16);

    assert_eq!(truncate_utf8_bytes(text, 0), ("", true));
    assert_eq!(truncate_utf8_bytes(text, 1), ("", true));
    assert_eq!(truncate_utf8_bytes(text, 2), ("", true));
    assert_eq!(truncate_utf8_bytes(text, 3), ("你", true));
    assert_eq!(truncate_utf8_bytes(text, 5), ("你", true));
    assert_eq!(truncate_utf8_bytes(text, 6), ("你好", true));
    assert_eq!(truncate_utf8_bytes(text, 12), ("你好世界", true));
    assert_eq!(truncate_utf8_bytes(text, 15), ("你好世界", true));
    assert_eq!(truncate_utf8_bytes(text, 16), (text, false));
    assert_eq!(truncate_utf8_bytes(text, 100), (text, false));

    assert_eq!(truncate_utf8_chars(text, 0), ("", true));
    assert_eq!(truncate_utf8_chars(text, 2), ("你好", true));
    assert_eq!(truncate_utf8_chars(text, 5), (text, false));

    let trimmed = truncate_tool_output(text, 7, Some("ref:1"));
    assert!(trimmed.truncated);
    assert_eq!(trimmed.output, "你好");
    assert_eq!(trimmed.output_size, Some(16));
    assert_eq!(trimmed.output_ref.as_deref(), Some("ref:1"));

    let untrimmed = truncate_tool_output(text, 16, Some("ref:1"));
    assert!(!untrimmed.truncated);
    assert_eq!(untrimmed.output, text);
    assert_eq!(untrimmed.output_size, None);
    assert_eq!(untrimmed.output_ref, None);
}

#[test]
fn tool_call_merging_pairs_by_call_id_and_drops_followups() {
    let turns = vec![
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: Some("2026-01-01T00:00:00Z".to_string()),
            end_ts: None,
            text_rows: None,
            parts: vec![
                json!({
                    "kind": "tool",
                    "name": "bash",
                    "summary": "ls",
                    "input": "ls -la",
                    "output": "",
                    "call_id": "call-1",
                    "state": "running"
                }),
                json!({
                    "kind": "tool",
                    "name": "bash",
                    "summary": "pwd",
                    "input": "pwd",
                    "output": "",
                    "call_id": "   "
                }),
            ],
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: Some("2026-01-01T00:00:01Z".to_string()),
            end_ts: None,
            text_rows: None,
            parts: vec![json!({
                "kind": "tool_result",
                "call_id": "call-1",
                "output": "file.txt",
                "state": "completed",
                "error": false
            })],
        },
    ];

    let merged = merge_tool_call_results(turns);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].parts.len(), 2);
    assert_eq!(merged[0].parts[0]["output"], "file.txt");
    assert_eq!(merged[0].parts[0]["state"], "completed");
    assert_eq!(merged[0].parts[0]["error"], false);
}

#[test]
fn dedup_respects_js_blank_and_removes_consecutive_duplicates() {
    let turns = vec![
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: None,
            end_ts: None,
            text_rows: None,
            parts: vec![
                // JS whitespace (NBSP, BOM, ideographic space) -> dropped
                json!({ "kind": "text", "text": "\u{00A0}\u{FEFF}\u{3000}" }),
                // U+0085 (NEL) and U+200B (ZWSP) are NOT JS blank -> preserved!
                json!({ "kind": "text", "text": "\u{0085}" }),
                json!({ "kind": "text", "text": "\u{0085}" }),
                json!({ "kind": "text", "text": "hello" }),
                json!({ "kind": "text", "text": "hello" }),
                json!({ "kind": "text", "text": "\u{200B}" }),
            ],
        },
        ConversationTurn {
            role: TurnRole::User,
            ts: None,
            end_ts: None,
            text_rows: None,
            parts: vec![json!({ "kind": "text", "text": "  \t\n  " })],
        },
    ];

    let deduped = dedup_turns(turns);
    assert_eq!(deduped.len(), 1);
    assert_eq!(deduped[0].parts.len(), 3);
    assert_eq!(deduped[0].parts[0]["text"], "\u{0085}");
    assert_eq!(deduped[0].parts[1]["text"], "hello");
    assert_eq!(deduped[0].parts[2]["text"], "\u{200B}");
}

#[test]
fn canonicalize_part_field_order_aligns_protocol_keys() {
    let raw = json!({
        "state": "completed",
        "output": "ok",
        "kind": "tool",
        "input": "cmd",
        "summary": "run",
        "name": "bash",
        "call_id": "c1"
    });
    let ordered = canonicalize_part_map(&raw).unwrap();
    let keys: Vec<&str> = ordered.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "kind", "name", "summary", "input", "output", "call_id", "state"
        ]
    );
    let wire = serialize_canonical_part(&raw).unwrap();
    assert!(wire.starts_with(r#"{"kind":"tool","name":"bash","summary":"run""#));
}

#[test]
fn apply_part_and_byte_limits_truncates_safely() {
    let turns = vec![
        ConversationTurn {
            role: TurnRole::User,
            ts: None,
            end_ts: None,
            text_rows: None,
            parts: vec![json!({ "kind": "text", "text": "turn 1" })],
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: None,
            end_ts: None,
            text_rows: None,
            parts: vec![
                json!({ "kind": "text", "text": "你好世界🚀" }),
                json!({ "kind": "tool", "name": "sh", "summary": "s", "input": "", "output": "abcdef🚀" }),
                json!({ "kind": "text", "text": "dropped part" }),
            ],
        },
    ];

    let limits = NormalizeLimits {
        max_turns: Some(1),
        max_parts_per_turn: Some(2),
        max_text_bytes: Some(7),
        max_tool_output_bytes: Some(8),
    };
    let out = apply_part_and_byte_limits(turns, &limits);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].parts.len(), 2);
    assert_eq!(out[0].parts[0]["text"], "你好");
    assert_eq!(out[0].parts[1]["output"], "abcdef");
    assert_eq!(out[0].parts[1]["output_size"], 10);

    let full = normalize_turns(out, &NormalizeLimits::unlimited());
    assert_eq!(full.len(), 1);
}

#[test]
fn told_mode_and_served_codex_overlays() {
    let base = RecognizedConversation {
        activity: None,
        source: "claude-transcript".to_string(),
        turns: vec![],
        metadata: ConversationMetadata {
            model: Some("claude-sonnet-4-5".to_string()),
            reasoning_effort: Some("medium".to_string()),
            context: None,
            provider: None,
            permission_mode: Some("default".to_string()),
        },
        screen: None,
        cursor: None,
        abandoned: None,
        transcript_bytes: None,
        history_id: "h1".to_string(),
        version: "v1".to_string(),
    };

    let told_other = ToldMode {
        mode: "plan".to_string(),
        session: "other-session".to_string(),
    };
    assert_eq!(
        with_told_mode_with_salt(base.clone(), Some(&told_other), "s1", "salt"),
        base
    );

    let told_same = ToldMode {
        mode: "default".to_string(),
        session: "s1".to_string(),
    };
    assert_eq!(
        with_told_mode_with_salt(base.clone(), Some(&told_same), "s1", "salt"),
        base
    );

    let told_new = ToldMode {
        mode: "bypassPermissions".to_string(),
        session: "s1".to_string(),
    };
    let updated = with_told_mode_with_salt(base.clone(), Some(&told_new), "s1", "salt");
    assert_eq!(
        updated.metadata.permission_mode.as_deref(),
        Some("bypassPermissions")
    );
    assert_ne!(updated.version, base.version);

    let session_info = ToldSession {
        session: "s1".to_string(),
        pid: 4242,
        birth: Some("12345".to_string()),
    };
    assert_eq!(session_info.pid, 4242);

    let settings = ServedThreadSettings {
        model: Some("gpt-5".to_string()),
        effort: Some("high".to_string()),
        plan: Some(true),
        initial: None,
    };
    let served =
        with_served_codex_with_salt(base.clone(), Some(&settings), Some("gpt-5-pro"), "salt");
    assert_eq!(served.metadata.model.as_deref(), Some("gpt-5-pro"));
    assert_eq!(served.metadata.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(served.metadata.permission_mode.as_deref(), Some("plan"));
    assert_ne!(served.version, base.version);

    let cleared_plan = ServedThreadSettings {
        model: None,
        effort: None,
        plan: Some(false),
        initial: None,
    };
    let cleared = with_served_codex_with_salt(served, Some(&cleared_plan), None, "salt");
    assert_eq!(cleared.metadata.permission_mode, None);
}

#[test]
fn page_prompts_and_session_id_boundaries() {
    assert_eq!(DEFAULT_PAGE_PROMPTS, MAX_PAGE_PROMPTS);
    assert_eq!(
        page_prompts(&ConversationPage::default()),
        DEFAULT_PAGE_PROMPTS
    );
    assert_eq!(
        page_prompts(&ConversationPage {
            prompts: Some(f64::NAN),
            ..Default::default()
        }),
        DEFAULT_PAGE_PROMPTS
    );
    assert_eq!(
        page_prompts(&ConversationPage {
            prompts: Some(f64::INFINITY),
            ..Default::default()
        }),
        DEFAULT_PAGE_PROMPTS
    );
    assert_eq!(
        page_prompts(&ConversationPage {
            prompts: Some(-3.0),
            ..Default::default()
        }),
        1
    );
    assert_eq!(
        page_prompts(&ConversationPage {
            prompts: Some(3.9),
            ..Default::default()
        }),
        3
    );
    assert_eq!(
        page_prompts(&ConversationPage {
            prompts: Some(999.0),
            ..Default::default()
        }),
        MAX_PAGE_PROMPTS
    );

    assert!(is_valid_session_id("550e8400-e29b-41d4-a716-446655440000"));
    assert!(is_valid_session_id("550E8400-E29B-41D4-A716-446655440000"));
    assert!(!is_valid_session_id("../etc/passwd"));
    assert!(validate_session_id("not-a-uuid").is_err());
}

#[test]
fn metadata_parsing_across_supported_engines_and_malformed_lines() {
    // Claude: /model, /effort, 1M sticky context window, malformed lines ignored
    let claude_jsonl = [
        "not json at all",
        r#"{"type":"user","permissionMode":"plan","message":{"role":"user","content":"hi"}}"#,
        r#"{"type":"assistant","effort":"high","message":{"model":"claude-opus-4-6","usage":{"input_tokens":250000,"cache_creation_input_tokens":1000,"cache_read_input_tokens":500}}}"#,
        r#"{"type":"system","subtype":"local_command","content":"<local-command-stdout>Set model to `Sonnet 4.5 (1M context)` with `xhigh` effort</local-command-stdout>"}"#,
        r#"{"type":"assistant","message":{"model":"claude-sonnet-4-5","usage":{"input_tokens":5000}}}"#,
    ]
    .join("\n");
    let meta = parse_conversation_metadata(
        &claude_jsonl,
        ConversationSource::ClaudeTranscript,
        None,
        None,
        None,
    );
    assert_eq!(meta.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(meta.reasoning_effort.as_deref(), Some("xhigh"));
    assert_eq!(meta.permission_mode.as_deref(), Some("plan"));
    assert_eq!(
        meta.context,
        Some(PaneContext {
            used: 5000,
            window: Some(CLAUDE_LONG_WINDOW)
        })
    );

    // Verify claude_setting directly on sidechain (must be ignored for command settings)
    let sidechain = json!({
        "type": "system",
        "subtype": "local_command",
        "isSidechain": true,
        "content": "<local-command-stdout>Set effort level to max</local-command-stdout>"
    });
    assert_eq!(claude_setting(&sidechain).effort, None);

    // Codex: turn_context + token_count
    let codex_jsonl = [
        r#"{"type":"turn_context","payload":{"model":"o3","effort":"high"}}"#,
        r#"{"type":"event_msg","payload":{"type":"token_count","info":{"model_context_window":200000,"last_token_usage":{"total_tokens":12345}}}}"#,
    ]
    .join("\n");
    let codex_meta = parse_conversation_metadata(
        &codex_jsonl,
        ConversationSource::CodexTranscript,
        None,
        None,
        None,
    );
    assert_eq!(codex_meta.model.as_deref(), Some("o3"));
    assert_eq!(codex_meta.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        codex_meta.context,
        Some(PaneContext {
            used: 12345,
            window: Some(200_000)
        })
    );

    // Kimi: ignores compaction request
    let kimi_jsonl = [
        r#"{"type":"llm.request","model":"kimi-k2","thinkingEffort":"high"}"#,
        r#"{"type":"llm.request","kind":"compaction","model":"kimi-mini","thinkingEffort":"low"}"#,
    ]
    .join("\n");
    let kimi_meta = parse_conversation_metadata(
        &kimi_jsonl,
        ConversationSource::KimiTranscript,
        None,
        None,
        None,
    );
    assert_eq!(kimi_meta.model.as_deref(), Some("kimi-k2"));
    assert_eq!(kimi_meta.reasoning_effort.as_deref(), Some("high"));

    // Grok
    let grok_jsonl = r#"{"method":"session/update","params":{"update":{"sessionUpdate":"user_message_chunk","_meta":{"modelId":"grok-4"}}}}"#;
    let grok_meta = parse_conversation_metadata(
        grok_jsonl,
        ConversationSource::GrokTranscript,
        None,
        None,
        None,
    );
    assert_eq!(grok_meta.model.as_deref(), Some("grok-4"));

    // OMP + context_clear resets metadata
    let omp_jsonl = [
        r#"{"type":"model_change","model":"anthropic/claude-opus-4"}"#,
        r#"{"type":"thinking_level_change","thinkingLevel":"high"}"#,
        r#"{"type":"custom","customType":"context_clear"}"#,
    ]
    .join("\n");
    let mut fold = MetadataFold::default();
    let omp_meta = parse_conversation_metadata(
        &omp_jsonl,
        ConversationSource::OmpTranscript,
        None,
        None,
        Some(&mut fold),
    );
    assert_eq!(omp_meta.model, None);
    assert_eq!(omp_meta.reasoning_effort, None);
    assert_eq!(fold.pi_provider, None);

    // context_of with used == 0 keeps prior context
    let prev = Some(PaneContext {
        used: 100,
        window: Some(1000),
    });
    assert_eq!(
        context_of::<fn(&str) -> Option<u64>>(0, None, None, prev.clone(), None),
        prev
    );
}

#[test]
fn range_cursor_and_parse_turns_across_empty_and_malformed_inputs() {
    assert_eq!(
        merged_ranges(&[(10, 20), (1, 5), (4, 12), (30, 40)]),
        vec![(1, 20), (30, 40)]
    );
    assert_eq!(count_before(&[10usize, 20, 30, 40], |&v| v, 25), 2);

    let mut buf = b"abc\ndef\nghi".to_vec();
    hide_off_branch(&mut buf, 0, &[(2, 9)]);
    assert_eq!(&buf, b"ab \n   \n hi");

    assert_eq!(format_cursor("s1", 10, 10), None);
    assert_eq!(format_cursor("s1", 10, 25).as_deref(), Some("s1:25"));
    assert_eq!(parse_cursor("s1", 10, 100, "s1:25").unwrap(), 25);
    assert!(parse_cursor("s1", 10, 100, "s2:25").is_err());
    assert!(parse_cursor("s1", 10, 100, "s1:5").is_err());
    assert!(parse_cursor("s1", 10, 100, "s1:101").is_err());

    let malformed = "\n   \n{broken json\nnull\n42\n";
    for source in StreamSource::ALL {
        let mut opts = ParseTurnsOptions::unbounded();
        if source == StreamSource::GrokTranscript {
            // Grok fails closed with transcript_missing on unparseable JSONL lines.
            let err = parse_turns(source, None, malformed, &mut opts).unwrap_err();
            assert!(matches!(
                err,
                ConvNormalizeError::TranscriptUnavailable { ref reason } if reason == "transcript_missing"
            ));
            let empty_turns = parse_turns(source, None, "\n   \n", &mut opts).unwrap();
            assert!(empty_turns.is_empty());
        } else {
            let turns = parse_turns(source, None, malformed, &mut opts).unwrap();
            assert!(turns.is_empty(), "expected empty turns for {source}");
        }
    }

    // Agy basic user + planner + generic tool parsing
    let agy_jsonl = [
        r#"{"step_index":1,"type":"USER_INPUT","status":"DONE","created_at":"2026-01-01T00:00:00Z","content":"<USER_REQUEST>\nhello agy\n</USER_REQUEST>"}"#,
        r#"{"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T00:00:01Z","content":"working on it"}"#,
        r#"{"step_index":3,"type":"GENERIC","status":"DONE","created_at":"2026-01-01T00:00:02Z","content":"tool output"}"#,
    ]
    .join("\n");
    let mut opts = ParseTurnsOptions::unbounded();
    let agy_turns = parse_turns(StreamSource::AgyTranscript, None, &agy_jsonl, &mut opts).unwrap();
    assert_eq!(agy_turns.len(), 2);
    assert_eq!(agy_turns[0].parts[0]["text"], "hello agy");
    assert_eq!(agy_turns[1].parts.len(), 2);

    // History boundary scan for Kimi undo / Claude clear
    let claude_clear = [
        r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"role":"user","content":"old"}}"#,
        r#"{"type":"user","uuid":"u2","parentUuid":"u1","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        r#"{"type":"user","uuid":"u3","parentUuid":"u2","message":{"role":"user","content":"new"}}"#,
    ]
    .join("\n");
    let scan = scan_history_boundary(StreamSource::ClaudeTranscript, claude_clear.as_bytes());
    assert!(scan.floor > 0);
    assert!(scan.stream_id_suffix().contains("-clear-"));
}
