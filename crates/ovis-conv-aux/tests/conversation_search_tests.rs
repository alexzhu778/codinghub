use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::conversation_search::{
    MAX_PAGE_PROMPTS, SEARCH_MATCHES, SEARCH_PAGES, SearchConversationOptions,
    conversation_turn_anchor, search_conversation_pages, search_pattern, search_turns,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationPage, ConversationUnavailable, RecognizedConversation,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, ConversationTurn, TurnRole};
use serde_json::json;

fn empty_meta() -> ConversationMetadata {
    ConversationMetadata {
        model: None,
        reasoning_effort: None,
        context: None,
        provider: None,
        permission_mode: None,
    }
}

fn text_turn(role: TurnRole, ts: &str, text: &str) -> ConversationTurn {
    ConversationTurn {
        role,
        ts: Some(ts.to_string()),
        end_ts: None,
        text_rows: None,
        parts: vec![json!({"kind": "text", "text": text})],
    }
}

#[test]
fn finds_user_words_and_agent_answers_never_thinking_or_tool_output() {
    let turns = vec![
        ConversationTurn {
            role: TurnRole::User,
            ts: Some("2026-10-01T00:00:01Z".to_string()),
            end_ts: None,
            text_rows: None,
            parts: vec![json!({"kind": "text", "text": "Why does the  Deploy\nscript fail?"})],
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: Some("2026-10-01T00:00:02Z".to_string()),
            end_ts: None,
            text_rows: None,
            parts: vec![
                json!({"kind": "thinking", "text": "the deploy script, thought about"}),
                json!({"kind": "tool", "name": "Bash", "output": "deploy script printed this"}),
                json!({"kind": "text", "text": "The deploy script needs its token. It was rotated last week, so the old one in the environment is refused."}),
            ],
        },
    ];
    let pattern = search_pattern("deploy script").expect("pattern");
    let matches = search_turns(&turns, &pattern);
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].role, TurnRole::Assistant);
    assert_eq!(matches[0].before, "The ");
    assert_eq!(matches[0].r#match, "deploy script");
    assert_eq!(
        matches[0].after,
        " needs its token. It was rotated last week, so the old one in the environment is refused."
    );
    assert_eq!(matches[1].role, TurnRole::User);
    assert_eq!(matches[1].before, "Why does the ");
    assert_eq!(matches[1].r#match, "Deploy script");
    assert_eq!(matches[1].after, " fail?");
    assert_eq!(matches[0].turn, conversation_turn_anchor(&turns[1]));
    assert_eq!(matches[1].turn, conversation_turn_anchor(&turns[0]));
}

#[test]
fn stops_at_page_match_and_time_budgets() {
    let mut pages_seen = Vec::new();
    let read = |page: ConversationPage| {
        pages_seen.push(page.before.clone().unwrap_or_else(|| "newest".to_string()));
        assert_eq!(page.prompts, Some(MAX_PAGE_PROMPTS as f64));
        let at: i64 = page
            .before
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        Ok(RecognizedConversation {
            activity: None,
            source: "claude-transcript".to_string(),
            turns: vec![text_turn(
                TurnRole::User,
                &at.to_string(),
                &format!("note {at}"),
            )],
            metadata: empty_meta(),
            screen: None,
            cursor: if at > 1 {
                Some((at - 1).to_string())
            } else {
                None
            },
            abandoned: None,
            transcript_bytes: None,
            history_id: "h".to_string(),
            version: "v".to_string(),
        })
    };

    let pattern = search_pattern("note").expect("pattern");
    let answer =
        search_conversation_pages(read, &pattern, &SearchConversationOptions::default(), || 0)
            .expect("search");
    assert_eq!(pages_seen.len(), SEARCH_PAGES);
    assert_eq!(answer.matches.len(), SEARCH_PAGES);
    assert_eq!(answer.cursor.as_deref(), Some("980"));
    assert_eq!(answer.history_id.as_deref(), Some("h"));

    // Match budget
    let many = |page: ConversationPage| {
        let at: i64 = page
            .before
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        let turns = (0..SEARCH_MATCHES)
            .map(|n| text_turn(TurnRole::User, &format!("{at}.{n}"), &format!("note {at}")))
            .collect();
        Ok(RecognizedConversation {
            activity: None,
            source: "claude-transcript".to_string(),
            turns,
            metadata: empty_meta(),
            screen: None,
            cursor: Some((at - 1).to_string()),
            abandoned: None,
            transcript_bytes: None,
            history_id: "h".to_string(),
            version: "v".to_string(),
        })
    };
    let res_many =
        search_conversation_pages(many, &pattern, &SearchConversationOptions::default(), || 0)
            .expect("many");
    assert_eq!(res_many.matches.len(), SEARCH_MATCHES);

    // Time budget
    let mut clock: u64 = 0;
    let clock_cell = std::cell::Cell::new(0u64);
    let slow = |page: ConversationPage| {
        clock_cell.set(clock_cell.get() + 600);
        let at: i64 = page
            .before
            .as_deref()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1000);
        Ok(RecognizedConversation {
            activity: None,
            source: "claude-transcript".to_string(),
            turns: vec![text_turn(
                TurnRole::User,
                &at.to_string(),
                &format!("note {at}"),
            )],
            metadata: empty_meta(),
            screen: None,
            cursor: Some((at - 1).to_string()),
            abandoned: None,
            transcript_bytes: None,
            history_id: "h".to_string(),
            version: "v".to_string(),
        })
    };
    let res_slow = search_conversation_pages(
        slow,
        &pattern,
        &SearchConversationOptions::default(),
        || {
            clock = clock_cell.get();
            clock
        },
    )
    .expect("slow");
    assert_eq!(res_slow.matches.len(), 2);
}

