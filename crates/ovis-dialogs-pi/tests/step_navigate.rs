use std::collections::VecDeque;

use ovis_dialogs_pi::core_compat::shared::{
    CardWords, HashedOverrides, ParsedPrompt, PromptAnswer, PromptAnswerDraft, PromptDraft,
    PromptDraftOption, PromptDraftStep, PromptInternal, PromptKind, finish_prompt,
};
use ovis_dialogs_pi::pi_ask_navigate::NavigateIo;
use ovis_dialogs_pi::step_navigate::{
    NativeSteps, draft_kept, native_step_target, navigate_native_steps,
};

fn make_native_prompt(
    agent: &str,
    identity: &str,
    index: usize,
    count: usize,
    labels: &[&str],
    omp_call: Option<&str>,
) -> ParsedPrompt {
    let steps: Vec<PromptDraftStep> = labels
        .iter()
        .enumerate()
        .map(|(i, &lbl)| PromptDraftStep {
            label: CardWords::Plain(lbl.to_string()),
            answered: false,
            current: i == index,
            can_navigate: Some(true),
        })
        .collect();
    finish_prompt(
        agent,
        PromptDraft {
            kind: PromptKind::Question,
            title: CardWords::Plain(labels.get(index).copied().unwrap_or("").to_string()),
            question: CardWords::Plain(format!("Question {index}?")),
            body: None,
            options: vec![
                PromptDraftOption {
                    action: None,
                    label: CardWords::Plain("A".to_string()),
                    description: None,
                    recommended: None,
                },
                PromptDraftOption {
                    action: None,
                    label: CardWords::Plain("B".to_string()),
                    description: None,
                    recommended: None,
                },
            ],
            multi_select: false,
            custom_option_index: None,
            steps: Some(steps),
            can_step_back: Some(index > 0),
            can_step_next: Some(index + 1 < count),
            ..PromptDraft::default()
        },
        PromptInternal {
            responder: "native-form".to_string(),
            native_steps: Some(NativeSteps {
                identity: identity.to_string(),
                index,
                count,
                next: "tab".to_string(),
                previous: "shift+tab".to_string(),
            }),
            omp_call: omp_call.map(str::to_string),
            ..PromptInternal::default()
        },
        HashedOverrides::default(),
    )
}

