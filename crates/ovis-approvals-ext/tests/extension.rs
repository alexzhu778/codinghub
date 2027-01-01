//! Thorough boundary unit tests for `src/extension.rs`, `src/types.rs`, and `src/js_blank.rs` (10 tests).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_approvals_ext::extension::{
    ALLOW_LABEL, ContextUsageResult, DELTA_CHUNK_MAX, DELTA_ITEM_ID_MAX, DENY_LABEL,
    ExtensionFileStore, FsExtensionFileStore, MemoryExtensionFileStore, RELAY_RETRY_MS,
    RelayTransport, STREAM_CHUNK_UNITS, ask_with_transport, context_usage, delta_event,
    extension_approvals, extension_args, extension_args_with_store, extension_source,
    parse_relay_stdout, permission_decision, run_turn, sha256_hex, split_utf16_chunks, to_answer,
    to_card,
};
use ovis_approvals_ext::js_blank::{is_js_blank, is_js_whitespace, js_trim};
use ovis_approvals_ext::types::{
    ApprovalDecision, ApprovalRequest, ConversationDeltaEvent, DeltaKind, EngineKind, HookCommand,
    PaneContext, SUPPORTED_ENGINES, TurnEvent, TurnPhase, is_supported_engine, meets_min_version,
};
use serde_json::{Value, json};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn to_card_validates_tool_command_description_and_js_whitespace_boundaries() {
    // Non-object / wrong tool / missing or blank command rejected.
    assert_eq!(to_card(&json!(null)), None);
    assert_eq!(to_card(&json!([])), None);
    assert_eq!(to_card(&json!({ "tool": "write", "command": "ls" })), None);
    assert_eq!(to_card(&json!({ "tool": "bash", "command": "" })), None);
    assert_eq!(
        to_card(&json!({ "tool": "bash", "command": " \t\r\n\u{00A0}\u{FEFF}" })),
        None
    );
    assert_eq!(to_card(&json!({ "tool": "bash", "command": 123 })), None);

    // U+0085 (NEL) is NOT JS whitespace, so a command/description containing only U+0085 is non-blank!
    assert!(!is_js_whitespace('\u{0085}'));
    assert!(!is_js_blank("\u{0085}"));
    assert_eq!(js_trim(" \u{0085} "), "\u{0085}");
    assert_eq!(
        to_card(&json!({ "tool": "bash", "command": "\u{0085}", "description": "\u{0085}" })),
        Some(ApprovalRequest {
            command: "\u{0085}".to_owned(),
            description: Some("\u{0085}".to_owned()),
        })
    );

    // Command and description are returned verbatim (untrimmed); blank or non-string description -> None.
    assert_eq!(
        to_card(
            &json!({ "tool": "bash", "command": "  ls -la  ", "description": "  list files  " })
        ),
        Some(ApprovalRequest {
            command: "  ls -la  ".to_owned(),
            description: Some("  list files  ".to_owned()),
        })
    );
    assert_eq!(
        to_card(&json!({ "tool": "bash", "command": "ls", "description": "   \t\n" })),
        Some(ApprovalRequest {
            command: "ls".to_owned(),
            description: None,
        })
    );
    assert_eq!(
        to_card(&json!({ "tool": "bash", "command": "ls", "description": 42 })),
        Some(ApprovalRequest {
            command: "ls".to_owned(),
            description: None,
        })
    );
}

#[test]
fn run_turn_accepts_only_began_and_ended() {
    assert_eq!(
        run_turn(&json!({ "run": "began" })),
        Some(TurnEvent {
            turn: TurnPhase::Began,
            prompt: None,
        })
    );
    assert_eq!(
        run_turn(&json!({ "run": "ended" })),
        Some(TurnEvent {
            turn: TurnPhase::Ended,
            prompt: None,
        })
    );
    assert_eq!(run_turn(&json!({ "run": "started" })), None);
    assert_eq!(run_turn(&json!({ "run": null })), None);
    assert_eq!(run_turn(&json!({})), None);
    assert_eq!(run_turn(&json!("began")), None);
}

