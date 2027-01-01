use std::io::{self, BufRead, Write};

use serde::Deserialize;
use serde_json::{Value, json};

use ovis_dialogs_omp_form::ask_questions::{AskedQuestion, asked_questions};
use ovis_dialogs_omp_form::core_compat::shared::{
    AnswerInput, CardWords, HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption,
    PromptDraftStep, PromptInternal, PromptKind, answer_keys, finish_prompt, public_prompt,
};
use ovis_dialogs_omp_form::omp_ask::{
    OmpAskCall, alike, card_drawn, drawn, omp_asks_after, omp_form_prompt, omp_markdown_prompt,
    omp_open_call, read_omp_asks_jsonl, shows,
};
use ovis_dialogs_omp_form::omp_form::{
    bind_form_choice_group, bind_legacy_form_choice_group, omp_form_on_screen,
    omp_form_textarea_focus, parse_omp_form, wrapped_rows_match,
};
use ovis_dialogs_omp_form::omp_form_html::form_choice_groups;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    OmpFormOnScreen {
        screen: String,
    },
    ParseOmpForm {
        screen: String,
        #[serde(rename = "allowMultilineDraft", default)]
        allow_multiline_draft: bool,
    },
    OmpFormTextareaFocus {
        screen: String,
    },
    WrappedRowsMatch {
        rows: Vec<String>,
        expected: String,
    },
    FormChoiceGroups {
        html: String,
    },
    ParseAndBindHtml {
        screen: String,
        html: String,
    },
    ParseAndBindLegacy {
        screen: String,
        asked: AskedQuestion,
        #[serde(rename = "questionIndex")]
        question_index: usize,
    },
    OmpFormPrompt {
        screen: String,
        jsonl: String,
        session: String,
    },
    OmpAsksJsonl {
        jsonl: String,
        session: String,
    },
    OmpAsksAfter {
        open: Vec<OmpAskCall>,
        entry: Value,
    },
    OmpMarkdownPrompt {
        title: String,
        question: String,
        body: Option<String>,
        #[serde(rename = "multiSelect", default)]
        multi_select: bool,
        options: Vec<SimpleOption>,
        steps: Option<Vec<SimpleStep>>,
        calls: Vec<OmpAskCall>,
    },
    Alike {
        text: String,
    },
    Shows {
        screen: String,
        drawn: Option<String>,
        #[serde(default)]
        cut: bool,
    },
    Drawn {
        markdown: String,
        #[serde(default)]
        question: bool,
    },
    CardDrawn {
        markdown: String,
        #[serde(default)]
        question: bool,
    },
    AskedQuestions {
        tool: String,
        args: Value,
    },
    AnswerKeys {
        screen: String,
        jsonl: Option<String>,
        session: Option<String>,
        answer: AnswerInput,
    },
}