fn empty_answer() -> PromptAnswer {
    PromptAnswer {
        pane_id: "p".to_string(),
        prompt_id: "id".to_string(),
        option_index: None,
        option_indices: None,
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

struct MockIo {
    reads: VecDeque<Option<ParsedPrompt>>,
    sent_keys: Vec<String>,
    is_active: bool,
    now: u64,
    deadline: u64,
}

impl MockIo {
    fn new(reads: Vec<Option<ParsedPrompt>>, deadline: u64) -> Self {
        Self {
            reads: reads.into(),
            sent_keys: Vec::new(),
            is_active: true,
            now: 0,
            deadline,
        }
    }
}

impl NavigateIo for MockIo {
    fn read(&mut self) -> Option<ParsedPrompt> {
        self.reads.pop_front().flatten()
    }

    fn send(&mut self, key_name: &str, _from: &dyn Fn(&ParsedPrompt, bool) -> bool) {
        self.sent_keys.push(key_name.to_string());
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
    }
}

#[test]
fn native_step_target_handles_back_next_index_and_errors() {
    let p1 = make_native_prompt("omo", "f1", 1, 3, &["S0", "S1", "S2"], None);

    let mut back = empty_answer();
    back.step_back = Some(true);
    assert_eq!(native_step_target(&p1, &back), Ok(0));

    let mut next = empty_answer();
    next.step_next = Some(true);
    assert_eq!(native_step_target(&p1, &next), Ok(2));

    let mut jump = empty_answer();
    jump.step_index = Some(2);
    assert_eq!(native_step_target(&p1, &jump), Ok(2));

    // Same index or out of range fails
    jump.step_index = Some(1);
    assert_eq!(
        native_step_target(&p1, &jump),
        Err("Invalid question to navigate to.".to_string())
    );
    jump.step_index = Some(3);
    assert_eq!(
        native_step_target(&p1, &jump),
        Err("Invalid question to navigate to.".to_string())
    );

    // Multiple actions or mixed with option_index fails
    let mut mixed = empty_answer();
    mixed.step_back = Some(true);
    mixed.option_index = Some(0);
    assert_eq!(
        native_step_target(&p1, &mixed),
        Err("Exactly one supported navigation action is required.".to_string())
    );

    // At index 0 cannot step back; at last index cannot step next
    let p0 = make_native_prompt("omo", "f1", 0, 2, &["S0", "S1"], None);
    assert_eq!(
        native_step_target(&p0, &back),
        Err("Cannot step back from here.".to_string())
    );
    let p_last = make_native_prompt("omo", "f1", 1, 2, &["S0", "S1"], None);
    assert_eq!(
        native_step_target(&p_last, &next),
        Err("Cannot go on from here.".to_string())
    );
}

#[test]
fn draft_kept_verifies_single_multi_and_custom_defaults() {
    let mut single = make_native_prompt("omo", "f1", 0, 2, &["S0", "S1"], None);
    single.prompt.default_option_index = Some(1);
    single.prompt.default_custom_text = Some("note".to_string());

    assert!(draft_kept(&single, None));
    assert!(draft_kept(
        &single,
        Some(&PromptAnswerDraft {
            option_indices: vec![1],
            custom_text: "note".to_string(),
        })
    ));
    assert!(!draft_kept(
        &single,
        Some(&PromptAnswerDraft {
            option_indices: vec![0],
            custom_text: "note".to_string(),
        })
    ));
    assert!(!draft_kept(
        &single,
        Some(&PromptAnswerDraft {
            option_indices: vec![1],
            custom_text: "changed".to_string(),
        })
    ));

    let mut multi = make_native_prompt("omo", "f1", 0, 2, &["S0", "S1"], None);
    multi.prompt.multi_select = true;
    multi.prompt.default_option_indices = Some(vec![0, 2]);
    // Unsorted draft indices still match sorted default_option_indices
    assert!(draft_kept(
        &multi,
        Some(&PromptAnswerDraft {
            option_indices: vec![2, 0],
            custom_text: String::new(),
        })
    ));
    assert!(!draft_kept(
        &multi,
        Some(&PromptAnswerDraft {
            option_indices: vec![0],
            custom_text: String::new(),
        })
    ));
}

#[test]
fn navigate_native_steps_moves_forward_and_backward() {
    let p0 = make_native_prompt("omo", "f1", 0, 3, &["S0", "S1", "S2"], None);
    let p1 = make_native_prompt("omo", "f1", 1, 3, &["S0", "S1", "S2"], None);
    let p2 = make_native_prompt("omo", "f1", 2, 3, &["S0", "S1", "S2"], None);

    let mut io = MockIo::new(
        vec![
            Some(p0.clone()),
            Some(p0.clone()), // transient before move
            Some(p1.clone()),
            Some(p1.clone()),
            Some(p2.clone()),
        ],
        1000,
    );
    let res = navigate_native_steps(&p0, 2, &mut io).expect("moved 0 -> 2");
    assert_eq!(res.native_steps.as_ref().map(|s| s.index), Some(2));
    assert_eq!(io.sent_keys, vec!["tab", "tab"]);

    let mut io_back = MockIo::new(vec![Some(p2.clone()), Some(p1.clone())], 1000);
    let res_back = navigate_native_steps(&p2, 1, &mut io_back).expect("moved 2 -> 1");
    assert_eq!(res_back.native_steps.as_ref().map(|s| s.index), Some(1));
    assert_eq!(io_back.sent_keys, vec!["shift+tab"]);
}

#[test]
fn navigate_native_steps_aborts_on_omp_call_or_label_change() {
    let p0 = make_native_prompt("omp", "f1", 0, 2, &["S0", "S1"], Some("call-1"));
    let mut changed_call = make_native_prompt("omp", "f1", 0, 2, &["S0", "S1"], Some("call-2"));
    changed_call.native_steps = None;

    let mut io = MockIo::new(vec![Some(p0.clone()), Some(changed_call)], 1000);
    assert!(navigate_native_steps(&p0, 1, &mut io).is_none());

    let mut changed_labels =
        make_native_prompt("omp", "f1", 0, 2, &["Other0", "Other1"], Some("call-1"));
    changed_labels.native_steps = None;
    let mut io2 = MockIo::new(vec![Some(p0.clone()), Some(changed_labels)], 1000);
    assert!(navigate_native_steps(&p0, 1, &mut io2).is_none());
}

#[test]
fn navigate_native_steps_aborts_on_identity_drift_inactive_or_deadline() {
    let p0 = make_native_prompt("omo", "f1", 0, 2, &["S0", "S1"], None);
    let drifted = make_native_prompt("omo", "f-other", 1, 2, &["S0", "S1"], None);
    let mut io = MockIo::new(vec![Some(p0.clone()), Some(drifted)], 1000);
    assert!(navigate_native_steps(&p0, 1, &mut io).is_none());

    let mut io_dead = MockIo::new(vec![Some(p0.clone()), None, None], 100);
    assert!(navigate_native_steps(&p0, 1, &mut io_dead).is_none());

    let mut io_inactive = MockIo::new(vec![Some(p0.clone())], 1000);
    io_inactive.is_active = false;
    assert!(navigate_native_steps(&p0, 1, &mut io_inactive).is_none());
}