#[test]
fn context_usage_enforces_numeric_boundaries_and_unknown_null() {
    // Missing key or non-object -> NotContextEvent (JS undefined)
    assert_eq!(
        context_usage(&json!(null)),
        ContextUsageResult::NotContextEvent
    );
    assert_eq!(
        context_usage(&json!([])),
        ContextUsageResult::NotContextEvent
    );
    assert_eq!(
        context_usage(&json!({})),
        ContextUsageResult::NotContextEvent
    );

    // Explicit null -> Unknown (JS null)
    assert_eq!(
        context_usage(&json!({ "contextUsage": null })),
        ContextUsageResult::Unknown
    );

    // used == 0 is valid, window == 0 is NOT valid (window must be > 0).
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": 0, "window": 1 } })),
        ContextUsageResult::Measured(PaneContext {
            used: 0.0,
            window: Some(1.0),
        })
    );
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": 0, "window": 0 } })),
        ContextUsageResult::NotContextEvent
    );
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": -1, "window": 100 } })),
        ContextUsageResult::NotContextEvent
    );
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": 10, "window": -100 } })),
        ContextUsageResult::NotContextEvent
    );
    // Fractional floats are valid in contextUsage (unlike codex-status).
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": 12.5, "window": 200.5 } })),
        ContextUsageResult::Measured(PaneContext {
            used: 12.5,
            window: Some(200.5),
        })
    );
    // Non-number fields rejected.
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": "10", "window": 100 } })),
        ContextUsageResult::NotContextEvent
    );
    assert_eq!(
        context_usage(&json!({ "contextUsage": { "used": 10 } })),
        ContextUsageResult::NotContextEvent
    );
}

#[test]
fn delta_event_enforces_envelope_keys_byte_limits_and_utf16_item_id_limits() {
    // Must have exactly 1 top-level key named "conversationDelta".
    assert_eq!(delta_event(&json!(null)), None);
    assert_eq!(delta_event(&json!([])), None);
    assert_eq!(delta_event(&json!({})), None);
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": true }, "extra": 1 })),
        None
    );
    assert_eq!(delta_event(&json!({ "conversationDelta": null })), None);

    // Reset branch boundaries
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": false } })),
        None
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": null } })),
        None
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": true, "final": false } })),
        Some(ConversationDeltaEvent::Reset {
            reset: true,
            kind: None,
            is_final: None,
        })
    );
    assert_eq!(
        delta_event(
            &json!({ "conversationDelta": { "reset": true, "kind": "thinking", "final": true } })
        ),
        Some(ConversationDeltaEvent::Reset {
            reset: true,
            kind: Some(DeltaKind::Thinking),
            is_final: Some(true),
        })
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": true, "kind": "other" } })),
        None
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "reset": true, "final": "true" } })),
        None
    );

    // Delta byte length boundary: exactly DELTA_CHUNK_MAX (65_536) passes; +1 fails.
    let exact_bytes = "a".repeat(DELTA_CHUNK_MAX);
    let over_bytes = "a".repeat(DELTA_CHUNK_MAX + 1);
    assert!(
        delta_event(&json!({ "conversationDelta": { "kind": "text", "delta": exact_bytes } }))
            .is_some()
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "kind": "text", "delta": over_bytes } })),
        None
    );
    // Multi-byte UTF-8: 16_384 * 4 = 65_536 bytes passes; 16_385 * 4 = 65_540 fails.
    assert!(
        delta_event(
            &json!({ "conversationDelta": { "kind": "text", "delta": "🚀".repeat(16_384) } })
        )
        .is_some()
    );
    assert_eq!(
        delta_event(
            &json!({ "conversationDelta": { "kind": "text", "delta": "🚀".repeat(16_385) } })
        ),
        None
    );
    assert_eq!(
        delta_event(&json!({ "conversationDelta": { "kind": "text", "delta": "" } })),
        None
    );

    // itemId UTF-16 code unit boundary: 64 emojis = 128 UTF-16 units passes; 65 emojis = 130 fails!
    let exact_item_id = "🚀".repeat(DELTA_ITEM_ID_MAX / 2);
    let over_item_id = "🚀".repeat(DELTA_ITEM_ID_MAX / 2 + 1);
    assert_eq!(exact_item_id.encode_utf16().count(), DELTA_ITEM_ID_MAX);
    assert!(
        delta_event(&json!({ "conversationDelta": { "kind": "thinking", "delta": "x", "itemId": exact_item_id } }))
            .is_some()
    );
    assert_eq!(
        delta_event(
            &json!({ "conversationDelta": { "kind": "thinking", "delta": "x", "itemId": over_item_id } })
        ),
        None
    );
    assert_eq!(
        delta_event(
            &json!({ "conversationDelta": { "kind": "text", "delta": "x", "itemId": "" } })
        ),
        None
    );
    assert_eq!(
        delta_event(
            &json!({ "conversationDelta": { "kind": "text", "delta": "x", "itemId": null } })
        ),
        None
    );
}

