use std::io::{self, BufRead, Write};

use ovis_outcome::SlashCommand;
use ovis_prompt_detect::{
    claude_clearable_draft, claude_input_box_content, claude_input_box_text, claude_input_draft,
    claude_input_empty, codex_questions_collapsed, parse_claude_suggestion, parse_fallback_prompt,
    parse_interactive_prompt, parse_omp_suggestion, parse_prompt_full, pi_lists_template,
    pi_runs_command, waiting_kind_of, InteractivePrompt, PromptTracker,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Reset {
        server_run: String,
    },
    ParseInteractivePrompt {
        agent: String,
        screen: String,
        sent: Option<String>,
        working: Option<bool>,
    },
    WaitingKindOf {
        agent: String,
        screen: String,
        sent: Option<String>,
        working: Option<bool>,
    },
    CodexQuestionsCollapsed {
        screen: String,
    },
    ParseFallbackPrompt {
        agent: String,
        screen: String,
    },
    ParseClaudeSuggestion {
        ansi: String,
    },
    ParseOmpSuggestion {
        ansi: String,
    },
    ClaudeInput {
        live: String,
        colors: Option<String>,
    },
    ClaudeBox {
        screen: String,
    },
    PiCommand {
        text: String,
        commands: Vec<SlashCommand>,
        cached: Option<Vec<SlashCommand>>,
    },
    NoteSubmitted {
        pane_id: String,
        text: String,
        now_ms: u64,
    },
    LastChatSubmitted {
        pane_id: String,
    },
    HeldCandidate {
        pane_id: String,
        now_ms: u64,
    },
}

fn serialize_prompt(p: &InteractivePrompt) -> Value {
    let options: Vec<Value> = p
        .options
        .iter()
        .map(|o| {
            json!({
                "label": o.label,
                "description": o.description,
            })
        })
        .collect();
    json!({
        "id": p.id,
        "agent": p.agent,
        "kind": p.kind,
        "title": p.title,
        "question": p.question,
        "body": p.body,
        "options": options,
        "multi_select": p.multi_select,
        "custom_option_index": p.custom_option_index,
        "fallback": p.fallback.unwrap_or(false),
    })
}

fn handle(req: Request, tracker: &mut PromptTracker) -> Value {
    match req {
        Request::Reset { server_run } => {
            *tracker = PromptTracker::new(server_run);
            json!({ "ok": true })
        }
        Request::ParseInteractivePrompt {
            agent,
            screen,
            sent,
            working,
        } => {
            let prompt = parse_interactive_prompt(
                &agent,
                &screen,
                sent.as_deref(),
                working.unwrap_or(false),
            );
            json!({ "result": prompt.as_ref().map(serialize_prompt) })
        }
        Request::WaitingKindOf {
            agent,
            screen,
            sent,
            working,
        } => {
            let parsed =
                parse_prompt_full(&agent, &screen, sent.as_deref(), working.unwrap_or(false));
            let res = match parsed {
                None => json!({ "parsed": false, "waiting_kind": Value::Null }),
                Some(p) => match waiting_kind_of(&p) {
                    None => json!({ "parsed": true, "waiting_kind": "undefined" }),
                    Some(wk) => json!({ "parsed": true, "waiting_kind": wk.as_json_str() }),
                },
            };
            json!({ "result": res })
        }
        Request::CodexQuestionsCollapsed { screen } => {
            json!({ "result": codex_questions_collapsed(&screen) })
        }
        Request::ParseFallbackPrompt { agent, screen } => {
            let prompt = parse_fallback_prompt(&agent, &screen);
            json!({ "result": serialize_prompt(&prompt) })
        }
        Request::ParseClaudeSuggestion { ansi } => {
            json!({ "result": parse_claude_suggestion(&ansi) })
        }
        Request::ParseOmpSuggestion { ansi } => {
            json!({ "result": parse_omp_suggestion(&ansi) })
        }
        Request::ClaudeInput { live, colors } => {
            let draft = claude_input_draft(&live, colors.as_deref());
            let empty = claude_input_empty(&live, colors.as_deref());
            let clearable = claude_clearable_draft(&live, colors.as_deref());
            json!({
                "result": {
                    "draft": draft,
                    "empty": empty,
                    "clearable": clearable,
                }
            })
        }
        Request::ClaudeBox { screen } => {
            json!({
                "result": {
                    "content": claude_input_box_content(&screen),
                    "text": claude_input_box_text(&screen),
                }
            })
        }
        Request::PiCommand {
            text,
            commands,
            cached,
        } => {
            let runs = pi_runs_command(&text, &commands);
            let template = pi_lists_template(&text, cached.as_deref());
            json!({
                "result": {
                    "runs": runs,
                    "template": template,
                }
            })
        }
        Request::NoteSubmitted {
            pane_id,
            text,
            now_ms,
        } => {
            tracker.note_submitted(&pane_id, text, None, now_ms);
            json!({ "ok": true })
        }
        Request::LastChatSubmitted { pane_id } => {
            json!({ "result": tracker.last_chat_submitted(&pane_id) })
        }
        Request::HeldCandidate { pane_id, now_ms } => {
            json!({ "result": tracker.held_candidate(&pane_id, now_ms) })
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut tracker = PromptTracker::new("diff-driver");

    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(req, &mut tracker),
            Err(err) => json!({ "error": err.to_string() }),
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
