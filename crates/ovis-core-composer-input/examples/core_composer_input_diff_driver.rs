use std::io::{self, BufRead, Write};

use ovis_core_composer_input::{
    ComposerPane, InputRowState, PromptSet, close_backslash, close_mention, codex_takes_as_data,
    draws_colour, input_row_state, insert_text_problem, is_single_terminal_reply,
    model_switch_text, pending_identity, pending_text, screen_from_ansi, secret_prompt, shows_live,
    submit_framing, typed_draft, valid_secret, without_trailing_breaks,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    CloseMention {
        text: String,
    },
    CloseBackslash {
        agent: Option<String>,
        text: String,
    },
    ModelSwitchText {
        agent: Option<String>,
        text: String,
    },
    CodexTakesAsData {
        text: String,
        sent: String,
    },
    PendingText {
        text: String,
    },
    SubmitFraming {
        text: String,
        payload: String,
        typed: bool,
    },
    ShowsLive {
        colors: String,
        live: String,
    },
    WithoutTrailingBreaks {
        text: String,
    },
    SecretPrompt {
        screen: String,
    },
    ValidSecret {
        text: String,
    },
    InsertTextProblem {
        text: String,
    },
    DrawsColour {
        screen: String,
    },
    TypedDraft {
        agent: Option<String>,
        screen: String,
    },
    InputRowState {
        agent: Option<String>,
        screen: String,
    },
    IsSingleTerminalReply {
        text: String,
    },
    PendingIdentity {
        agent: Option<String>,
        terminal_id: String,
        session: Option<String>,
    },
}

fn handle(req: Request) -> Value {
    match req {
        Request::CloseMention { text } => json!({ "out": close_mention(&text) }),
        Request::CloseBackslash { agent, text } => {
            json!({ "out": close_backslash(agent.as_deref(), &text) })
        }
        Request::ModelSwitchText { agent, text } => {
            json!({ "out": model_switch_text(agent.as_deref(), &text) })
        }
        Request::CodexTakesAsData { text, sent } => {
            json!({ "out": codex_takes_as_data(&text, &sent) })
        }
        Request::PendingText { text } => match pending_text(&text) {
            Ok(out) => json!({ "ok": true, "out": out }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        },
        Request::SubmitFraming {
            text,
            payload,
            typed,
        } => match submit_framing(&text, &payload, typed) {
            Ok(f) => json!({ "ok": true, "text": f.text, "payload": f.payload }),
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        },
        Request::ShowsLive { colors, live } => json!({ "out": shows_live(&colors, &live) }),
        Request::WithoutTrailingBreaks { text } => json!({ "out": without_trailing_breaks(&text) }),
        Request::SecretPrompt { screen } => {
            json!({ "out": secret_prompt(&screen, None, PromptSet::V3) })
        }
        Request::ValidSecret { text } => json!({ "out": valid_secret(&text, None) }),
        Request::InsertTextProblem { text } => {
            let out =
                insert_text_problem(&text).map(|r| json!({ "code": r.code, "message": r.message }));
            json!({ "out": out })
        }
        Request::DrawsColour { screen } => json!({ "out": draws_colour(&screen) }),
        Request::TypedDraft { agent, screen } => {
            let snap = screen_from_ansi(&screen);
            json!({ "out": typed_draft(agent.as_deref(), &snap) })
        }
        Request::InputRowState { agent, screen } => {
            let snap = screen_from_ansi(&screen);
            let st = input_row_state(agent.as_deref(), &snap).map(|s| match s {
                InputRowState::Ready => "ready",
                InputRowState::Covered => "covered",
                InputRowState::Draft => "draft",
                InputRowState::Gone => "gone",
                InputRowState::Unknown => "unknown",
            });
            json!({ "out": st })
        }
        Request::IsSingleTerminalReply { text } => {
            json!({ "out": is_single_terminal_reply(&text) })
        }
        Request::PendingIdentity {
            agent,
            terminal_id,
            session,
        } => {
            let mut pane = ComposerPane::new("p1", terminal_id);
            pane.agent = agent;
            pane.agent_session = session.map(|value| ovis_pane_state::types::AgentSessionInfo {
                agent: pane.agent.clone().unwrap_or_default(),
                kind: "session".to_owned(),
                source: "test".to_owned(),
                value,
            });
            let id = pending_identity(&pane);
            json!({
                "agent": id.agent,
                "terminalId": id.terminal_id,
                "session": id.session,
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
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(req),
            Err(err) => json!({ "error": format!("parse error: {err}") }),
        };
        if let Ok(s) = serde_json::to_string(&resp) {
            let _ = writeln!(out, "{s}");
            let _ = out.flush();
        }
    }
}
