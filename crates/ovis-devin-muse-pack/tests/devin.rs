//! Unit and integration tests for `devin` (`server/devin.ts`).

use ovis_conversation_and_ledgers::protocol::TurnRole;
use ovis_devin_muse_pack::{
    DevinError, DevinHistoryTracker, DevinMessageNodeRow, DevinPageOptions, DevinSessionRow,
    DevinToolCallStateRow, MAX_BYTES, MAX_NODES, MAX_SAFE_INTEGER, MemoryDevinStore,
    default_devin_db_path_with, devin_conversation, forget_devin_state, is_safe_integer,
};
use serde_json::json;

fn sample_store() -> MemoryDevinStore {
    let mut store = MemoryDevinStore::new();
    store.sessions.push(DevinSessionRow {
        id: "sess-1".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: Some(4),
        hidden: 0,
        model: Some("devin-base".to_string()),
        cogs_json: Some(r#"[{"lifetime":{"Unique":"skill/review"}}]"#.to_string()),
    });
    store.message_nodes = vec![
        DevinMessageNodeRow {
            session_id: "sess-1".to_string(),
            node_id: 0,
            parent_node_id: None,
            chat_message: Some(r#"{"role":"system","content":"sys"}"#.to_string()),
            created_at: 1_700_000_000,
        },
        DevinMessageNodeRow {
            session_id: "sess-1".to_string(),
            node_id: 1,
            parent_node_id: Some(0),
            chat_message: Some(
                json!({
                    "role": "user",
                    "content": "Expanded review skill body",
                    "metadata": {
                        "created_at": "2026-05-01T12:00:00.123Z",
                        "extensions": {
                            "chisel/acp-content-blocks": [{"type": "text", "text": "/review src/lib.rs"}]
                        }
                    }
                })
                .to_string(),
            ),
            created_at: 1_700_000_001,
        },
        DevinMessageNodeRow {
            session_id: "sess-1".to_string(),
            node_id: 2,
            parent_node_id: Some(1),
            chat_message: Some(
                json!({
                    "role": "assistant",
                    "thinking": {"thinking": "Inspecting file", "signature": "sig"},
                    "content": "Running skill",
                    "metadata": {"generation_model": "devin-pro", "reasoning_effort": "high"},
                    "tool_calls": [
                        {"id": "tc-1", "name": "skill", "arguments": {"skill": "lint"}}
                    ]
                })
                .to_string(),
            ),
            created_at: 1_700_000_002,
        },
        DevinMessageNodeRow {
            session_id: "sess-1".to_string(),
            node_id: 3,
            parent_node_id: Some(2),
            chat_message: Some(
                json!({
                    "role": "tool",
                    "tool_call_id": "tc-1",
                    "content": "lint ok",
                    "metadata": {
                        "extensions": {
                            "chisel/tool_result_meta": {"success": true}
                        }
                    }
                })
                .to_string(),
            ),
            created_at: 1_700_000_003,
        },
        DevinMessageNodeRow {
            session_id: "sess-1".to_string(),
            node_id: 4,
            parent_node_id: Some(3),
            chat_message: Some(
                json!({
                    "role": "assistant",
                    "content": "All checks passed."
                })
                .to_string(),
            ),
            created_at: 1_700_000_004,
        },
    ];
    store.tool_call_state.push(DevinToolCallStateRow {
        session_id: "sess-1".to_string(),
        tool_call_id: "tc-1".to_string(),
        tool_call_json: Some(r#"{"title":"Run lint"}"#.to_string()),
        tool_call_update_json: Some(
            r#"{"title":"Linting","status":"completed","content":[{"content":{"text":"initial"}}]}"#
                .to_string(),
        ),
    });
    store
}

#[test]
fn reads_ancestry_chain_merges_assistant_turns_and_tool_results() {
    let store = sample_store();
    let mut tracker = DevinHistoryTracker::new("test-salt");
    let page = tracker
        .read_conversation(
            &store,
            "sess-1",
            "/repo",
            &DevinPageOptions::default(),
            "/db",
        )
        .expect("read page");
    assert_eq!(page.source, "devin-transcript");
    assert_eq!(page.metadata.model.as_deref(), Some("devin-pro"));
    assert_eq!(page.metadata.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(page.turns.len(), 2);
    assert_eq!(page.turns[0].role, TurnRole::User);
    assert_eq!(
        page.turns[0].ts.as_deref(),
        Some("2026-05-01T12:00:00.123Z")
    );
    assert_eq!(page.turns[0].parts[0]["text"], "/review src/lib.rs");
    assert_eq!(page.turns[0].parts[1]["kind"], "skill");
    assert_eq!(page.turns[0].parts[1]["skill"]["name"], "review");

    assert_eq!(page.turns[1].role, TurnRole::Assistant);
    assert_eq!(page.turns[1].parts.len(), 4);
    assert_eq!(page.turns[1].parts[0]["kind"], "thinking");
    assert_eq!(page.turns[1].parts[2]["kind"], "tool");
    assert_eq!(page.turns[1].parts[2]["summary"], "Linting");
    assert_eq!(page.turns[1].parts[2]["output"], "lint ok");
    assert_eq!(page.turns[1].parts[2]["skill"]["status"], "loaded");
    assert_eq!(page.turns[1].parts[3]["text"], "All checks passed.");
    assert!(page.turns[1].end_ts.is_some());
    assert!(page.cursor.is_none());
}

#[test]
fn older_store_without_cogs_column_omits_prompt_skill() {
    let mut store = sample_store();
    store.has_cogs_column = false;
    let mut tracker = DevinHistoryTracker::new("test-salt");
    let page = tracker
        .read_conversation(
            &store,
            "sess-1",
            "/repo",
            &DevinPageOptions::default(),
            "/db",
        )
        .expect("read page");
    assert_eq!(page.turns[0].parts.len(), 1);
    assert_eq!(page.turns[0].parts[0]["kind"], "text");
}

#[test]
fn rejects_missing_hidden_wrong_cwd_and_unsafe_int_sessions() {
    let mut store = sample_store();
    store.sessions.push(DevinSessionRow {
        id: "hidden-sess".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: None,
        hidden: 1,
        model: None,
        cogs_json: None,
    });
    store.sessions.push(DevinSessionRow {
        id: "unsafe-sess".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: Some(MAX_SAFE_INTEGER + 1),
        hidden: 0,
        model: None,
        cogs_json: None,
    });
    let mut tracker = DevinHistoryTracker::new("salt");
    assert_eq!(
        tracker.read_conversation(
            &store,
            "missing",
            "/repo",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );
    assert_eq!(
        tracker.read_conversation(
            &store,
            "hidden-sess",
            "/repo",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );
    assert_eq!(
        tracker.read_conversation(
            &store,
            "sess-1",
            "/other",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );
    assert_eq!(
        tracker.read_conversation(
            &store,
            "unsafe-sess",
            "/repo",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );
    assert!(is_safe_integer(MAX_SAFE_INTEGER));
    assert!(!is_safe_integer(MAX_SAFE_INTEGER + 1));
}

#[test]
fn rejects_chains_exceeding_max_nodes_or_max_bytes_or_broken_parent() {
    let mut store = MemoryDevinStore::new();
    store.sessions.push(DevinSessionRow {
        id: "too-long".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: Some((MAX_NODES + 1) as i64),
        hidden: 0,
        model: None,
        cogs_json: None,
    });
    for i in 1..=(MAX_NODES + 1) as i64 {
        store.message_nodes.push(DevinMessageNodeRow {
            session_id: "too-long".to_string(),
            node_id: i,
            parent_node_id: if i == 1 { None } else { Some(i - 1) },
            chat_message: Some(r#"{"role":"user","content":"x"}"#.to_string()),
            created_at: 1000 + i,
        });
    }
    let mut tracker = DevinHistoryTracker::new("salt");
    assert_eq!(
        tracker.read_conversation(
            &store,
            "too-long",
            "/repo",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );

    // Exceeding MAX_BYTES on a single node
    let mut big_store = MemoryDevinStore::new();
    big_store.sessions.push(DevinSessionRow {
        id: "too-big".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: Some(1),
        hidden: 0,
        model: None,
        cogs_json: None,
    });
    big_store.message_nodes.push(DevinMessageNodeRow {
        session_id: "too-big".to_string(),
        node_id: 1,
        parent_node_id: None,
        chat_message: Some("a".repeat(MAX_BYTES + 1)),
        created_at: 1000,
    });
    assert_eq!(
        tracker.read_conversation(
            &big_store,
            "too-big",
            "/repo",
            &DevinPageOptions::default(),
            "/db"
        ),
        Err(DevinError::HistoryUnavailable)
    );
}

#[test]
fn pagination_cursors_and_revision_invalidation_work_correctly() {
    let mut store = MemoryDevinStore::new();
    store.sessions.push(DevinSessionRow {
        id: "paged".to_string(),
        working_directory: "/repo".to_string(),
        main_chain_id: Some(4),
        hidden: 0,
        model: Some("m".to_string()),
        cogs_json: None,
    });
    for (id, parent, role, text) in [
        (1, None, "user", "p1"),
        (2, Some(1), "assistant", "a1"),
        (3, Some(2), "user", "p2"),
        (4, Some(3), "assistant", "a2"),
    ] {
        store.message_nodes.push(DevinMessageNodeRow {
            session_id: "paged".to_string(),
            node_id: id,
            parent_node_id: parent,
            chat_message: Some(json!({"role": role, "content": text}).to_string()),
            created_at: 1_700_000_000 + id,
        });
    }
    let mut tracker = DevinHistoryTracker::new("salt");
    let p_last = tracker
        .read_conversation(
            &store,
            "paged",
            "/repo",
            &DevinPageOptions {
                prompts: Some(1.0),
                ..Default::default()
            },
            "/db",
        )
        .expect("last prompt");
    assert_eq!(p_last.turns.len(), 2);
    assert_eq!(p_last.turns[0].parts[0]["text"], "p2");
    let cursor = p_last.cursor.clone().expect("cursor");

    let p_prev = tracker
        .read_conversation(
            &store,
            "paged",
            "/repo",
            &DevinPageOptions {
                before: Some(cursor.clone()),
                limit: Some(10.0),
                ..Default::default()
            },
            "/db",
        )
        .expect("prev page");
    assert_eq!(p_prev.turns.len(), 2);
    assert_eq!(p_prev.turns[0].parts[0]["text"], "p1");
    assert!(p_prev.cursor.is_none());

    // Mutate chain to trigger revision bump -> old cursor must fail with HistoryChanged.
    store.sessions[0].main_chain_id = Some(2);
    let err = tracker.read_conversation(
        &store,
        "paged",
        "/repo",
        &DevinPageOptions {
            before: Some(cursor),
            ..Default::default()
        },
        "/db",
    );
    assert_eq!(err, Err(DevinError::HistoryChanged));
}

#[test]
fn global_devin_conversation_and_forget_and_default_path() {
    let store = sample_store();
    forget_devin_state(None, None, None);
    let p1 = devin_conversation(
        &store,
        "sess-1",
        "/repo",
        &DevinPageOptions::default(),
        Some("/tmp/devin-test.db"),
    )
    .expect("p1");
    let p2 = devin_conversation(
        &store,
        "sess-1",
        "/repo",
        &DevinPageOptions::default(),
        Some("/tmp/devin-test.db"),
    )
    .expect("p2");
    assert_eq!(p1.history_id, p2.history_id);
    assert_eq!(p1.version, p2.version);

    forget_devin_state(Some("sess-1"), Some("/repo"), Some("/tmp/devin-test.db"));
    let p3 = devin_conversation(
        &store,
        "sess-1",
        "/repo",
        &DevinPageOptions::default(),
        Some("/tmp/devin-test.db"),
    )
    .expect("p3");
    assert_ne!(p1.history_id, p3.history_id);

    assert_eq!(
        default_devin_db_path_with(Some("/xdg/data"), "/home/u"),
        "/xdg/data/devin/cli/sessions.db"
    );
    assert_eq!(
        default_devin_db_path_with(None, "/home/u"),
        "/home/u/.local/share/devin/cli/sessions.db"
    );
}