#[test]
fn permission_decision_and_to_answer_cover_all_labels_and_decisions() {
    assert_eq!(
        permission_decision(ALLOW_LABEL),
        Some(ApprovalDecision::Allow)
    );
    assert_eq!(
        permission_decision(DENY_LABEL),
        Some(ApprovalDecision::Deny)
    );
    assert_eq!(permission_decision("Approve"), None);
    assert_eq!(permission_decision("Allow once "), None);
    assert_eq!(permission_decision(""), None);

    assert_eq!(
        to_answer(Some(ApprovalDecision::Allow)),
        r#"{"decision":"allow"}"#
    );
    assert_eq!(
        to_answer(Some(ApprovalDecision::Deny)),
        r#"{"decision":"deny"}"#
    );
    assert_eq!(to_answer(None), r#"{"decision":null}"#);
}

#[test]
fn extension_args_writes_content_addressed_0600_file_and_repairs_corrupted_cache() {
    let tmp = TempDir::new("ext-cache");
    let dir = tmp.0.join("nested").join("cache");
    let hook = HookCommand {
        command: "/bin/ovis".to_owned(),
        args: vec!["approval-hook".to_owned()],
    };
    let glue = "export default function testGlue() {}\n";

    let expected_src = extension_source(&hook, glue).expect("source");
    let expected_name = format!("{}.js", sha256_hex(&expected_src));

    let extra = vec!["--flag".to_owned()];
    let args = extension_args(Some(&extra), &hook, &dir, glue).expect("extension_args");
    assert_eq!(args[0], "-e");
    assert!(args[1].ends_with(&expected_name));
    assert_eq!(&args[2..], &["--flag"]);
    assert_eq!(fs::read_to_string(&args[1]).expect("read"), expected_src);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&args[1]).expect("stat").permissions().mode() & 0o777,
            0o600
        );
    }

    // Corrupt the cached file; calling extension_args again atomically replaces it with exact content.
    fs::write(&args[1], "corrupted").expect("corrupt");
    let args2 = extension_args(None, &hook, &dir, glue).expect("re-write");
    assert_eq!(args2, vec!["-e".to_owned(), args[1].clone()]);
    assert_eq!(fs::read_to_string(&args2[1]).expect("read"), expected_src);

    // Memory store works with zero filesystem I/O.
    let mem = MemoryExtensionFileStore::new();
    let mem_args =
        extension_args_with_store(None, &hook, std::path::Path::new("/virtual"), glue, &mem)
            .expect("mem args");
    assert_eq!(mem.len(), 1);
    assert!(!mem.is_empty());
    assert_eq!(
        mem.get(std::path::Path::new(&mem_args[1])).as_deref(),
        Some(expected_src.as_str())
    );
}

#[cfg(unix)]
#[test]
fn fs_extension_file_store_refuses_symlink_directory_or_entry() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("ext-sym");
    let real_dir = tmp.0.join("real");
    let link_dir = tmp.0.join("link");
    fs::create_dir_all(&real_dir).expect("mkdir");
    symlink(&real_dir, &link_dir).expect("symlink dir");

    let err = FsExtensionFileStore
        .write_extension_file("console.log(1);", &link_dir, ".js")
        .expect_err("must reject symlink directory");
    assert!(err.to_string().contains("Redirected"));

    // Symlink at target file path must also be rejected.
    let content = "console.log(2);";
    let target = real_dir.join(format!("{}.js", sha256_hex(content)));
    let decoy = tmp.0.join("decoy.js");
    fs::write(&decoy, content).expect("write decoy");
    symlink(&decoy, &target).expect("symlink file");

    let err2 = FsExtensionFileStore
        .write_extension_file(content, &real_dir, ".js")
        .expect_err("must reject symlink entry");
    assert!(err2.to_string().contains("Redirected"));
}

