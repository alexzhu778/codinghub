use std::collections::VecDeque;

use ovis_dialogs_pi::core_compat::shared::{
    CardWords, HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption, PromptDraftStep,
    PromptInternal, PromptKind, TabIdentity, finish_prompt,
};
use ovis_dialogs_pi::pi_ask_navigate::{
    NavigateIo, SAME_QUESTION_SETTLE_MS, navigate_pi_ask, navigate_pi_ask_with_tabs,
};

fn make_tab_prompt(
    identity: &str,
    index: usize,
    question: &str,
    can_nav: &[bool],
    claude: bool,
) -> ParsedPrompt {
    let steps: Vec<PromptDraftStep> = can_nav
        .iter()
        .enumerate()
        .map(|(i, &nav)| PromptDraftStep {
            label: CardWords::Plain(format!("Q{}", i + 1)),
            answered: false,
            current: i == index,
            can_navigate: Some(nav),
        })
        .collect();
    let tab = TabIdentity {
        identity: identity.to_string(),
        index,
    };
    finish_prompt(
        "pi",
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(format!("Q{}", index + 1)),
            question: CardWords::Plain(question.to_string()),
            body: None,
            options: vec![PromptDraftOption {
                action: None,
                label: CardWords::Plain("Yes".to_string()),
                description: None,
                recommended: None,
            }],
            multi_select: false,
            custom_option_index: None,
            steps: Some(steps),
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: "pi-ask-question".to_string(),
            pi_ask_form: if claude { None } else { Some(tab.clone()) },
            claude_tabs: if claude { Some(tab) } else { None },
            ..PromptInternal::default()
        },
        HashedOverrides::default(),
    )
}

struct MockIo {
    reads: VecDeque<Option<ParsedPrompt>>,
    sent_keys: Vec<String>,
    from_checks: Vec<bool>,
    is_active: bool,
    now: u64,
    deadline: u64,
    sleep_total: u64,
}

impl MockIo {
    fn new(reads: Vec<Option<ParsedPrompt>>, deadline: u64) -> Self {
        Self {
            reads: reads.into(),
            sent_keys: Vec::new(),
            from_checks: Vec::new(),
            is_active: true,
            now: 0,
            deadline,
            sleep_total: 0,
        }
    }
}

impl NavigateIo for MockIo {
    fn read(&mut self) -> Option<ParsedPrompt> {
        self.reads.pop_front().flatten()
    }

    fn send(&mut self, key_name: &str, from: &dyn Fn(&ParsedPrompt, bool) -> bool) {
        self.sent_keys.push(key_name.to_string());
        if let Some(Some(peek)) = self.reads.front() {
            self.from_checks.push(from(peek, self.is_active));
        }
    }

    fn active(&self) -> bool {
        self.is_active
    }

    fn now_ms(&self) -> u64 {
        self.now
    }

    fn deadline_ms(&self) -> u64 {
        self.deadline
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now += ms;
        self.sleep_total += ms;
    }
}

#[test]
fn pi_ask_navigate_rejects_invalid_same_and_non_navigable_targets() {
    let p0 = make_tab_prompt("form-1", 0, "First?", &[true, true, false], false);
    let mut io = MockIo::new(vec![], 1000);
    assert!(navigate_pi_ask(&p0, -1, &mut io).is_none());
    assert!(navigate_pi_ask(&p0, 0, &mut io).is_none());
    assert!(navigate_pi_ask(&p0, 2, &mut io).is_none());
    assert!(navigate_pi_ask(&p0, 5, &mut io).is_none());
    assert!(io.sent_keys.is_empty());
}

