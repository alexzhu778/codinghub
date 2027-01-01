use ovis_acp_protocol::{AcpApproval, AcpOption, AcpToolCall, AnswerOutcome};
use ovis_acp_tasks::{
    CurrentQuestion, QuestionChoice, QuestionField, QuestionInput, QuestionRespondResult,
};
use ovis_approvals_hub::{
    acp_card, acp_card_id, acp_card_kinds, acp_prompt, answer_acp_prompt, AcpClient,
};
use ovis_dialogs_core::shared::{PromptAnswer, PromptKind};
use serde_json::{json, Value};

fn make_approval(tool_call: AcpToolCall, raw: &str) -> AcpApproval {
    AcpApproval {
        keeper_id: "agent-7".into(),
        seq: 9.0,
        raw: raw.into(),
        session_id: Some("s".into()),
        tool_call,
        options: vec![
            AcpOption {
                option_id: "a".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            },
            AcpOption {
                option_id: "r".into(),
                name: "Reject".into(),
                kind: "reject_once".into(),
            },
        ],
    }
}

struct MockAcpClient {
    pending: Vec<AcpApproval>,
    status: String,
    question: Option<CurrentQuestion>,
    answered: Vec<(String, String)>,
    question_answers: Vec<(String, QuestionInput)>,
    win_answer: bool,
}

impl MockAcpClient {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            status: "blocked".into(),
            question: None,
            answered: Vec::new(),
            question_answers: Vec::new(),
            win_answer: true,
        }
    }
}

impl AcpClient for MockAcpClient {
    fn pending(&self) -> Vec<AcpApproval> {
        self.pending.clone()
    }

    fn status(&self) -> &str {
        &self.status
    }

    fn current_question(&self) -> Option<&CurrentQuestion> {
        self.question.as_ref()
    }

    fn respond_question(
        &mut self,
        prompt_id: &str,
        _parent_mode: Option<&str>,
        input: &QuestionInput,
    ) -> QuestionRespondResult {
        self.question_answers
            .push((prompt_id.to_owned(), input.clone()));
        QuestionRespondResult::Answered
    }

    fn answer_approval(&mut self, keeper_id: &str, option_id: &str) -> AnswerOutcome {
        self.answered
            .push((keeper_id.to_owned(), option_id.to_owned()));
        if self.win_answer {
            self.pending.retain(|p| p.keeper_id != keeper_id);
            AnswerOutcome::Won
        } else {
            AnswerOutcome::Lost
        }
    }
}

#[test]
fn acp_card_title_command_options_and_id() {
    let approval = make_approval(
        AcpToolCall {
            title: Some("Run tests".into()),
            kind: Some("execute".into()),
            raw_input: json!({"command": "bun test"}),
            content: Value::Null,
        },
        r#"{"id":"agent-7"}"#,
    );
    let card = acp_card("claude", &approval);
    assert_eq!(card.agent, "claude");
    assert_eq!(card.kind, PromptKind::Approval);
    assert_eq!(card.title, "Run tests");
    assert_eq!(card.body.as_deref(), Some("bun test"));
    assert!(!card.multi_select);
    assert_eq!(card.custom_option_index, None);
    let labels: Vec<&str> = card.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, vec!["Allow once", "Reject"]);
    assert!(card.id.starts_with("acp.agent-7."));
    assert_eq!(card.id.len(), "acp.agent-7.".len() + 16);
    assert!(card.own_text.as_ref().unwrap().title.is_none());

    let other = make_approval(
        AcpToolCall {
            title: Some("Run tests".into()),
            kind: None,
            raw_input: Value::Null,
            content: Value::Null,
        },
        r#"{"id":"agent-7","x":1}"#,
    );
    assert_ne!(acp_card_id(&other), card.id);
    assert_eq!(
        acp_card_kinds(&approval),
        vec![Some("allow_once"), Some("reject_once")]
    );
}

#[test]
fn acp_card_shell_argument_boundaries_including_empty() {
    let approval = make_approval(
        AcpToolCall {
            title: None,
            kind: None,
            raw_input: json!({"command": ["echo", "my dir", "", "x"]}),
            content: Value::Null,
        },
        "{}",
    );
    let card = acp_card("fake", &approval);
    assert_eq!(card.body.as_deref(), Some("echo 'my dir' '' x"));
}

#[test]
fn acp_card_default_title_input_and_content_blocks() {
    let approval = make_approval(
        AcpToolCall {
            title: None,
            kind: None,
            raw_input: json!({"path": "a.txt"}),
            content: json!([
                {"type": "content", "content": {"type": "text", "text": "Write a.txt"}},
                {"type": "diff", "path": "a.txt", "oldText": "", "newText": "hello"}
            ]),
        },
        "{}",
    );
    let card = acp_card("gemini", &approval);
    assert_eq!(card.title, "Permission request");
    assert_eq!(
        card.own_text.as_ref().unwrap().title.as_ref().unwrap().key,
        "Permission request"
    );
    assert_eq!(
        card.body.as_deref(),
        Some("{\n  \"path\": \"a.txt\"\n}\n\nWrite a.txt\n\na.txt\nhello")
    );
    let labels: Vec<&str> = card.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, vec!["Allow once", "Reject"]);
}

