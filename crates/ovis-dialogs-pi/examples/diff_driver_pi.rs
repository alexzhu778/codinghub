use std::collections::VecDeque;
use std::io::{self, BufRead, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use ovis_dialogs_pi::core_compat::shared::{OmoAsk, ParsedPrompt, PromptAnswer, PromptAnswerDraft};
use ovis_dialogs_pi::pi::{parse_pi_dialog, parse_pi_model, parse_pi_thinking};
use ovis_dialogs_pi::pi_ask::parse_pi_ask;
use ovis_dialogs_pi::pi_ask_navigate::{NavigateIo, navigate_pi_ask};
use ovis_dialogs_pi::pi_questionnaire::{
    PiQuestionnaire, is_pi_questionnaire_screen, parse_pi_questionnaire,
    pi_questionnaire_input_matches, pi_questionnaire_of,
};
use ovis_dialogs_pi::step_navigate::{draft_kept, native_step_target, navigate_native_steps};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ParsePiDialog {
        screen: String,
        #[serde(default)]
        moved: bool,
    },
    ParsePiModel {
        screen: String,
    },
    ParsePiThinking {
        screen: String,
    },
    ParsePiAsk {
        screen: String,
        #[serde(default)]
        expected: Option<OmoAsk>,
        #[serde(default)]
        probe_custom: Option<String>,
        #[serde(default)]
        probe_multi: Option<Vec<usize>>,
    },
    PiQuestionnaireOf {
        id: String,
        args: Value,
    },
    IsPiQuestionnaireScreen {
        screen: String,
    },
    ParsePiQuestionnaire {
        screen: String,
        #[serde(default)]
        source: Option<PiQuestionnaire>,
        #[serde(default)]
        probe_draft: Option<String>,
    },
    NativeStepTarget {
        prompt: ParsedPrompt,
        body: PromptAnswer,
    },
    DraftKept {
        prompt: ParsedPrompt,
        #[serde(default)]
        draft: Option<PromptAnswerDraft>,
    },
    NavigatePiAsk {
        initial: ParsedPrompt,
        target: isize,
        reads: Vec<Option<ParsedPrompt>>,
        active: bool,
    },
    NavigateNativeSteps {
        initial: ParsedPrompt,
        target: usize,
        reads: Vec<Option<ParsedPrompt>>,
        active: bool,
    },
}

#[derive(Serialize)]
struct CanonicalPrompt<'a> {
    id: &'a str,
    responder: &'a str,
    kind: ovis_dialogs_pi::core_compat::shared::PromptKind,
    title: &'a str,
    question: &'a str,
    body: Option<&'a str>,
    options: &'a [ovis_dialogs_pi::core_compat::shared::InteractivePromptOption],
    multi_select: bool,
    custom_option_index: Option<usize>,
    #[serde(rename = "selectedIndex")]
    selected_index: isize,
    #[serde(rename = "customMenuIndex")]
    custom_menu_index: Option<usize>,
    #[serde(rename = "checkedOptionIndices")]
    checked_option_indices: &'a [usize],
    #[serde(rename = "rejectWithEscapeIndex")]
    reject_with_escape_index: Option<isize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    steps: Option<&'a [ovis_dialogs_pi::core_compat::shared::InteractivePromptStep]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answers: Option<&'a [ovis_dialogs_pi::core_compat::shared::InteractivePromptAnswer]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    can_step_back: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    can_step_next: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_option_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_option_indices: Option<&'a [usize]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_custom_text: Option<&'a str>,
    #[serde(rename = "piAskForm", skip_serializing_if = "Option::is_none")]
    pi_ask_form: Option<&'a ovis_dialogs_pi::core_compat::shared::TabIdentity>,
    #[serde(rename = "piAskTyping", skip_serializing_if = "Option::is_none")]
    pi_ask_typing: Option<bool>,
    #[serde(rename = "piAskDraft", skip_serializing_if = "Option::is_none")]
    pi_ask_draft: Option<&'a str>,
    #[serde(
        rename = "piQuestionnaireInput",
        skip_serializing_if = "Option::is_none"
    )]
    pi_questionnaire_input: Option<&'a str>,
    #[serde(rename = "approvalCommand", skip_serializing_if = "Option::is_none")]
    approval_command: Option<&'a Option<String>>,
    #[serde(rename = "optionSteps", skip_serializing_if = "Option::is_none")]
    option_steps: Option<&'a [Vec<ovis_dialogs_pi::core_compat::shared::AnswerStep>]>,
}

