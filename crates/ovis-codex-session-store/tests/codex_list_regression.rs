use ovis_codex_session_store::{Candidate, Said, match_codex_transcript};
use std::collections::{HashMap, HashSet};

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

const QUESTION: &str = "Summarize the current work and the next steps.";
const ANSWER: &str = "The current status is recorded below.\n\n| Item | Status |\n|---|---|\n| Preparation | Complete |\n| Review | Pending |\n\nNext, proceed in this order.\n\n1. Verify the project account.\n2. Submit the application and supporting documents.\n3. Confirm the scope and estimated costs.\n\nThe application has not yet been submitted.";

fn event(payload: Value) -> String {
    json!({ "type": "event_msg", "payload": payload }).to_string()
}

fn candidate(path: &str, response: &str, asked: &str) -> Candidate {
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
                    "content": [{ "type": "output_text", "text": response }]
                }
            })
            .to_string(),
            event(json!({
                "type": "task_complete",
                "turn_id": "t",
                "last_agent_message": response
            })),
        ]
        .join("\n"),
    }
}

const SCREEN: &str = "› Summarize the current work and the next steps.

• The current status is recorded below.

   Item           Status
  ━━━━━━━━━━━━━━  ━━━━━━━━━
   Preparation    Complete
  ──────────────  ─────────
   Review         Pending

  Next, proceed in this order.

  1. Verify the project account.
  2. Submit the application and supporting documents.
  3. Confirm the scope and estimated costs.

  The application has not yet been submitted.

  Worked for 13s • 3:12 PM
                       ⚠ weekly limit: 15% left · /status

› Ask Codex to do anything

  GPT-6.1-Sol high Fast · Context 23% left
  ← for agents · ? for shortcuts";

#[test]
fn matches_a_completed_answer_containing_a_table_and_an_ordered_list() {
    assert_eq!(
        match_default(SCREEN, &[candidate("own", ANSWER, QUESTION)],),
        Some("own".to_string())
    );
}

#[test]
fn requires_the_exact_unique_completed_answer_and_its_prompt() {
    assert_eq!(
        match_default(
            SCREEN,
            &[
                candidate("own", ANSWER, QUESTION),
                candidate("twin", ANSWER, QUESTION),
            ],
        ),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("estimated costs", "confirmed costs"),
            &[candidate("own", ANSWER, QUESTION)],
        ),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("2. Submit", "4. Submit"),
            &[candidate("own", ANSWER, QUESTION)],
        ),
        None
    );
    assert_eq!(
        match_default(SCREEN, &[candidate("own", ANSWER, "Another question")],),
        None
    );
    assert_eq!(
        match_default(
            &SCREEN.replace("Review         Pending", "Review         Complete"),
            &[candidate("own", ANSWER, QUESTION)],
        ),
        None
    );
}

#[test]
fn does_not_bind_when_another_candidate_may_have_been_asked_the_same_prompt() {
    let unfinished = Candidate {
        path: "unfinished".to_string(),
        text: event(json!({
            "type": "item_completed",
            "turn_id": "u",
            "item": { "type": "UserMessage", "content": [{ "text": QUESTION }] }
        })),
    };
    let missing_prompt = Candidate {
        path: "cut".to_string(),
        text: json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Answer from an unknown prompt." }]
            }
        })
        .to_string(),
    };
    assert_eq!(
        match_default(SCREEN, &[candidate("own", ANSWER, QUESTION), unfinished],),
        None
    );
    assert_eq!(
        match_default(
            SCREEN,
            &[candidate("own", ANSWER, QUESTION), missing_prompt],
        ),
        None
    );
    assert_eq!(
        match_default(
            SCREEN,
            &[
                candidate("own", ANSWER, QUESTION),
                candidate(
                    "other",
                    "An unrelated complete response.",
                    "A different question.",
                ),
            ],
        ),
        Some("own".to_string())
    );
}

#[test]
fn accepts_a_list_that_starts_at_a_later_number_and_wraps_within_a_word() {
    let numbered = ANSWER
        .replace("1. Verify", "4. Verify")
        .replace("2. Submit", "5. Submit")
        .replace("3. Confirm", "6. Confirm");
    let shown = SCREEN
        .replace("1. Verify", "4. Verify")
        .replace("2. Submit", "5. Submit")
        .replace("3. Confirm", "6. Confirm")
        .replace(
            "application and supporting",
            "appli\n    cation and supporting",
        );
    assert_eq!(
        match_default(&shown, &[candidate("own", &numbered, QUESTION)],),
        Some("own".to_string())
    );
}

#[test]
fn accepts_exact_weekly_notices_wrapped_at_a_narrow_pane_width() {
    let wrapped = SCREEN
        .replace(
            "  Worked for 13s • 3:12 PM\n",
            "  Worked for 13s • 3:12 PM\n\n⚠ Heads up, you have less than 25% of your weekly limit left. Run /\n  status for a breakdown.\n",
        )
        .replace(
            "⚠ weekly limit: 15% left · /status",
            "⚠ weekly limit: 15% left · /sta\n  tus",
        );
    assert_eq!(
        match_default(&wrapped, &[candidate("own", ANSWER, QUESTION)],),
        Some("own".to_string())
    );
    assert_eq!(
        match_default(
            &wrapped.replace("status for a breakdown.", "status to proceed."),
            &[candidate("own", ANSWER, QUESTION)],
        ),
        None
    );
}
