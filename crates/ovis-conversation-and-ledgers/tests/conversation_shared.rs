use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_conversation_and_ledgers::conversation_shared::{
    BoundScope, COPILOT_STORE_DIAGNOSTICS, COPILOT_UNAVAILABLE_REASONS, ConversationNotStarted,
    ConversationPage, ConversationReadPending, ConversationUnavailable, FileIdValue, FileIdentity,
    HistoryChanged, OpenBoundError, PaginateTurnsOptions, TRANSCRIPT_WINDOW_BYTES,
    UNAVAILABLE_DIAGNOSTICS, answer_version_with_salt, bind_file, check_bound_file,
    copilot_recoverable, open_bound, paginate_turns, read_bound, unavailable_reason,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, ConversationTurn, TurnRole};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// Original test 1 from conversation-shared.test.ts:
// "holds a file past 2^63 to its inode whether a stat gives it as a number, unsigned or signed (#4089)"
#[test]
fn holds_a_file_past_2_63_to_its_inode_whether_stat_gives_number_unsigned_or_signed_4089() {
    let path = PathBuf::from("transcript.jsonl");
    let unsigned: u64 = 10_727_827_628_292_156_347;
    let signed: i64 = unsigned as i64;
    let opened = |authorized: FileIdentity, stat: FileIdentity| -> &'static str {
        match read_bound(&[(path.clone(), authorized)], || {
            check_bound_file(&path, stat)
        }) {
            Ok(()) => "open",
            Err(ConversationReadPending) => "refused",
        }
    };

    assert_eq!(
        opened(
            FileIdentity::new(
                FileIdValue::Float(194.0),
                FileIdValue::Float(unsigned as f64)
            ),
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Signed(signed)),
        ),
        "open"
    );
    assert_eq!(
        opened(
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Unsigned(unsigned)),
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Signed(signed)),
        ),
        "open"
    );
    assert_eq!(
        opened(
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Signed(signed)),
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Signed(signed - 1)),
        ),
        "refused"
    );
    assert_eq!(
        opened(
            FileIdentity::new(
                FileIdValue::Float(194.0),
                FileIdValue::Float(unsigned as f64)
            ),
            FileIdentity::new(
                FileIdValue::Unsigned(194),
                FileIdValue::Signed(signed + 4096)
            ),
        ),
        "refused"
    );
    assert_eq!(
        opened(
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Unsigned(unsigned)),
            FileIdentity::new(
                FileIdValue::Unsigned(194),
                FileIdValue::Signed((unsigned + 1) as i64)
            ),
        ),
        "refused"
    );
    // Also verify dev mismatch refuses
    assert_eq!(
        opened(
            FileIdentity::new(FileIdValue::Unsigned(194), FileIdValue::Unsigned(unsigned)),
            FileIdentity::new(FileIdValue::Unsigned(195), FileIdValue::Unsigned(unsigned)),
        ),
        "refused"
    );
}