#[test]
fn refuses_page_from_another_history() {
    let read = |_page: ConversationPage| {
        Ok(RecognizedConversation {
            activity: None,
            source: "claude-transcript".to_string(),
            turns: vec![],
            metadata: empty_meta(),
            screen: None,
            cursor: Some("1".to_string()),
            abandoned: None,
            transcript_bytes: None,
            history_id: "new".to_string(),
            version: "v".to_string(),
        })
    };
    let pattern = search_pattern("x").expect("pattern");
    let opts = SearchConversationOptions {
        before: Some("5".to_string()),
        history_id: Some("old".to_string()),
    };
    let err = search_conversation_pages(read, &pattern, &opts, || 0).expect_err("history changed");
    assert!(matches!(err, ConvAuxError::HistoryChanged(_)));
}

#[test]
fn unavailable_after_first_page_becomes_history_changed_but_first_page_stays_unavailable() {
    let mut reads = 0usize;
    let gone = |_page: ConversationPage| {
        reads += 1;
        if reads == 1 {
            Ok(RecognizedConversation {
                activity: None,
                source: "claude-transcript".to_string(),
                turns: vec![text_turn(TurnRole::User, "1", "x")],
                metadata: empty_meta(),
                screen: None,
                cursor: Some("1".to_string()),
                abandoned: None,
                transcript_bytes: None,
                history_id: "h".to_string(),
                version: "v".to_string(),
            })
        } else {
            Err(ConvAuxError::from(ConversationUnavailable::new(
                "no_session_path",
                None,
                None,
                None,
            )))
        }
    };
    let pattern = search_pattern("x").expect("pattern");
    let err1 =
        search_conversation_pages(gone, &pattern, &SearchConversationOptions::default(), || 0)
            .expect_err("second page gone");
    assert!(matches!(err1, ConvAuxError::HistoryChanged(_)));

    let none = |_page: ConversationPage| {
        Err(ConvAuxError::from(ConversationUnavailable::new(
            "no_session_path",
            None,
            None,
            None,
        )))
    };
    let err2 =
        search_conversation_pages(none, &pattern, &SearchConversationOptions::default(), || 0)
            .expect_err("first page unavailable");
    assert!(matches!(err2, ConvAuxError::ConversationUnavailable(_)));
}

#[test]
fn excludes_assistant_commentary_phase_and_rejects_blank_query() {
    assert!(search_pattern("   \u{00A0}\t ").is_none());
    let turns = vec![
        text_turn(TurnRole::User, "2026-10-01T00:00:00Z", "rename the flag"),
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: Some("2026-10-01T00:00:01Z".to_string()),
            end_ts: None,
            text_rows: None,
            parts: vec![
                json!({"kind": "text", "text": "Renaming the flag now.", "phase": "commentary"}),
                json!({"kind": "text", "text": "The flag is renamed.", "phase": "final_answer"}),
            ],
        },
    ];
    let pattern = search_pattern("flag").expect("pattern");
    let matches = search_turns(&turns, &pattern);
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].before, "The ");
    assert_eq!(matches[0].r#match, "flag");
    assert_eq!(matches[0].after, " is renamed.");
    assert_eq!(
        matches[0].turn,
        "assistant|2026-10-01T00:00:01Z|text|Renaming the flag now."
    );
}