#[test]
fn acp_card_unshowable_title_or_body_offers_only_rejection() {
    let bad_title = make_approval(
        AcpToolCall {
            title: Some("Delete \u{202e}file".into()),
            kind: None,
            raw_input: Value::Null,
            content: Value::Null,
        },
        "{}",
    );
    let card = acp_card("fake", &bad_title);
    assert!(card.own_text.as_ref().unwrap().title.is_some());
    assert!(card.own_text.as_ref().unwrap().body.is_some());
    assert_eq!(
        card.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Reject"]
    );
    assert_eq!(acp_card_kinds(&bad_title), vec![Some("reject_once")]);

    for command in ["echo x\u{202e}".to_owned(), "x".repeat(12_001)] {
        let approval = make_approval(
            AcpToolCall {
                title: Some("Run".into()),
                kind: None,
                raw_input: json!({"command": command}),
                content: Value::Null,
            },
            "{}",
        );
        let card = acp_card("claude", &approval);
        assert!(card.body.as_deref().unwrap().contains("F4"));
        assert_eq!(
            card.options
                .iter()
                .map(|o| o.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Reject"]
        );
    }
}

#[test]
fn acp_prompt_and_answer_approval_routes_visible_reject_option() {
    let mut client = MockAcpClient::new();
    assert!(acp_prompt("fake", &client).is_none());

    // Oversized rawInput hides Allow once -> visible index 0 is Reject ("r")
    let approval = make_approval(
        AcpToolCall {
            title: Some("Run".into()),
            kind: None,
            raw_input: Value::String("x".repeat(12_001)),
            content: Value::Null,
        },
        r#"{"seq":9}"#,
    );
    client.pending.push(approval);

    let card = acp_prompt("fake", &client).expect("card");
    assert_eq!(
        card.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Reject"]
    );

    // Wrong prompt_id -> Changed
    let wrong_id = PromptAnswer {
        pane_id: "t7".into(),
        prompt_id: format!("{}x", card.id),
        option_index: Some(0),
        ..PromptAnswer::default()
    };
    assert_eq!(
        answer_acp_prompt(&mut client, &wrong_id),
        QuestionRespondResult::Changed
    );

    // Out-of-bounds index -> Invalid
    let bad_idx = PromptAnswer {
        pane_id: "t7".into(),
        prompt_id: card.id.clone(),
        option_index: Some(1),
        ..PromptAnswer::default()
    };
    assert_eq!(
        answer_acp_prompt(&mut client, &bad_idx),
        QuestionRespondResult::Invalid
    );

    // Index 0 routes to "r" (Reject), not "a" (Allow once)
    let ok = PromptAnswer {
        pane_id: "t7".into(),
        prompt_id: card.id.clone(),
        option_index: Some(0),
        ..PromptAnswer::default()
    };
    assert_eq!(
        answer_acp_prompt(&mut client, &ok),
        QuestionRespondResult::Answered
    );
    assert_eq!(client.answered, vec![("agent-7".into(), "r".into())]);
    // Second answer after settlement -> Changed
    assert_eq!(
        answer_acp_prompt(&mut client, &ok),
        QuestionRespondResult::Changed
    );
}

#[test]
fn acp_prompt_and_answer_question_cards() {
    let mut client = MockAcpClient::new();
    client.question = Some(CurrentQuestion {
        id: "question.q1.0".into(),
        parent: false,
        message: Some("Choose".into()),
        field: Some(QuestionField {
            key: "q1".into(),
            prompt: "Color".into(),
            choices: vec![
                QuestionChoice {
                    value: "1".into(),
                    label: "Red".into(),
                    description: None,
                },
                QuestionChoice {
                    value: "2".into(),
                    label: "Blue".into(),
                    description: None,
                },
            ],
            multiple: true,
            optional: false,
            custom: Some("q1_other".into()),
        }),
    });

    let card = acp_prompt("agy", &client).expect("question card");
    assert_eq!(card.kind, PromptKind::Question);
    assert_eq!(card.question, "Color");
    assert!(card.multi_select);
    assert_eq!(card.checks_with_text, Some(true));
    assert_eq!(card.custom_option_index, Some(2));
    assert_eq!(
        card.options
            .iter()
            .map(|o| o.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Red", "Blue", "Type your answer"]
    );

    let ans = PromptAnswer {
        pane_id: "t7".into(),
        prompt_id: card.id.clone(),
        option_indices: Some(vec![0, 1]),
        custom_text: Some("green".into()),
        ..PromptAnswer::default()
    };
    assert_eq!(
        answer_acp_prompt(&mut client, &ans),
        QuestionRespondResult::Answered
    );
    assert_eq!(
        client.question_answers,
        vec![(
            "question.q1.0".into(),
            QuestionInput {
                indices: vec![0, 1],
                text: Some("green".into()),
            }
        )]
    );

    // Parent question is hidden from pane card
    client.question.as_mut().unwrap().parent = true;
    assert!(acp_prompt("agy", &client).is_none());
}