#[derive(Debug, Deserialize)]
struct SimpleOption {
    label: String,
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SimpleStep {
    label: String,
    #[serde(default)]
    current: bool,
    #[serde(default)]
    answered: bool,
}

fn serialize_prompt(prompt: &ParsedPrompt) -> Value {
    let pub_p = public_prompt(prompt);
    let mut pub_val = serde_json::to_value(&pub_p).unwrap_or(Value::Null);
    if let Some(obj) = pub_val.as_object_mut() {
        obj.insert(
            "_ompCall".to_string(),
            match &prompt.omp_call {
                Some(c) => Value::String(c.clone()),
                None => Value::Null,
            },
        );
        obj.insert(
            "_ompFormPositionUnverified".to_string(),
            match prompt.omp_form_position_unverified {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        );
        obj.insert(
            "_ompFormStepRows".to_string(),
            match &prompt.omp_form_step_rows {
                Some(rows) => json!(rows),
                None => Value::Null,
            },
        );
        obj.insert(
            "_ompFormRadioGroup".to_string(),
            match &prompt.omp_form_radio_group {
                Some(rg) => serde_json::to_value(rg).unwrap_or(Value::Null),
                None => Value::Null,
            },
        );
        obj.insert(
            "_ompFormChoices".to_string(),
            match &prompt.omp_form_choices {
                Some(ch) => serde_json::to_value(ch).unwrap_or(Value::Null),
                None => Value::Null,
            },
        );
    }
    pub_val
}

fn build_simple_card(
    title: String,
    question: String,
    body: Option<String>,
    multi_select: bool,
    options: Vec<SimpleOption>,
    steps: Option<Vec<SimpleStep>>,
) -> ParsedPrompt {
    let opts: Vec<PromptDraftOption> = options
        .into_iter()
        .map(|o| PromptDraftOption {
            label: CardWords::Plain(o.label),
            description: o.description.map(CardWords::Plain),
            action: None,
            recommended: None,
        })
        .collect();
    let draft_steps = steps.map(|list| {
        list.into_iter()
            .map(|s| PromptDraftStep {
                label: CardWords::Plain(s.label),
                current: s.current,
                answered: s.answered,
                can_navigate: None,
            })
            .collect()
    });
    let draft = PromptDraft {
        kind: PromptKind::Question,
        title: CardWords::Plain(title),
        question: CardWords::Plain(question),
        body: body.map(CardWords::Plain),
        multi_select,
        options: opts,
        steps: draft_steps,
        ..PromptDraft::default()
    };
    finish_prompt(
        "synthetic",
        draft,
        PromptInternal::default(),
        HashedOverrides::default(),
    )
}

fn handle(req: Request) -> Value {
    match req {
        Request::OmpFormOnScreen { screen } => {
            json!({ "ok": true, "result": omp_form_on_screen(&screen) })
        }
        Request::ParseOmpForm {
            screen,
            allow_multiline_draft,
        } => {
            let res = parse_omp_form(&screen, allow_multiline_draft)
                .as_ref()
                .map(serialize_prompt);
            json!({ "ok": true, "result": res })
        }
        Request::OmpFormTextareaFocus { screen } => {
            let res = omp_form_textarea_focus(&screen)
                .as_ref()
                .map(serialize_prompt);
            json!({ "ok": true, "result": res })
        }
        Request::WrappedRowsMatch { rows, expected } => {
            json!({ "ok": true, "result": wrapped_rows_match(&rows, &expected) })
        }
        Request::FormChoiceGroups { html } => {
            let groups = form_choice_groups(&html);
            json!({ "ok": true, "result": groups })
        }
        Request::ParseAndBindHtml { screen, html } => {
            let parsed = parse_omp_form(&screen, false);
            let res = parsed
                .and_then(|p| bind_form_choice_group(&p, &html))
                .as_ref()
                .map(serialize_prompt);
            json!({ "ok": true, "result": res })
        }
        Request::ParseAndBindLegacy {
            screen,
            asked,
            question_index,
        } => {
            let parsed = parse_omp_form(&screen, false);
            let res = parsed
                .and_then(|p| bind_legacy_form_choice_group(&p, &asked, question_index))
                .as_ref()
                .map(serialize_prompt);
            json!({ "ok": true, "result": res })
        }
        Request::OmpFormPrompt {
            screen,
            jsonl,
            session,
        } => {
            let parsed = parse_omp_form(&screen, false);
            let calls = read_omp_asks_jsonl(&jsonl);
            match parsed {
                None => json!({ "ok": true, "result": null }),
                Some(p) => {
                    let out = omp_form_prompt(&p, &calls, &session);
                    json!({
                        "ok": true,
                        "result": {
                            "prompt": out.prompt.as_ref().map(serialize_prompt),
                            "unverified": out.unverified,
                        }
                    })
                }
            }
        }
        Request::OmpAsksJsonl { jsonl, session } => {
            let calls = read_omp_asks_jsonl(&jsonl);
            let open = omp_open_call(&calls, &session);
            json!({
                "ok": true,
                "result": {
                    "calls": calls,
                    "open": open,
                }
            })
        }
        Request::OmpAsksAfter { open, entry } => {
            let next = omp_asks_after(&open, &entry);
            json!({ "ok": true, "result": next })
        }
        Request::OmpMarkdownPrompt {
            title,
            question,
            body,
            multi_select,
            options,
            steps,
            calls,
        } => {
            let card = build_simple_card(title, question, body, multi_select, options, steps);
            let out = omp_markdown_prompt(&card, &calls);
            json!({
                "ok": true,
                "result": serialize_prompt(&out),
            })
        }
        Request::Alike { text } => json!({ "ok": true, "result": alike(&text) }),
        Request::Shows { screen, drawn, cut } => {
            json!({ "ok": true, "result": shows(&screen, drawn.as_deref(), cut) })
        }
        Request::Drawn { markdown, question } => {
            json!({ "ok": true, "result": drawn(&markdown, question) })
        }
        Request::CardDrawn { markdown, question } => {
            json!({ "ok": true, "result": card_drawn(&markdown, question) })
        }
        Request::AskedQuestions { tool, args } => {
            json!({ "ok": true, "result": asked_questions(&tool, &args) })
        }
        Request::AnswerKeys {
            screen,
            jsonl,
            session,
            answer,
        } => {
            let parsed = parse_omp_form(&screen, false);
            let prompt = match (parsed, jsonl) {
                (Some(p), Some(j)) => {
                    let calls = read_omp_asks_jsonl(&j);
                    let sess = session.as_deref().unwrap_or("sess-1");
                    omp_form_prompt(&p, &calls, sess).prompt
                }
                (Some(p), None) => Some(p),
                (None, _) => None,
            };
            let keys = prompt.as_ref().map(|p| answer_keys(p, &answer));
            json!({ "ok": true, "result": keys })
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
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(req),
            Err(err) => json!({ "ok": false, "error": format!("{err}") }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err() {
            break;
        }
        if writeln!(out).is_err() {
            break;
        }
        if out.flush().is_err() {
            break;
        }
    }
}
