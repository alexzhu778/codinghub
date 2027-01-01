use std::collections::{HashMap, HashSet};

use ovis_codex_session_store::{Candidate, Said, match_codex_transcript};

fn match_default(screen: &str, candidates: &[Candidate]) -> Option<String> {
    match_codex_transcript(
        screen,
        candidates,
        &HashSet::new(),
        &HashMap::<String, Said>::new(),
        false,
        None,
    )
}

fn match_with_owners(
    screen: &str,
    candidates: &[Candidate],
    owners: &HashSet<String>,
) -> Option<String> {
    match_codex_transcript(
        screen,
        candidates,
        &HashSet::new(),
        &HashMap::<String, Said>::new(),
        false,
        Some(owners),
    )
}
use serde_json::{Value, json};

const PROMPT: &str = "Start the local development server.";
const ANSWER: &str = "The local server is ready. [http://127.0.0.1:4317](http://127.0.0.1:4317) is the address.\n\nUse a development account to sign in.";
const TEXT: &str = "The implementation preserves request metadata and trace identifiers while masking sensitive values.";
const URL: &str = "http://127.0.0.1:4317";

fn event(payload: Value) -> String {
    json!({ "type": "event_msg", "payload": payload }).to_string()
}

fn candidate(path: &str, text: &str, asked: &str) -> Candidate {
    Candidate {
        path: path.to_string(),
        text: [
            event(json!({
                "type": "item_completed",
                "turn_id": "t",
                "item": { "type": "UserMessage", "content": [{ "text": asked }] }
            })),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": text }]
                }
            })
            .to_string(),
            event(json!({
                "type": "task_complete",
                "turn_id": "t",
                "last_agent_message": text
            })),
        ]
        .join("\n"),
    }
}

const SCREEN: &str = "› Start the local development server.

• The local server is ready. http://127.0.0.1:4317 (http://127.0.0.1:4317) is the address.

  Use a development account to sign in.

  Worked for 17s • 3:50 PM

  1 background terminal running · /ps to view · /stop to close

  ⚠ weekly limit: 12% left · /status

› Ask Codex to do anything

  GPT-6.1 Terra xhigh Fast · main · Context 49% left
  ← for agents · ? for shortcuts";

fn shown_as(literal: &str) -> String {
    let start = SCREEN.find("• The local").expect("bullet start");
    let end = SCREEN.find("to sign in.").expect("bullet end") + "to sign in.".len();
    format!(
        "{}• {}{}",
        &SCREEN[..start],
        literal.replace('\n', "\n  "),
        &SCREEN[end..]
    )
}

fn owners_set() -> HashSet<String> {
    HashSet::from([
        "own".to_string(),
        "rendered".to_string(),
        "other".to_string(),
    ])
}

fn unfinished_candidate(path: &str, text: &str, older: bool) -> Candidate {
    let mut lines = Vec::new();
    if older {
        lines.push(event(json!({
            "type": "task_complete",
            "turn_id": "old",
            "last_agent_message": "A previous unrelated result."
        })));
    }
    lines.push(event(json!({
        "type": "item_completed",
        "turn_id": "t",
        "item": { "type": "UserMessage", "content": [{ "text": PROMPT }] }
    })));
    lines.push(
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": text }]
            }
        })
        .to_string(),
    );
    Candidate {
        path: path.to_string(),
        text: lines.join("\n"),
    }
}

#[test]
fn matches_a_complete_linked_reply_with_a_native_background_terminal_notice() {
    assert_eq!(
        match_default(SCREEN, &[candidate("own", ANSWER, PROMPT)]),
        Some("own".to_string())
    );
    assert_eq!(
        match_default(
            &SCREEN.replace(
                "  1 background terminal running · /ps to view · /stop to close\n",
                ""
            ),
            &[candidate("own", ANSWER, PROMPT)]
        ),
        Some("own".to_string())
    );
}

#[test]
fn recognizes_every_integer_percentage_from_zero_to_100_in_either_notice_order() {
    let own = [candidate("own", ANSWER, PROMPT)];
    for threshold in 0..=100 {
        let notice = format!(
            "⚠ Heads up, you have less than {threshold}% of your weekly limit left. Run /status for a breakdown."
        );
        let with_remaining = SCREEN.replace("12% left", &format!("{threshold}% left"));
        let wrapped = notice.replace("weekly limit", "weekly\n  limit");
        for text in [
            with_remaining.replace("  1 background", &format!("{notice}\n\n  1 background")),
            with_remaining.replace("  ⚠ weekly", &format!("{notice}\n\n  ⚠ weekly")),
            with_remaining.replace("  1 background", &format!("{wrapped}\n\n  1 background")),
        ] {
            assert_eq!(
                match_default(&text, &own),
                Some("own".to_string()),
                "failed for threshold={threshold}"
            );
            assert_eq!(
                match_default(
                    &text.replace("Run /status for a breakdown.", "Run /status to proceed."),
                    &own
                ),
                None,
                "should reject altered notice for threshold={threshold}"
            );
        }
    }
}

