use std::io::{self, BufRead, Write};

use ovis_dialogs_core::claude::{
    claude_effort_list_waits, claude_model_list_waits, claude_rewind_panel_below,
    readers as claude_readers, without_claude_side_panel, without_claude_tasks,
};
use ovis_dialogs_core::claude_model_switch::parse_claude_model_switch;
use ovis_dialogs_core::codex::{
    codex_model_list_waits, codex_own_screen_open, readers as codex_readers,
};
use ovis_dialogs_core::fallback::{
    agent_picker_owns_screen, parse_fallback_parsed_prompt, readers as fallback_readers,
};
use ovis_dialogs_core::interaction_plan::{
    ExecutionOutcome, InteractionIo, execute_interaction_plan,
};
use ovis_dialogs_core::pi_ask_tabs::{pi_active_tab, pi_ask_tabs};
use ovis_dialogs_core::shared::{
    AnswerStep, ParsedPrompt, ReaderContext, clean_line, display_width, is_divider,
    navigation_keys, normalize_text, parse_numbered_rows, public_prompt, sequential_rows,
    skill_syntax, slider_keys, strip_ansi,
};
use ovis_dialogs_core::trust::{FolderTrust, TrustResponder, folder_trust_prompt, trust_rows};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    ClaudeParse {
        screen: String,
    },
    CodexParse {
        screen: String,
    },
    FallbackParse {
        agent: String,
        screen: String,
    },
    Trust {
        agent: String,
        responder: String,
        folder: String,
        note: String,
        labels: Vec<String>,
        selected_index: usize,
    },
    PiAskTabs {
        raw: String,
        markers: Vec<usize>,
        background_only: bool,
    },
    ClaudeModelSwitch {
        screen: String,
    },
    InteractionPlan {
        screen: String,
        answer: usize,
        reread_moves: bool,
        screens: Vec<String>,
    },
    Shared {
        line: String,
        delta: isize,
        lines: Vec<String>,
        agent: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ParsedSnapshot {
    prompt: Value,
    responder: String,
    menu_labels: Vec<String>,
    selected_index: isize,
    checked_option_indices: Vec<usize>,
    custom_menu_index: Option<usize>,
    reject_with_escape_index: Option<isize>,
    option_steps: Option<Vec<Vec<AnswerStep>>>,
    approval_command: Option<String>,
    claude_ultracode: Option<Option<bool>>,
}

fn snapshot(parsed: &ParsedPrompt) -> Value {
    let prompt_val = serde_json::to_value(public_prompt(parsed)).unwrap_or(Value::Null);
    let snap = ParsedSnapshot {
        prompt: prompt_val,
        responder: parsed.responder.clone(),
        menu_labels: parsed.menu_labels.clone(),
        selected_index: parsed.selected_index,
        checked_option_indices: parsed.checked_option_indices.clone(),
        custom_menu_index: parsed.custom_menu_index,
        reject_with_escape_index: parsed.reject_with_escape_index,
        option_steps: parsed.option_steps.clone(),
        approval_command: parsed.approval_command.clone().flatten(),
        claude_ultracode: parsed.claude_ultracode,
    };
    serde_json::to_value(snap).unwrap_or(Value::Null)
}

struct VecIo {
    reread_moves: bool,
    screens: Vec<String>,
    idx: usize,
    sent: Vec<AnswerStep>,
}

impl InteractionIo for VecIo {
    fn reread_moves(&self) -> bool {
        self.reread_moves
    }
    fn read(&mut self) -> Option<String> {
        let s = self.screens.get(self.idx).cloned();
        if self.idx + 1 < self.screens.len() {
            self.idx += 1;
        }
        s
    }
    fn send(&mut self, step: &AnswerStep, _commit: bool) {
        self.sent.push(step.clone());
    }
    fn active(&self) -> bool {
        true
    }
    fn cancelled(&self) -> bool {
        false
    }
}

fn handle(req: Request) -> Value {
    let ctx = ReaderContext::default();
    match req {
        Request::ClaudeParse { screen } => {
            let cropped = without_claude_side_panel(&screen);
            let parsed = claude_readers()
                .into_iter()
                .find_map(|r| r.parse(&cropped, &ctx));
            let waits = claude_model_list_waits(&cropped) || claude_effort_list_waits(&cropped);
            let rewind_below = claude_rewind_panel_below(&screen);
            json!({
                "parsed": parsed.as_ref().map(snapshot),
                "waits": waits,
                "rewindBelow": rewind_below,
                "sidePanelStripped": cropped,
            })
        }
        Request::CodexParse { screen } => {
            let parsed = codex_readers()
                .into_iter()
                .find_map(|r| r.parse(&screen, &ctx));
            json!({
                "parsed": parsed.as_ref().map(snapshot),
                "modelListWaits": codex_model_list_waits(&screen),
                "ownScreenOpen": codex_own_screen_open(&screen),
            })
        }
        Request::FallbackParse { agent, screen } => {
            let fallback = parse_fallback_parsed_prompt(&agent, &screen);
            let reader_parsed = fallback_readers()
                .into_iter()
                .find_map(|r| r.parse(&screen, &ctx));
            json!({
                "fallback": snapshot(&fallback),
                "readerParsed": reader_parsed.as_ref().map(snapshot),
                "agentPickerOwnsScreen": agent_picker_owns_screen(&screen),
            })
        }
        Request::Trust {
            agent,
            responder,
            folder,
            note,
            labels,
            selected_index,
        } => {
            let rows = trust_rows(&labels);
            let parsed = rows.as_ref().map(|tr| {
                let resp = TrustResponder::AgyTrust;
                let _ = responder;
                folder_trust_prompt(
                    &agent,
                    resp,
                    &FolderTrust {
                        folder,
                        note,
                        labels: tr.labels.clone(),
                        trust_index: tr.trust_index,
                        selected_index,
                    },
                )
            });
            json!({
                "trustIndex": rows.as_ref().map(|r| r.trust_index),
                "parsed": parsed.as_ref().map(snapshot),
            })
        }
        Request::PiAskTabs {
            raw,
            markers,
            background_only,
        } => {
            let tabs = pi_ask_tabs(&raw).map(|t| {
                json!({
                    "index": t.index,
                    "identity": t.identity,
                    "steps": t.steps,
                })
            });
            let active = pi_active_tab(&raw, &markers, background_only);
            json!({
                "tabs": tabs,
                "active": active,
            })
        }
        Request::ClaudeModelSwitch { screen } => {
            let parsed = parse_claude_model_switch(&screen, without_claude_tasks);
            json!({
                "parsed": parsed.as_ref().map(snapshot),
            })
        }
        Request::InteractionPlan {
            screen,
            answer,
            reread_moves,
            screens,
        } => {
            let cropped = without_claude_side_panel(&screen);
            let reader = claude_readers()
                .into_iter()
                .find(|r| r.id == "claude-effort");
            if let Some(reader) = reader
                && let Some(parsed) = reader.parse(&cropped, &ctx)
                && let Some(mut plan) = reader.interaction(&parsed)
            {
                let mut io = VecIo {
                    reread_moves,
                    screens,
                    idx: 0,
                    sent: Vec::new(),
                };
                let outcome = execute_interaction_plan(&mut plan, answer, &mut io);
                let outcome_str = match outcome {
                    ExecutionOutcome::Answered => "answered",
                    ExecutionOutcome::PromptChanged => "prompt_changed",
                };
                json!({
                    "outcome": outcome_str,
                    "sent": io.sent,
                })
            } else {
                json!({
                    "outcome": null,
                    "sent": [],
                })
            }
        }
        Request::Shared {
            line,
            delta,
            lines,
            agent,
        } => {
            let rows = parse_numbered_rows(&lines, 0, lines.len());
            let row_vals: Vec<Value> = rows
                .iter()
                .map(|r| {
                    json!({
                        "lineIndex": r.line_index,
                        "number": r.number,
                        "label": r.label,
                        "selected": r.selected,
                    })
                })
                .collect();
            json!({
                "stripAnsi": strip_ansi(&line),
                "cleanLine": clean_line(&line),
                "normalizeText": normalize_text(&line),
                "displayWidth": display_width(&line),
                "isDivider": is_divider(&line),
                "navigationKeys": navigation_keys(delta),
                "sliderKeys": slider_keys(delta),
                "numberedRows": row_vals,
                "sequential": sequential_rows(&rows),
                "skillSyntax": skill_syntax(agent.as_deref()),
            })
        }
    }
}

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req),
            Err(e) => json!({ "error": format!("parse error: {e}") }),
        };
        let _ = serde_json::to_writer(&mut stdout, &resp);
        let _ = writeln!(stdout);
        let _ = stdout.flush();
    }
}
