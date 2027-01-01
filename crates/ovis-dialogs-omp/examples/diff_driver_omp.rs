#![forbid(unsafe_code)]

use std::io::{self, BufRead, Write};

use ovis_dialogs_omp::core_compat::shared::{
    AnswerStep, InteractivePrompt, NativeSteps, ParsedPrompt, PromptKind, ReaderContext,
};
use ovis_dialogs_omp::omp::{
    TypedEditorAnswer, omp_approval_panel_shown, omp_composer_prompt_row,
    omp_custom_editor_matches, readers,
};
use ovis_dialogs_omp::omp_input::{parse_gjc_suggestion, parse_omp_suggestion};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ParseReaders {
        screen: String,
    },
    OmpApprovalPanelShown {
        screen: String,
    },
    OmpComposerPromptRow {
        lines: Vec<String>,
        raw: Vec<String>,
    },
    OmpCustomEditorMatches {
        screen: String,
        question: String,
        text: String,
    },
    ParseGjcSuggestion {
        ansi: String,
    },
    ParseOmpSuggestion {
        ansi: String,
    },
}

#[derive(Serialize)]
struct ReaderEntry {
    id: String,
    result: Option<NormalizedParsed>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NormalizedParsed {
    prompt: InteractivePrompt,
    responder: String,
    menu_labels: Vec<String>,
    selected_index: isize,
    checked_option_indices: Vec<usize>,
    custom_menu_index: Option<usize>,
    reject_with_escape_index: Option<isize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    option_steps: Option<Vec<Vec<AnswerStep>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    omp_question_cut: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_command: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval_held_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_steps: Option<NativeSteps>,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_steps_sample: Option<Vec<AnswerStep>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    multi_steps_sample: Option<Vec<AnswerStep>>,
}

fn normalize_parsed(parsed: &ParsedPrompt) -> NormalizedParsed {
    let custom_steps_sample = parsed
        .custom_steps
        .as_ref()
        .map(|f| f("custom sample", None));
    let multi_steps_sample = parsed.multi_steps.as_ref().map(|f| {
        let len = parsed.prompt.options.len();
        if len >= 2 {
            f(&[0, len - 1])
        } else if len == 1 {
            f(&[0])
        } else {
            f(&[])
        }
    });
    NormalizedParsed {
        prompt: parsed.public_prompt(),
        responder: parsed.responder.clone(),
        menu_labels: parsed.menu_labels.clone(),
        selected_index: parsed.selected_index,
        checked_option_indices: parsed.checked_option_indices.clone(),
        custom_menu_index: parsed.custom_menu_index,
        reject_with_escape_index: parsed.reject_with_escape_index,
        option_steps: parsed.option_steps.clone(),
        omp_question_cut: parsed.omp_question_cut,
        approval_command: parsed.approval_command.clone(),
        approval_held_only: parsed.approval_held_only,
        native_steps: parsed.native_steps.clone(),
        custom_steps_sample,
        multi_steps_sample,
    }
}

fn dummy_prompt_with_question(question: String) -> InteractivePrompt {
    InteractivePrompt {
        id: String::new(),
        agent: "omp".to_string(),
        kind: PromptKind::Question,
        title: String::new(),
        question,
        body: None,
        options: Vec::new(),
        multi_select: false,
        text_format: None,
        optional: None,
        checks_with_text: None,
        drafts_saved: None,
        custom_option_index: None,
        queued: None,
        steps: None,
        answers: None,
        can_step_back: None,
        can_step_next: None,
        default_option_index: None,
        default_option_indices: None,
        default_custom_text: None,
        fallback: None,
        plan_file: None,
        screen_words: None,
        option_preview: None,
        own_text: None,
    }
}

fn main() -> io::Result<()> {
    let all_readers = readers();
    let ctx = ReaderContext {
        agent: "omp".to_string(),
        omo_ask: None,
        omo_trusted: true,
        omo_open: Vec::new(),
        sent: None,
        working: false,
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                writeln!(out, "{{\"error\":{}}}", serde_json::json!(e.to_string()))?;
                out.flush()?;
                continue;
            }
        };

        let resp_json = match req {
            Request::ParseReaders { screen } => {
                let entries: Vec<ReaderEntry> = all_readers
                    .iter()
                    .map(|r| ReaderEntry {
                        id: r.id.clone(),
                        result: r.parse(&screen, &ctx).as_ref().map(normalize_parsed),
                    })
                    .collect();
                serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
            }
            Request::OmpApprovalPanelShown { screen } => {
                serde_json::to_string(&omp_approval_panel_shown(&screen))
                    .unwrap_or_else(|_| "false".to_string())
            }
            Request::OmpComposerPromptRow { lines, raw } => {
                serde_json::to_string(&omp_composer_prompt_row(&lines, &raw))
                    .unwrap_or_else(|_| "null".to_string())
            }
            Request::OmpCustomEditorMatches {
                screen,
                question,
                text,
            } => {
                let ans = TypedEditorAnswer {
                    prompt: dummy_prompt_with_question(question),
                    text,
                };
                serde_json::to_string(&omp_custom_editor_matches(&screen, &ans))
                    .unwrap_or_else(|_| "false".to_string())
            }
            Request::ParseGjcSuggestion { ansi } => {
                serde_json::to_string(&parse_gjc_suggestion(&ansi))
                    .unwrap_or_else(|_| "null".to_string())
            }
            Request::ParseOmpSuggestion { ansi } => {
                serde_json::to_string(&parse_omp_suggestion(&ansi))
                    .unwrap_or_else(|_| "null".to_string())
            }
        };

        writeln!(out, "{resp_json}")?;
        out.flush()?;
    }

    Ok(())
}