#[test]
fn does_not_discard_impossible_percentages_or_different_warning_text() {
    let own = [candidate("own", ANSWER, PROMPT)];
    for percentage in ["101", "1000", "-1", "9.5"] {
        let invalid = format!(
            "⚠ Heads up, you have less than {percentage}% of your weekly limit left. Run /status for a breakdown."
        );
        assert_eq!(
            match_default(
                &SCREEN.replace("  1 background", &format!("{invalid}\n\n  1 background")),
                &own
            ),
            None
        );
        assert_eq!(
            match_default(
                &SCREEN.replace("12% left", &format!("{percentage}% left")),
                &own
            ),
            None
        );
    }
}

#[test]
fn keeps_an_exact_reply_unbound_while_same_prompt_conversations_may_render_the_same() {
    let spaced_0 = format!("{TEXT} Read report (docs/my report.md) for details.");
    let spaced_1 = format!("{TEXT} Read [report](/repo/docs/my report.md) for details.");

    let unfinished_cut = Candidate {
        path: "rendered".to_string(),
        text: unfinished_candidate("rendered", &spaced_1, false)
            .text
            .split('\n')
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let finished_cut = Candidate {
        path: "rendered".to_string(),
        text: candidate("rendered", &spaced_1, PROMPT)
            .text
            .split('\n')
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n"),
    };

    let collisions: Vec<(&str, String, Candidate)> = vec![
        (
            "a spaced local link",
            spaced_0.clone(),
            candidate("rendered", &spaced_1, PROMPT),
        ),
        (
            "a bare URL",
            format!("{TEXT} Address: {URL} ({URL})."),
            candidate("rendered", &format!("{TEXT} Address: {URL}."), PROMPT),
        ),
        (
            "a renumbered list",
            format!(
                "{TEXT}\n\n4. Verify the project account.\n5. Submit the supporting documents."
            ),
            candidate(
                "rendered",
                &format!(
                    "{TEXT}\n\n4. Verify the project account.\n8. Submit the supporting documents."
                ),
                PROMPT,
            ),
        ),
        (
            "a reference link",
            format!("{TEXT} Read report for details."),
            candidate(
                "rendered",
                &format!(
                    "{TEXT} Read [report][ref] for details.\n\n[ref]: https://example.com/report"
                ),
                PROMPT,
            ),
        ),
        (
            "an unfinished turn",
            spaced_0.clone(),
            unfinished_candidate("rendered", &spaced_1, false),
        ),
        (
            "an unfinished turn after an older finished one",
            spaced_0.clone(),
            unfinished_candidate("rendered", &spaced_1, true),
        ),
        (
            "its prompt cut from the read",
            spaced_0.clone(),
            unfinished_cut,
        ),
        (
            "its finished turn's prompt cut from the read",
            spaced_0,
            finished_cut,
        ),
    ];

    let owners = owners_set();
    for (kind, literal, rendered) in collisions {
        assert_eq!(
            match_with_owners(
                &shown_as(&literal),
                &[candidate("own", &literal, PROMPT), rendered],
                &owners,
            ),
            None,
            "collision should stay unbound for: {kind}"
        );
    }
}

#[test]
fn keeps_an_exact_reply_unbound_while_same_prompt_conversation_answered_otherwise() {
    let spaced_0 = format!("{TEXT} Read report (docs/my report.md) for details.");
    let owners = owners_set();
    let pairs = [
        (
            format!("{TEXT} Read report (docs/report.md) for details."),
            format!("{TEXT} Read [summary](/repo/docs/summary.md) for details."),
        ),
        (
            spaced_0,
            format!("{TEXT} Read [summary](/repo/docs/my summary.md) for details."),
        ),
        (
            format!("{TEXT} Address: {URL} ({URL})."),
            format!("{TEXT} Address: http://127.0.0.1:4321."),
        ),
        (
            format!(
                "{TEXT}\n\n4. Verify the project account.\n5. Submit the supporting documents."
            ),
            format!("{TEXT}\n\n4. Close the project account.\n8. Submit the supporting documents."),
        ),
    ];
    for (literal, other) in pairs {
        assert_eq!(
            match_with_owners(
                &shown_as(&literal),
                &[
                    candidate("own", &literal, PROMPT),
                    candidate("other", &other, PROMPT),
                ],
                &owners,
            ),
            None
        );
    }
}

#[test]
fn matches_an_exact_or_rendered_reply_when_its_conversation_is_the_only_one_asked_the_prompt_shown()
{
    let spaced_0 = format!("{TEXT} Read report (docs/my report.md) for details.");
    let elsewhere = candidate(
        "other",
        "The release notes list three fixes and one new setting for remote access.",
        "Summarize the release notes.",
    );
    let owners = owners_set();
    for (shown, recorded) in [
        (shown_as(&spaced_0), spaced_0.as_str()),
        (SCREEN.to_string(), ANSWER),
    ] {
        assert_eq!(
            match_with_owners(
                &shown,
                &[candidate("own", recorded, PROMPT), elsewhere.clone()],
                &owners,
            ),
            Some("own".to_string())
        );
        assert_eq!(
            match_with_owners(&shown, &[candidate("own", recorded, PROMPT)], &owners),
            Some("own".to_string())
        );
    }
}

#[test]
fn matches_an_exact_reply_while_another_conversation_asked_the_prompt_only_before_its_latest_finished_turn()
 {
    let spaced_0 = format!("{TEXT} Read report (docs/my report.md) for details.");
    let turn = |id: &str, asked: &str, said: &str| -> Vec<String> {
        vec![
            event(json!({
                "type": "item_completed",
                "turn_id": id,
                "item": { "type": "UserMessage", "content": [{ "text": asked }] }
            })),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": said }]
                }
            })
            .to_string(),
            event(json!({
                "type": "task_complete",
                "turn_id": id,
                "last_agent_message": said
            })),
        ]
    };

    let notes = "The release notes list three fixes for reconnecting panes and one new setting for remote access from a phone.";
    let mut later_lines = turn(
        "a",
        PROMPT,
        "The build cache was cleared and the dependencies were installed again.",
    );
    later_lines.extend(turn("b", "Summarize the release notes.", notes));
    let later = Candidate {
        path: "other".to_string(),
        text: later_lines.join("\n"),
    };
    let owners = owners_set();

    for (shown, recorded) in [
        (shown_as(&spaced_0), spaced_0.as_str()),
        (SCREEN.to_string(), ANSWER),
    ] {
        assert_eq!(
            match_with_owners(
                &shown,
                &[candidate("own", recorded, PROMPT), later.clone()],
                &owners,
            ),
            Some("own".to_string())
        );
    }

    let literal = format!("{TEXT} Read report for details.");
    let reference = format!(
        "{TEXT} Read [report][ref] for details.\n\n[ref]: https://example.com/a-long-reference-target-not-on-screen"
    );
    for said in [notes, reference.as_str()] {
        let cut = Candidate {
            path: "other".to_string(),
            text: turn("b", PROMPT, said)[1..].join("\n"),
        };
        assert_eq!(
            match_with_owners(
                &shown_as(&literal),
                &[candidate("own", &literal, PROMPT), cut],
                &owners,
            ),
            None
        );
    }

    let mut again_lines: Vec<String> = later.text.split('\n').map(String::from).collect();
    again_lines.push(event(json!({
        "type": "item_completed",
        "turn_id": "c",
        "item": { "type": "UserMessage", "content": [{ "text": PROMPT }] }
    })));
    let again = Candidate {
        path: "other".to_string(),
        text: again_lines.join("\n"),
    };
    assert_eq!(
        match_with_owners(SCREEN, &[candidate("own", ANSWER, PROMPT), again], &owners),
        None
    );

    let mut begun_lines = turn("a", PROMPT, &reference);
    begun_lines.push(event(json!({
        "type": "item_completed",
        "turn_id": "b",
        "item": { "type": "UserMessage", "content": [{ "text": "Summarize the release notes." }] }
    })));
    let begun = Candidate {
        path: "other".to_string(),
        text: begun_lines.join("\n"),
    };
    let turn_a = turn("a", PROMPT, &reference);
    let idless = Candidate {
        path: "other".to_string(),
        text: [
            event(json!({ "type": "user_message", "message": PROMPT })),
            turn_a[1].clone(),
            event(json!({ "type": "task_complete", "last_agent_message": reference })),
            event(json!({ "type": "user_message", "message": "Summarize the release notes." })),
        ]
        .join("\n"),
    };
    for other in [begun, idless] {
        assert_eq!(
            match_with_owners(
                &shown_as(&literal),
                &[candidate("own", &literal, PROMPT), other],
                &owners,
            ),
            None
        );
    }
}

#[test]
fn keeps_changed_ambiguous_unfinished_and_unknown_replies_unbound() {
    assert_eq!(
        match_default(
            SCREEN,
            &[
                candidate("own", ANSWER, PROMPT),
                candidate("twin", ANSWER, PROMPT),
            ],
        ),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace(":4317", ":4321"),
            &[candidate("own", ANSWER, PROMPT)],
        ),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("to sign in", "to log out"),
            &[candidate("own", ANSWER, PROMPT)],
        ),
        None
    );
    let unfinished = Candidate {
        path: "unfinished".to_string(),
        text: event(json!({
            "type": "item_completed",
            "turn_id": "other",
            "item": { "type": "UserMessage", "content": [{ "text": PROMPT }] }
        })),
    };
    assert_eq!(
        match_default(SCREEN, &[candidate("own", ANSWER, PROMPT), unfinished]),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("/stop to close", "/stop to proceed"),
            &[candidate("own", ANSWER, PROMPT)],
        ),
        None
    );
}
