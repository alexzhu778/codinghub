//! 1:1 Rust port of Ovis `server/codex-question.test.ts` using bundled fixtures.

use std::fs;
use std::path::PathBuf;

use ovis_pi_codex_readers::codex_question::{
    AnswerServedOutcome, CodexAnswerValues, CodexAsk, CodexQuestion, CodexQuestionAnswers,
    CodexQuestionOption, CodexServedQuestionsBackend, CodexParsedPrompt, ParsedPromptOption,
    CodexPromptAnswer, answer_served, parse_codex_ask_request, question_closed, served_answers,
    with_served_ask,
};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn load_request_fixture() -> (String, Value) {
    let raw = fs::read_to_string(fixture_dir().join("codex-question-0.171.0.json")).unwrap();
    let parsed: Value = serde_json::from_str(&raw).unwrap();
    let key = parsed["id"].to_string();
    (key, parsed["params"].clone())
}

fn load_screen_fixture() -> String {
    fs::read_to_string(fixture_dir().join("codex-question-0.171.0.txt")).unwrap()
}

/// Parses the recorded Codex 0.171.0 question screen into a `CodexParsedPrompt`.
fn parse_recorded_screen(screen: &str) -> CodexParsedPrompt {
    let mut question = String::new();
    let mut options = Vec::new();
    let lines: Vec<&str> = screen.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("Question ") && idx + 1 < lines.len() {
            question = lines[idx + 1].trim().to_string();
        }
        let cleaned = trimmed.strip_prefix('›').map(str::trim).unwrap_or(trimmed);
        if let Some(rest) = cleaned.strip_prefix("1. ") {
            let label = rest.split("  ").next().unwrap_or(rest).trim().to_string();
            options.push(ParsedPromptOption {
                label,
                description: None,
            });
        } else if let Some(rest) = cleaned.strip_prefix("2. ") {
            let label = rest.split("  ").next().unwrap_or(rest).trim().to_string();
            options.push(ParsedPromptOption {
                label,
                description: None,
            });
        }
    }
    CodexParsedPrompt {
        id: "screen-card-1".to_string(),
        responder: "codex-question".to_string(),
        question,
        options,
        has_native_steps: false,
        served_ask: None,
    }
}

#[derive(Default)]
struct MockCodexServer {
    waiting: Vec<CodexAsk>,
    answered: Vec<CodexAsk>,
    waits_on_none: bool,
    received_answers: Vec<(String, CodexQuestionAnswers)>,
    disconnected: bool,
}

impl MockCodexServer {
    fn from_fixture() -> Self {
        let (key, params) = load_request_fixture();
        let ask = parse_codex_ask_request(key, &params).unwrap();
        Self {
            waiting: vec![ask],
            answered: Vec::new(),
            waits_on_none: false,
            received_answers: Vec::new(),
            disconnected: false,
        }
    }

    fn resolve_from_terminal(&mut self, key: &str) {
        if let Some(pos) = self.waiting.iter().position(|a| a.key == key) {
            let removed = self.waiting.remove(pos);
            self.answered.push(removed);
        }
        if self.waiting.is_empty() {
            self.waits_on_none = true;
        }
    }

    fn drop_connection(&mut self) {
        self.disconnected = true;
        self.waiting.clear();
        self.waits_on_none = false;
    }
}

impl CodexServedQuestionsBackend for MockCodexServer {
    fn served_questions(&self, _pane_id: &str) -> Vec<CodexAsk> {
        if self.disconnected {
            Vec::new()
        } else {
            self.waiting.clone()
        }
    }

    fn served_answered(&self, _pane_id: &str) -> Vec<CodexAsk> {
        self.answered.clone()
    }

    fn served_waits_on_none(&self, _pane_id: &str) -> bool {
        !self.disconnected && self.waits_on_none
    }

    fn answer_served_question(
        &mut self,
        _pane_id: &str,
        key: &str,
        answers: &CodexQuestionAnswers,
    ) -> bool {
        if self.disconnected {
            return false;
        }
        let Some(pos) = self.waiting.iter().position(|a| a.key == key) else {
            return false;
        };
        let removed = self.waiting.remove(pos);
        self.answered.push(removed);
        if self.waiting.is_empty() {
            self.waits_on_none = true;
        }
        self.received_answers
            .push((key.to_string(), answers.clone()));
        true
    }
}