#[test]
fn pi_ask_navigate_multi_hop_forward_and_backward() {
    let p0 = make_tab_prompt("form-1", 0, "Q0?", &[true, true, true], false);
    let p1 = make_tab_prompt("form-1", 1, "Q1?", &[true, true, true], false);
    let p2 = make_tab_prompt("form-1", 2, "Q2?", &[true, true, true], false);

    let mut io = MockIo::new(
        vec![
            Some(p0.clone()),
            Some(p1.clone()),
            Some(p1.clone()),
            Some(p2.clone()),
        ],
        1000,
    );
    let res = navigate_pi_ask(&p0, 2, &mut io).expect("navigated 0 -> 2");
    assert_eq!(res.pi_ask_form.as_ref().map(|t| t.index), Some(2));
    assert_eq!(io.sent_keys, vec!["right", "right"]);

    let mut io_back = MockIo::new(vec![Some(p2.clone()), Some(p1.clone())], 1000);
    let res_back = navigate_pi_ask(&p2, 1, &mut io_back).expect("navigated 2 -> 1");
    assert_eq!(res_back.pi_ask_form.as_ref().map(|t| t.index), Some(1));
    assert_eq!(io_back.sent_keys, vec!["left"]);
}

#[test]
fn pi_ask_navigate_waits_for_same_question_settle_ms() {
    let p0 = make_tab_prompt("form-1", 0, "Same question?", &[true, true], false);
    let p1 = make_tab_prompt("form-1", 1, "Same question?", &[true, true], false);

    // 4 reads at 0ms, 50ms, 100ms, 150ms -> settles on 4th read (>= 150ms)
    let mut io = MockIo::new(
        vec![
            Some(p0.clone()),
            Some(p1.clone()),
            Some(p1.clone()),
            Some(p1.clone()),
            Some(p1.clone()),
        ],
        1000,
    );
    let res = navigate_pi_ask(&p0, 1, &mut io).expect("settled on identical question");
    assert_eq!(res.pi_ask_form.as_ref().map(|t| t.index), Some(1));
    assert_eq!(io.sleep_total, SAME_QUESTION_SETTLE_MS);
}

#[test]
fn pi_ask_navigate_claude_mid_redraw_retries_while_pi_fails_closed() {
    let pi0 = make_tab_prompt("form-1", 0, "Q0?", &[true, true], false);
    let mut no_tabs = pi0.clone();
    no_tabs.pi_ask_form = None;
    let mut pi_io = MockIo::new(vec![Some(pi0.clone()), Some(no_tabs.clone())], 1000);
    assert!(navigate_pi_ask(&pi0, 1, &mut pi_io).is_none());

    let cl0 = make_tab_prompt("form-c", 0, "Q0?", &[true, true], true);
    let cl1 = make_tab_prompt("form-c", 1, "Q1?", &[true, true], true);
    let mut cl_mid = cl0.clone();
    cl_mid.claude_tabs = None;

    let mut cl_io = MockIo::new(
        vec![
            Some(cl_mid.clone()),
            Some(cl0.clone()),
            Some(cl_mid),
            Some(cl1.clone()),
        ],
        1000,
    );
    let res = navigate_pi_ask_with_tabs(&cl0, 1, &mut cl_io, |p| p.claude_tabs.as_ref())
        .expect("claude tolerated mid-redraw missing tabs");
    assert_eq!(res.claude_tabs.as_ref().map(|t| t.index), Some(1));
    assert_eq!(cl_io.sleep_total, 100);
}

#[test]
fn pi_ask_navigate_aborts_on_identity_change_inactive_or_deadline() {
    let p0 = make_tab_prompt("form-1", 0, "Q0?", &[true, true], false);
    let wrong_id = make_tab_prompt("form-2", 1, "Q1?", &[true, true], false);
    let mut io = MockIo::new(vec![Some(p0.clone()), Some(wrong_id)], 1000);
    assert!(navigate_pi_ask(&p0, 1, &mut io).is_none());

    let mut io_inactive = MockIo::new(vec![Some(p0.clone())], 1000);
    io_inactive.is_active = false;
    assert!(navigate_pi_ask(&p0, 1, &mut io_inactive).is_none());

    let mut io_expired = MockIo::new(vec![Some(p0.clone()), Some(p0.clone())], 0);
    assert!(navigate_pi_ask(&p0, 1, &mut io_expired).is_none());
}