// Original test 2 from conversation-shared.test.ts:
// "keeps two interleaved lookups' bindings of one path apart, through their awaits and a rejected one, and none after them"
#[test]
fn keeps_two_interleaved_lookups_bindings_of_one_path_apart_through_awaits_and_rejection() {
    let root = make_temp_dir("bound-steps-");
    let path = root.join("transcript.jsonl");
    fs::write(&path, "the pane's own\n").expect("write transcript");
    let own_meta = fs::metadata(&path).expect("stat transcript");
    let own = FileIdentity::from_metadata(&own_meta);
    let other = match own.ino {
        FileIdValue::Unsigned(ino) => FileIdentity::new(own.dev, FileIdValue::Unsigned(ino + 1)),
        _ => unreachable!(),
    };

    let opened = || -> &'static str {
        match open_bound(&path) {
            Ok(_file) => "open",
            Err(OpenBoundError::Pending(ConversationReadPending)) => "refused",
            Err(OpenBoundError::Io(_)) => "error",
        }
    };

    let mut mine_scope = BoundScope::new(&[(path.clone(), own)]);
    let mut theirs_scope = BoundScope::new(&[(path.clone(), other)]);

    let mut mine = Vec::new();
    let mut theirs = Vec::new();
    for step in 0..3 {
        mine.push(mine_scope.step(opened));
        if step == 1 {
            theirs.push("rejected");
        }
        theirs.push(theirs_scope.step(opened));
    }

    assert_eq!(mine.join(","), "open,open,open");
    assert_eq!(theirs.join(","), "refused,rejected,refused,refused");
    // No bindings remain active outside scopes
    assert_eq!(opened(), "open");

    // Scope restores cleanly even on panic/unwind
    let mut failing_scope = BoundScope::new(&[(path.clone(), other)]);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        failing_scope.step(|| {
            assert_eq!(opened(), "refused");
            panic!("broken");
        });
    }));
    assert!(panicked.is_err());
    assert_eq!(opened(), "open");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn copilot_recoverable_and_unavailable_reason_cover_all_branches() {
    assert_eq!(TRANSCRIPT_WINDOW_BYTES, 16 * 1024 * 1024);
    assert_eq!(COPILOT_STORE_DIAGNOSTICS.len(), 19);
    assert_eq!(COPILOT_UNAVAILABLE_REASONS.len(), 42);
    assert_eq!(UNAVAILABLE_DIAGNOSTICS.len(), 44);

    assert!(!copilot_recoverable(None));
    assert!(!copilot_recoverable(Some("agent_cwd_missing")));
    assert!(copilot_recoverable(Some("copilot_store_unproved")));
    assert!(copilot_recoverable(Some("copilot_api_rpc_timeout")));
    for settled in [
        "copilot_session_unregistered",
        "copilot_peer_conflict",
        "copilot_report_mismatch",
        "copilot_api_no_foreground",
        "copilot_api_foreground_changed",
        "copilot_api_unsupported_protocol",
    ] {
        assert!(!copilot_recoverable(Some(settled)), "{settled} is settled");
    }

    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new(
            "anything",
            None,
            Some("agent_cwd_missing".into()),
            None,
        )),
        Some("no_folder")
    );
    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new(
            "no_session_id",
            None,
            Some("copilot_log_missing".into()),
            None,
        )),
        None
    );
    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new(
            "no_session_id",
            None,
            None,
            None
        )),
        Some("not_found")
    );
    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new(
            "no_session_path",
            None,
            None,
            None
        )),
        Some("not_found")
    );
    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new(
            "no_recognized_transcript",
            None,
            None,
            None
        )),
        Some("no_reader")
    );
    for msg in [
        "transcript_missing",
        "transcript_unreadable",
        "branch_unreadable",
    ] {
        assert_eq!(
            unavailable_reason(&ConversationUnavailable::new(msg, None, None, None)),
            Some("unreadable")
        );
    }
    assert_eq!(
        unavailable_reason(&ConversationUnavailable::new("other", None, None, None)),
        None
    );

    let not_started = ConversationNotStarted::new("sess-1", None, None);
    assert_eq!(not_started.source, "omp-transcript");
    assert_eq!(not_started.identity, "sess-1");
    assert_eq!(not_started.to_string(), "session_not_written");
}