#[test]
fn ask_with_transport_respects_retry_exhaustion_and_abort_signal() {
    struct ExhaustTransport {
        calls: usize,
        pauses: Vec<u64>,
        abort_after_pauses: Option<usize>,
    }

    impl RelayTransport for ExhaustTransport {
        fn relay_once(&mut self, _event: &Value) -> Option<Option<ApprovalDecision>> {
            self.calls += 1;
            None
        }

        fn pause(&mut self, ms: u64) -> bool {
            self.pauses.push(ms);
            if let Some(limit) = self.abort_after_pauses {
                return self.pauses.len() < limit;
            }
            true
        }
    }

    // Full exhaustion: 1 initial attempt + 7 retries = 8 total calls, all 7 backoff delays.
    let mut full = ExhaustTransport {
        calls: 0,
        pauses: Vec::new(),
        abort_after_pauses: None,
    };
    assert_eq!(ask_with_transport(&json!({}), &mut full), None);
    assert_eq!(full.calls, RELAY_RETRY_MS.len() + 1);
    assert_eq!(full.pauses, RELAY_RETRY_MS.to_vec());

    // Aborted on 2nd pause -> stops after 2 calls.
    let mut aborted = ExhaustTransport {
        calls: 0,
        pauses: Vec::new(),
        abort_after_pauses: Some(2),
    };
    assert_eq!(ask_with_transport(&json!({}), &mut aborted), None);
    assert_eq!(aborted.calls, 2);

    // parse_relay_stdout edge cases
    assert_eq!(
        parse_relay_stdout(r#"{"decision":"allow"}"#),
        Some(Some(ApprovalDecision::Allow))
    );
    assert_eq!(
        parse_relay_stdout(r#"{"decision":"deny"}"#),
        Some(Some(ApprovalDecision::Deny))
    );
    assert_eq!(parse_relay_stdout(r#"{"decision":null}"#), Some(None));
    assert_eq!(parse_relay_stdout(r#"{"decision":"maybe"}"#), None);
    assert_eq!(parse_relay_stdout(r#"{}"#), None);
    assert_eq!(parse_relay_stdout("invalid"), None);
}

#[test]
fn split_utf16_chunks_preserves_surrogate_pairs_at_exact_boundary() {
    let at_boundary = format!("{}🚀b", "a".repeat(STREAM_CHUNK_UNITS - 1));
    let chunks = split_utf16_chunks(&at_boundary, STREAM_CHUNK_UNITS);
    assert_eq!(chunks.len(), 2);
    // First chunk keeps the full emoji (11_999 + 2 = 12_001 UTF-16 units), second has "b".
    assert_eq!(
        chunks[0],
        format!("{}🚀", "a".repeat(STREAM_CHUNK_UNITS - 1))
    );
    assert_eq!(chunks[1], "b");

    // Exact limit stays in a single chunk.
    let exact = "x".repeat(STREAM_CHUNK_UNITS);
    assert_eq!(split_utf16_chunks(&exact, STREAM_CHUNK_UNITS), vec![exact]);
}

#[test]
fn nine_engine_pruning_and_version_comparison_boundaries() {
    assert_eq!(SUPPORTED_ENGINES.len(), 9);
    for engine in SUPPORTED_ENGINES {
        assert!(is_supported_engine(engine), "{engine}");
        assert_eq!(
            EngineKind::parse(engine).map(EngineKind::as_str),
            Some(engine)
        );
    }
    // Pruned engines must be rejected.
    for pruned in ["omo", "copilot", "hermes", "cursor", ""] {
        assert!(!is_supported_engine(pruned), "{pruned}");
        assert_eq!(EngineKind::parse(pruned), None);
    }

    // meets_min_version boundary checks
    assert!(meets_min_version("1.4.0", "1.4.0"));
    assert!(meets_min_version("1.4.0.1", "1.4.0"));
    assert!(!meets_min_version("1.3.99", "1.4.0"));
    assert!(!meets_min_version("1.4.0-beta", "1.4.0"));
    assert!(!meets_min_version("", "1.4.0"));
    assert!(meets_min_version("18.14", "18.14.0"));

    // Base extension_approvals adapter has context == None unless .with_context() is called.
    let base = extension_approvals("pi", |v| meets_min_version(v, "1.0.0"), "");
    assert_eq!(base.context(&json!({ "contextUsage": null })), None);
}