fn canonicalize(p: &ParsedPrompt) -> Value {
    let c = CanonicalPrompt {
        id: &p.prompt.id,
        responder: &p.responder,
        kind: p.prompt.kind,
        title: &p.prompt.title,
        question: &p.prompt.question,
        body: p.prompt.body.as_deref(),
        options: &p.prompt.options,
        multi_select: p.prompt.multi_select,
        custom_option_index: p.prompt.custom_option_index,
        selected_index: p.selected_index,
        custom_menu_index: p.custom_menu_index,
        checked_option_indices: &p.checked_option_indices,
        reject_with_escape_index: p.reject_with_escape_index,
        steps: p.prompt.steps.as_deref(),
        answers: p.prompt.answers.as_deref(),
        can_step_back: p.prompt.can_step_back,
        can_step_next: p.prompt.can_step_next,
        default_option_index: p.prompt.default_option_index,
        default_option_indices: p.prompt.default_option_indices.as_deref(),
        default_custom_text: p.prompt.default_custom_text.as_deref(),
        pi_ask_form: p.pi_ask_form.as_ref(),
        pi_ask_typing: p.pi_ask_typing,
        pi_ask_draft: p.pi_ask_draft.as_deref(),
        pi_questionnaire_input: p.pi_questionnaire_input.as_deref(),
        approval_command: p.approval_command.as_ref(),
        option_steps: p.option_steps.as_deref(),
    };
    serde_json::to_value(c).unwrap_or(Value::Null)
}

struct ScriptedIo {
    reads: VecDeque<Option<ParsedPrompt>>,
    sent_keys: Vec<String>,
    active: bool,
    now: u64,
    deadline: u64,
}

impl NavigateIo for ScriptedIo {
    fn read(&mut self) -> Option<ParsedPrompt> {
        self.reads.pop_front().flatten()
    }

    fn send(&mut self, key_name: &str, _from: &dyn Fn(&ParsedPrompt, bool) -> bool) {
        self.sent_keys.push(key_name.to_string());
    }

    fn active(&self) -> bool {
        self.active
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

fn handle(req: Request) -> Value {
    match req {
        Request::ParsePiDialog { screen, moved } => match parse_pi_dialog(&screen, moved) {
            Some(p) => canonicalize(&p),
            None => Value::Null,
        },
        Request::ParsePiModel { screen } => match parse_pi_model(&screen) {
            Some(p) => canonicalize(&p),
            None => Value::Null,
        },
        Request::ParsePiThinking { screen } => match parse_pi_thinking(&screen) {
            Some(p) => canonicalize(&p),
            None => Value::Null,
        },
        Request::ParsePiAsk {
            screen,
            expected,
            probe_custom,
            probe_multi,
        } => match parse_pi_ask(&screen, expected.as_ref()) {
            Some(p) => {
                let custom_out = probe_custom
                    .as_deref()
                    .and_then(|txt| p.custom_steps.as_ref().map(|f| f(txt, None)));
                let multi_out = probe_multi
                    .as_deref()
                    .and_then(|choices| p.multi_steps.as_ref().map(|f| f(choices)));
                json!({
                    "parsed": canonicalize(&p),
                    "customSteps": custom_out,
                    "multiSteps": multi_out,
                })
            }
            None => json!({ "parsed": null, "customSteps": null, "multiSteps": null }),
        },
        Request::PiQuestionnaireOf { id, args } => match pi_questionnaire_of(&id, &args) {
            Some(q) => serde_json::to_value(q).unwrap_or(Value::Null),
            None => Value::Null,
        },
        Request::IsPiQuestionnaireScreen { screen } => json!(is_pi_questionnaire_screen(&screen)),
        Request::ParsePiQuestionnaire {
            screen,
            source,
            probe_draft,
        } => match parse_pi_questionnaire(&screen, source.as_ref()) {
            Some(p) => {
                let draft_match = probe_draft
                    .as_deref()
                    .map(|d| pi_questionnaire_input_matches(&p, d));
                json!({
                    "parsed": canonicalize(&p),
                    "draftMatch": draft_match,
                })
            }
            None => json!({ "parsed": null, "draftMatch": null }),
        },
        Request::NativeStepTarget { prompt, body } => match native_step_target(&prompt, &body) {
            Ok(idx) => json!({ "ok": idx }),
            Err(msg) => json!({ "err": msg }),
        },
        Request::DraftKept { prompt, draft } => json!(draft_kept(&prompt, draft.as_ref())),
        Request::NavigatePiAsk {
            initial,
            target,
            reads,
            active,
        } => {
            let mut io = ScriptedIo {
                reads: reads.into(),
                sent_keys: Vec::new(),
                active,
                now: 0,
                deadline: 5000,
            };
            let res = navigate_pi_ask(&initial, target, &mut io);
            json!({
                "resultId": res.map(|p| p.prompt.id),
                "sentKeys": io.sent_keys,
            })
        }
        Request::NavigateNativeSteps {
            initial,
            target,
            reads,
            active,
        } => {
            let mut io = ScriptedIo {
                reads: reads.into(),
                sent_keys: Vec::new(),
                active,
                now: 0,
                deadline: 5000,
            };
            let res = navigate_native_steps(&initial, target, &mut io);
            json!({
                "resultId": res.map(|p| p.prompt.id),
                "sentKeys": io.sent_keys,
            })
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(err) => json!({ "error": err.to_string() }),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