#[test]
fn answers_a_question_its_codex_server_waits_on_as_data_with_no_key_and_only_once() {
    let screen = load_screen_fixture();
    let raw_card = parse_recorded_screen(&screen);
    assert_eq!(raw_card.question, "Which color do you choose?");
    let labels: Vec<&str> = raw_card.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, vec!["Red (Recommended)", "Blue"]);

    let mut server = MockCodexServer::from_fixture();
    let bound = with_served_ask("p_1", &raw_card, &server);
    assert_eq!(bound.served_ask.as_deref(), Some("0"));
    assert_ne!(bound.id, raw_card.id);
    assert_eq!(bound.id.len(), 12);

    let first = answer_served(
        "p_1",
        &bound,
        &CodexPromptAnswer {
            option_index: Some(1),
            ..CodexPromptAnswer::default()
        },
        &mut server,
    );
    assert_eq!(first, AnswerServedOutcome::Sent);

    // TUI has not redrawn yet: re-reading the same card sees the question is closed
    let again = with_served_ask("p_1", &raw_card, &server);
    assert_eq!(
        answer_served(
            "p_1",
            &again,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );
    assert_eq!(
        answer_served(
            "p_1",
            &again,
            &CodexPromptAnswer {
                custom_text: Some("green".to_string()),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );

    assert_eq!(server.received_answers.len(), 1);
    assert_eq!(server.received_answers[0].0, "0");
    assert_eq!(
        server.received_answers[0].1.get("color"),
        Some(&CodexAnswerValues {
            answers: vec!["Blue".to_string()]
        })
    );
}

#[test]
fn takes_no_key_for_a_question_the_terminal_answered_whatever_the_answer() {
    let raw_card = parse_recorded_screen(&load_screen_fixture());
    let mut server = MockCodexServer::from_fixture();
    server.resolve_from_terminal("0");

    let card = with_served_ask("p_1", &raw_card, &server);
    assert!(question_closed("p_1", &card, &server));
    assert_eq!(
        answer_served(
            "p_1",
            &card,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );
    assert_eq!(
        answer_served(
            "p_1",
            &card,
            &CodexPromptAnswer {
                custom_text: Some("green".to_string()),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );
    assert!(server.received_answers.is_empty());
}

#[test]
fn answers_a_card_only_for_the_request_it_was_read_for_not_another_asked_alike_since() {
    let raw_card = parse_recorded_screen(&load_screen_fixture());
    let mut server = MockCodexServer::from_fixture();
    let before = with_served_ask("p_1", &raw_card, &server);

    server.resolve_from_terminal("0");
    let (_, params) = load_request_fixture();
    let second_ask = parse_codex_ask_request("72", &params).unwrap();
    server.waiting.push(second_ask);
    server.waits_on_none = false;

    // Old card bound to request "0" must return Gone and NOT answer request "72"
    assert_eq!(
        answer_served(
            "p_1",
            &before,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );
    assert!(server.received_answers.is_empty());

    // Fresh card binds to request "72" and succeeds
    let fresh = with_served_ask("p_1", &raw_card, &server);
    assert_eq!(fresh.served_ask.as_deref(), Some("72"));
    assert_ne!(fresh.id, before.id);
    assert_eq!(
        answer_served(
            "p_1",
            &fresh,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Sent
    );
    assert_eq!(server.received_answers.len(), 1);
    assert_eq!(server.received_answers[0].0, "72");
}

#[test]
fn takes_no_key_for_a_question_ovis_answered_before_its_connection_to_the_server_was_lost() {
    let raw_card = parse_recorded_screen(&load_screen_fixture());
    let mut server = MockCodexServer::from_fixture();
    let bound = with_served_ask("p_1", &raw_card, &server);

    assert_eq!(
        answer_served(
            "p_1",
            &bound,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Sent
    );

    server.drop_connection();
    let reread = with_served_ask("p_1", &raw_card, &server);
    assert!(question_closed("p_1", &reread, &server));
    assert_eq!(
        answer_served(
            "p_1",
            &reread,
            &CodexPromptAnswer {
                option_index: Some(0),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::Gone
    );
}

#[test]
fn leaves_a_note_and_several_picks_to_the_tui() {
    let ask = CodexAsk {
        key: "0".to_string(),
        thread_id: "t".to_string(),
        turn_id: "u".to_string(),
        item_id: "i".to_string(),
        questions: vec![CodexQuestion {
            id: "color".to_string(),
            header: "Color".to_string(),
            question: "Which color do you choose?".to_string(),
            options: Some(vec![CodexQuestionOption {
                label: "Red".to_string(),
                description: String::new(),
            }]),
            is_other: true,
            is_secret: false,
        }],
    };

    let ok = served_answers(
        &ask,
        &CodexPromptAnswer {
            pane_id: Some("p".to_string()),
            prompt_id: Some("x".to_string()),
            option_index: Some(0),
            ..CodexPromptAnswer::default()
        },
    )
    .unwrap();
    assert_eq!(
        ok.get("color"),
        Some(&CodexAnswerValues {
            answers: vec!["Red".to_string()]
        })
    );

    assert!(
        served_answers(
            &ask,
            &CodexPromptAnswer {
                custom_text: Some("green".to_string()),
                ..CodexPromptAnswer::default()
            }
        )
        .is_none()
    );
    assert!(
        served_answers(
            &ask,
            &CodexPromptAnswer {
                option_index: Some(1),
                ..CodexPromptAnswer::default()
            }
        )
        .is_none()
    );
    assert!(
        served_answers(
            &ask,
            &CodexPromptAnswer {
                option_indices: Some(vec![0]),
                ..CodexPromptAnswer::default()
            }
        )
        .is_none()
    );
}

#[test]
fn delegates_custom_text_and_non_codex_question_cards_to_tui() {
    let raw_card = parse_recorded_screen(&load_screen_fixture());
    let mut server = MockCodexServer::from_fixture();
    let bound = with_served_ask("p_1", &raw_card, &server);

    // Custom text note delegates to TUI while question is still open
    assert_eq!(
        answer_served(
            "p_1",
            &bound,
            &CodexPromptAnswer {
                custom_text: Some("green".to_string()),
                ..CodexPromptAnswer::default()
            },
            &mut server,
        ),
        AnswerServedOutcome::DelegateToTui
    );

    // Non-codex-question responder is never closed or bound
    let mut other = raw_card.clone();
    other.responder = "other-dialog".to_string();
    assert!(!question_closed("p_1", &other, &server));
    assert_eq!(with_served_ask("p_1", &other, &server), other);

    // Multi-step nativeSteps card is never bound
    let mut multi = raw_card;
    multi.has_native_steps = true;
    assert_eq!(with_served_ask("p_1", &multi, &server), multi);
}
