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
use serde_json::{Value, json};

const PROMPT: &str = "Keep login results for diagnosis.";
const ANSWER: &str = "Keep **login results** even on success.\n\n| Request | `result` |\n|---|---|\n| Regular success | Exclude |\n| Login success | Keep |\n| Failure | Keep |\n\nPreserve request metadata and trace identifiers. Mask JWT values before recording login responses. This policy is not applied yet.";

fn event(payload: Value) -> String {
    json!({
        "type": "event_msg",
        "timestamp": "2026-11-03T04:42:35Z",
        "payload": payload,
    })
    .to_string()
}

fn own_candidate() -> Candidate {
    Candidate {
        path: "own".to_string(),
        text: [
            event(json!({
                "type": "item_completed",
                "turn_id": "t",
                "item": { "type": "UserMessage", "content": [{ "text": PROMPT }] }
            })),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": ANSWER }]
                }
            })
            .to_string(),
            event(json!({
                "type": "task_complete",
                "turn_id": "t",
                "last_agent_message": ANSWER
            })),
        ]
        .join("\n"),
    }
}

const SCREEN: &str = "› Keep login results for diagnosis.

• Keep login results even on success.

   Request          result
  ━━━━━━━━━━━━━━━━  ━━━━━━━━━━━━━
   Regular success  Exclude
  ────────────────  ─────────────
   Login success    Keep
  ────────────────  ─────────────
   Failure          Keep

  Preserve request metadata and trace identifiers. Mask JWT values before recording login responses. This policy is not applied yet.

  Worked for 8s • 1:42 PM
                      ⚠ weekly limit: 21% left · /status

› Ask Codex to do anything

  GPT-6.1 Terra xhigh fast · main · Context 70% left
  ← for agents · ? for shortcuts                         ⚠ 3 warnings · f2 to view";

#[test]
fn binds_a_completed_formatted_answer_above_the_0_166_model_and_limit_chrome() {
    let own = own_candidate();
    assert_eq!(
        match_default(SCREEN, std::slice::from_ref(&own)),
        Some("own".to_string())
    );
    let warned = SCREEN
        .replace(
            "  Worked for 8s • 1:42 PM\n",
            "  Worked for 8s • 1:42 PM\n\n⚠ Heads up, you have less than 25% of your weekly limit left. Run /status for a breakdown.\n",
        )
        .replace("xhigh fast ·", "xhigh Fast ·");
    assert_eq!(
        match_default(&warned, std::slice::from_ref(&own)),
        Some("own".to_string())
    );
    assert_eq!(
        match_default(
            &warned.replace("Run /status for a breakdown.", "Run /status to continue."),
            std::slice::from_ref(&own),
        ),
        None
    );
    let other = Candidate {
        path: "other".to_string(),
        text: own.text.clone(),
    };
    assert_eq!(match_default(&warned, &[own, other]), None);
}

#[test]
fn keeps_ambiguous_changed_unfinished_and_foreign_folder_answers_unbound() {
    let own = own_candidate();
    let twin = Candidate {
        path: "twin".to_string(),
        text: own.text.clone(),
    };
    assert_eq!(match_default(SCREEN, &[own.clone(), twin]), None);
    assert_eq!(
        match_default(
            &SCREEN.replace("Mask JWT", "Keep JWT"),
            std::slice::from_ref(&own)
        ),
        None
    );
    let unfinished_lines: Vec<&str> = own.text.split('\n').collect();
    let unfinished = Candidate {
        path: "own".to_string(),
        text: unfinished_lines[..unfinished_lines.len() - 1].join("\n"),
    };
    assert_eq!(match_default(SCREEN, &[unfinished]), None);
    let foreign_owners = HashSet::from(["elsewhere".to_string()]);
    assert_eq!(
        match_codex_transcript(
            SCREEN,
            std::slice::from_ref(&own),
            &HashSet::new(),
            &HashMap::new(),
            false,
            Some(&foreign_owners)
        ),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("21% left · /status", "21% left · arbitrary output"),
            &[own]
        ),
        None
    );
}

#[test]
fn keeps_a_rendered_answer_unbound_while_another_conversation_asked_the_same_prompt() {
    let asked = "Explain the implementation.";
    let conversation = |path: &str, said: &str, finished: bool| -> Candidate {
        let mut lines = vec![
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
                    "content": [{ "type": "output_text", "text": said }]
                }
            })
            .to_string(),
        ];
        if finished {
            lines.push(event(json!({
                "type": "task_complete",
                "turn_id": "t",
                "last_agent_message": said
            })));
        }
        Candidate {
            path: path.to_string(),
            text: lines.join("\n"),
        }
    };

    let plain = "The implementation preserves request metadata and trace identifiers while masking sensitive values before recording responses.";
    let bold = conversation(
        "bold",
        &format!(
            "{} Read report (docs/report.md) for details.",
            plain.replace("request metadata", "**request metadata**")
        ),
        true,
    );
    let linked = conversation(
        "linked",
        &format!("{plain} Read [report](/repo/docs/report.md) for details."),
        true,
    );
    let shown = format!(
        "› {asked}\n\n• {plain} Read report (docs/report.md) for details.\n\n  Worked for 8s • 1:42 PM\n\n› Ask Codex to do anything\n  GPT-6.1 Terra xhigh fast · /repo"
    );

    assert_eq!(
        match_default(&shown, std::slice::from_ref(&bold)),
        Some("bold".to_string())
    );
    assert_eq!(match_default(&shown, &[bold.clone(), linked.clone()]), None);
    assert_eq!(match_default(&shown, &[linked, bold.clone()]), None);

    let unfinished = conversation(
        "linked",
        &format!("{plain} Read [report](/repo/docs/report.md) for details."),
        false,
    );
    assert_eq!(
        match_default(&shown, &[bold.clone(), unfinished.clone()]),
        None
    );
    let bold_owners = HashSet::from(["bold".to_string()]);
    assert_eq!(
        match_codex_transcript(
            &shown,
            &[bold.clone(), unfinished.clone()],
            &HashSet::new(),
            &HashMap::new(),
            false,
            Some(&bold_owners)
        ),
        None
    );

    let cut = Candidate {
        path: "linked".to_string(),
        text: unfinished
            .text
            .split('\n')
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n"),
    };
    assert_eq!(match_default(&shown, &[bold, cut]), None);
}
