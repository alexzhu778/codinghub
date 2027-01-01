use std::collections::HashSet;
use std::io::{self, BufRead, Write};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use ovis_dialogs_registry_records::agy::{
    agy_approval_left_to_terminal, agy_approval_waits, agy_card_pending, agy_write_in_waits,
    parse_agy_approval, parse_agy_question, parse_agy_trust,
};
use ovis_dialogs_registry_records::agy_record::{AGY_RECORD, AgyPendingStep};
use ovis_dialogs_registry_records::core_compat::shared::{
    CardWords, HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal,
    PromptKind, RecordRequest, finish_prompt,
};
use ovis_dialogs_registry_records::grok_record::GROK_RECORD;
use ovis_dialogs_registry_records::live::{parse_prompt, prompt_tail_is_active};
use ovis_dialogs_registry_records::opencode::{
    OpenCodePermissionRequest, open_code_permission_prompt, opencode_v1_question_active,
    parse_opencode_v1_question,
};
use ovis_dialogs_registry_records::record::{
    DialogShape, command_cut, command_rows, pending_tool_call, with_record,
};
use ovis_dialogs_registry_records::registry::{agent_picker_waits, waits};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    AgyInspect {
        screen: String,
    },
    OpencodeV1 {
        screen: String,
    },
    OpencodePermission {
        request: OpenCodePermissionRequest,
    },
    RecordCommandRows {
        command: String,
        rows: Vec<String>,
        first: usize,
        lead: Option<String>,
    },
    RecordPendingToolCall {
        text: String,
        tools: Vec<String>,
    },
    AgyRecordPending {
        steps: Vec<AgyPendingStep>,
        screen: String,
    },
    GrokRecordPending {
        text: String,
        screen: String,
        card_body: String,
        card_question: String,
    },
    RegistryLive {
        agent: String,
        screen: String,
        responder: Option<String>,
        run_parse: bool,
    },
}

#[derive(Serialize)]
struct PromptSummary {
    id: String,
    responder: String,
    kind: PromptKind,
    title: String,
    question: String,
    body: Option<String>,
    multi_select: bool,
    selected_index: isize,
    custom_option_index: Option<usize>,
    options: Vec<(String, Option<String>)>,
    record_id: Option<String>,
    record_command: Option<String>,
}

fn summarize(p: &ParsedPrompt) -> PromptSummary {
    PromptSummary {
        id: p.prompt.id.clone(),
        responder: p.responder.clone(),
        kind: p.prompt.kind,
        title: p.prompt.title.clone(),
        question: p.prompt.question.clone(),
        body: p.prompt.body.clone(),
        multi_select: p.prompt.multi_select,
        selected_index: p.selected_index,
        custom_option_index: p.prompt.custom_option_index,
        options: p
            .prompt
            .options
            .iter()
            .map(|o| (o.label.clone(), o.description.clone()))
            .collect(),
        record_id: p.record.as_ref().map(|r| r.id.clone()),
        record_command: p.record.as_ref().map(|r| r.command.clone()),
    }
}

fn dummy_prompt(agent: &str, responder: &str, body: Option<&str>, question: &str) -> ParsedPrompt {
    finish_prompt(
        agent,
        PromptDraft {
            kind: PromptKind::Approval,
            title: CardWords::from("Approval".to_string()),
            question: CardWords::from(question.to_string()),
            body: body.map(|b| CardWords::from(b.to_string())),
            options: vec![
                PromptDraftOption::new("Yes", None),
                PromptDraftOption::new("No", None),
            ],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: responder.to_string(),
            menu_labels: vec!["Yes".to_string(), "No".to_string()],
            selected_index: 0,
            ..Default::default()
        },
        HashedOverrides::default(),
    )
}

fn handle(req: Request) -> Value {
    match req {
        Request::AgyInspect { screen } => {
            serde_json::json!({
                "question": parse_agy_question(&screen).as_ref().map(summarize),
                "approval": parse_agy_approval(&screen).as_ref().map(summarize),
                "trust": parse_agy_trust(&screen).as_ref().map(summarize),
                "approvalWaits": agy_approval_waits(&screen),
                "approvalLeftToTerminal": agy_approval_left_to_terminal(&screen),
                "writeInWaits": agy_write_in_waits(&screen),
                "cardPending": agy_card_pending(&screen).map(|p| p.as_str()),
            })
        }
        Request::OpencodeV1 { screen } => {
            serde_json::json!({
                "prompt": parse_opencode_v1_question(&screen).as_ref().map(summarize),
                "active": opencode_v1_question_active(&screen),
            })
        }
        Request::OpencodePermission { request } => {
            let parsed = open_code_permission_prompt(&request);
            serde_json::json!({
                "prompt": parsed.as_ref().map(summarize),
                "decisions": parsed.as_ref().and_then(|p| p.open_code_permission.as_ref()).map(|m| &m.decisions),
            })
        }
        Request::RecordCommandRows {
            command,
            rows,
            first,
            lead,
        } => {
            let lead_re = lead.as_deref().and_then(|pat| Regex::new(pat).ok());
            let span = command_rows(&command, &rows, |_, _| true, first, lead_re.as_ref());
            serde_json::json!({
                "span": span.map(|s| serde_json::json!({ "start": s.start, "end": s.end })),
            })
        }
        Request::RecordPendingToolCall { text, tools } => {
            let set: HashSet<&str> = tools.iter().map(String::as_str).collect();
            let pending = pending_tool_call(&text, &set);
            serde_json::json!({ "pending": pending })
        }
        Request::AgyRecordPending { steps, screen } => {
            let pending = AGY_RECORD.pending_steps(&steps);
            let cut = command_cut(&screen, &AGY_RECORD.dialog_shape());
            serde_json::json!({
                "pending": pending,
                "cut": cut,
            })
        }
        Request::GrokRecordPending {
            text,
            screen,
            card_body,
            card_question,
        } => {
            let pending = GROK_RECORD.pending_text(&text);
            let card = dummy_prompt("grok", "fallback-menu", Some(&card_body), &card_question);
            let updated = with_record(
                &card,
                pending.as_ref(),
                &screen,
                &GROK_RECORD.dialog_shape(),
            );
            let empty_cut = command_cut(&screen, &DialogShape::default());
            serde_json::json!({
                "pending": pending,
                "updatedBody": updated.prompt.body,
                "recordMatched": updated.record.is_some(),
                "updatedRecord": updated.record.map(|r: RecordRequest| serde_json::json!({ "id": r.id, "command": r.command })),
                "emptyCut": empty_cut,
            })
        }
        Request::RegistryLive {
            agent,
            screen,
            responder,
            run_parse,
        } => {
            let mut out = Map::new();
            out.insert("waits".to_string(), Value::Bool(waits(&agent, &screen)));
            out.insert(
                "agentPickerWaits".to_string(),
                Value::Bool(agent_picker_waits(&agent, &screen)),
            );
            if let Some(resp) = responder {
                let p = dummy_prompt(&agent, &resp, None, "Q?");
                out.insert(
                    "tailActive".to_string(),
                    Value::Bool(prompt_tail_is_active(&p, &screen)),
                );
            }
            if run_parse {
                out.insert(
                    "parsed".to_string(),
                    serde_json::to_value(
                        parse_prompt(&agent, &screen, None, false)
                            .as_ref()
                            .map(summarize),
                    )
                    .unwrap_or(Value::Null),
                );
            }
            Value::Object(out)
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(err) => serde_json::json!({ "error": err.to_string() }),
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