#[test]
fn read_bound_first_binding_wins_and_paginate_turns_boundaries() {
    let path = PathBuf::from("a.jsonl");
    let id1 = FileIdentity::new(FileIdValue::Unsigned(1), FileIdValue::Unsigned(10));
    let id2 = FileIdentity::new(FileIdValue::Unsigned(1), FileIdValue::Unsigned(20));
    // Outer binding wins over inner rebind
    read_bound(&[(path.clone(), id1)], || {
        read_bound(&[(path.clone(), id2)], || {
            bind_file(&path, id2);
            assert!(check_bound_file(&path, id1).is_ok());
            assert!(check_bound_file(&path, id2).is_err());
        });
    });

    // Pagination tests
    let turns: Vec<ConversationTurn> = (0..6)
        .map(|i| ConversationTurn {
            role: if i % 2 == 0 {
                TurnRole::User
            } else {
                TurnRole::Assistant
            },
            ts: Some(format!("2026-01-01T00:00:0{i}.000Z")),
            end_ts: None,
            text_rows: None,
            parts: vec![serde_json::json!({"kind": "text", "text": format!("t{i}")})],
        })
        .collect();

    let page1 = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "hist1",
        metadata: ConversationMetadata::default(),
        text_digest: "dig",
        page: ConversationPage::default(),
        default_window: 2,
        supports_prompts: false,
    })
    .expect("page1");
    assert_eq!(page1.turns.len(), 2);
    assert!(page1.cursor.is_some());
    assert_eq!(page1.history_id, "hist1");
    assert_eq!(page1.version.len(), 22);

    // Fetch earlier page using before=cursor
    let page2 = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "hist1",
        metadata: ConversationMetadata::default(),
        text_digest: "dig",
        page: ConversationPage {
            before: page1.cursor.clone(),
            ..ConversationPage::default()
        },
        default_window: 2,
        supports_prompts: false,
    })
    .expect("page2");
    assert_eq!(page2.turns.len(), 2);
    assert!(page2.cursor.is_some());

    // Fetch by prompts count (supports_prompts=true)
    let by_prompts = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "hist1",
        metadata: ConversationMetadata::default(),
        text_digest: "dig",
        page: ConversationPage {
            prompts: Some(2.9),
            ..ConversationPage::default()
        },
        default_window: 50,
        supports_prompts: true,
    })
    .expect("by_prompts");
    // 2 trailing user prompts are at indices 2 and 4 -> start=2, turns 2..6 (4 turns)
    assert_eq!(by_prompts.turns.len(), 4);
    assert!(by_prompts.cursor.is_some());

    // Invalid cursor -> HistoryChanged
    let bad = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "hist1",
        metadata: ConversationMetadata::default(),
        text_digest: "dig",
        page: ConversationPage {
            before: Some("hist1:2:0000000000000000".into()),
            ..ConversationPage::default()
        },
        default_window: 2,
        supports_prompts: false,
    });
    assert_eq!(bad.unwrap_err(), HistoryChanged);

    // Deterministic version with explicit salt
    let v1 = answer_version_with_salt("salt", "k", "sig");
    let v2 = answer_version_with_salt("salt", "k", "sig");
    let v3 = answer_version_with_salt("salt", "k", "sig2");
    assert_eq!(v1, v2);
    assert_ne!(v1, v3);
    assert_eq!(v1.len(), 22);
}

#[test]
fn paginate_turns_since_after_before_returns_empty_slice() {
    let turns: Vec<ConversationTurn> = (0..4)
        .map(|i| ConversationTurn {
            role: if i % 2 == 0 {
                TurnRole::User
            } else {
                TurnRole::Assistant
            },
            ts: None,
            end_ts: None,
            text_rows: None,
            parts: vec![serde_json::json!({"kind": "text", "text": format!("m{i}")})],
        })
        .collect();

    // First obtain valid cursors at index 2 and index 3.
    let p_at_3 = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "h",
        metadata: ConversationMetadata::default(),
        text_digest: "d",
        page: ConversationPage::default(),
        default_window: 1,
        supports_prompts: false,
    })
    .expect("p_at_3");
    let c3 = p_at_3.cursor.expect("cursor at 3");

    let p_at_2 = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "h",
        metadata: ConversationMetadata::default(),
        text_digest: "d",
        page: ConversationPage::default(),
        default_window: 2,
        supports_prompts: false,
    })
    .expect("p_at_2");
    let c2 = p_at_2.cursor.expect("cursor at 2");

    // since=3 > before=2: JS turns.slice(3, 2) returns [] and cursor is at start=3.
    let inverted = paginate_turns(PaginateTurnsOptions {
        source: "codex-transcript".into(),
        turns: &turns,
        history: "h",
        metadata: ConversationMetadata::default(),
        text_digest: "d",
        page: ConversationPage {
            before: Some(c2),
            since: Some(c3.clone()),
            ..ConversationPage::default()
        },
        default_window: 50,
        supports_prompts: false,
    })
    .expect("inverted range");
    assert!(inverted.turns.is_empty());
    assert_eq!(inverted.cursor, Some(c3));
}
