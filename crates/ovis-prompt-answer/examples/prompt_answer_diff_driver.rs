//! JSONL stdin/stdout differential test driver for `ovis-prompt-answer`.
//!
//! Reads one JSON request per line from stdin and writes one JSON response per line to stdout.
//! Supported operations:
//! - `answer_keys`: parses `screen` for `agent` (via `parse_prompt_full` or `parse_fallback_parsed_prompt_prompt`)
//!   and runs `ovis_prompt_answer::answer_keys` on `answer`, returning either
//!   `{"ok":true,"steps":[...]}` or `{"ok":false,"error":"..."}` (or `{"ok":false,"no_prompt":true}`).
//! - `http_validate`: invokes `handle_prompt_request` on an empty host for validation paths
//!   (`GET /api/pane/prompt`, `POST /api/pane/prompt/answer`, or unrelated paths) and returns
//!   `{"handled":false}` or `{"handled":true,"status":...,"error_code":...}`.

use std::io::{self, BufRead, Write};

use ovis_dialogs_core::fallback::parse_fallback_parsed_prompt;
use ovis_dialogs_core::shared::{AnswerStep, PromptAnswer};
use ovis_opencode_core::opencode_prompt::OpenCodePromptState;
use ovis_pane_state::SessionSnapshot;
use ovis_prompt_answer::{
    answer_keys, handle_prompt_request, parse_prompt_full, PromptAnswerError, PromptAnswerHost,
    PromptAnswerOptions, PromptDetectError, PromptDetectHost, PromptHttpRequest, PromptTracker,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Default)]
struct EmptyHost;

impl PromptDetectHost for EmptyHost {
    fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError> {
        Ok(SessionSnapshot::default())
    }

    fn live_screen(&mut self, _pane_id: &str) -> Result<String, PromptDetectError> {
        Ok(String::new())
    }
}

impl PromptAnswerHost for EmptyHost {
    fn send_keys(
        &mut self,
        _pane_id: &str,
        _keys: &[String],
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        Ok(())
    }

    fn send_text(
        &mut self,
        _pane_id: &str,
        _text: &str,
        _skip_draft_hold: bool,
    ) -> Result<(), PromptAnswerError> {
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        0
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    AnswerKeys {
        agent: String,
        screen: String,
        #[serde(default)]
        fallback: bool,
        answer: AnswerInput,
    },
    HttpValidate {
        method: String,
        pathname: String,
        pane_id_query: Option<String>,
        plan_query: Option<String>,
        body: Option<String>,
    },
}

#[derive(Deserialize, Default)]
struct AnswerInput {
    option_index: Option<usize>,
    option_indices: Option<Vec<usize>>,
    custom_text: Option<String>,
    step_back: Option<bool>,
    step_index: Option<usize>,
}

fn serialize_step(step: &AnswerStep) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(ref keys) = step.keys {
        map.insert("keys".to_string(), json!(keys));
    }
    if let Some(ref text) = step.text {
        map.insert("text".to_string(), json!(text));
    }
    if let Some(ref pick) = step.pick {
        if let Ok(v) = serde_json::to_value(pick) {
            map.insert("pick".to_string(), v);
        }
    }
    Value::Object(map)
}

fn handle_line(line: &str) -> Value {
    let req: Request = match serde_json::from_str(line) {
        Ok(r) => r,
        Err(err) => return json!({ "ok": false, "driver_error": err.to_string() }),
    };

    match req {
        Request::AnswerKeys {
            agent,
            screen,
            fallback,
            answer,
        } => {
            let parsed = if fallback {
                Some(parse_fallback_parsed_prompt(&agent, &screen))
            } else {
                parse_prompt_full(&agent, &screen, None, false)
            };
            let Some(parsed) = parsed else {
                return json!({ "ok": false, "no_prompt": true });
            };
            let body = PromptAnswer {
                pane_id: "diff-pane".to_string(),
                prompt_id: parsed.prompt.id.clone(),
                option_index: answer.option_index,
                option_indices: answer.option_indices,
                custom_text: answer.custom_text,
                step_back: answer.step_back,
                step_index: answer.step_index,
                ..PromptAnswer::default()
            };
            match answer_keys(&parsed, &body) {
                Ok(steps) => {
                    let serialized: Vec<Value> = steps.iter().map(serialize_step).collect();
                    json!({
                        "ok": true,
                        "responder": parsed.responder,
                        "steps": serialized,
                    })
                }
                Err(err) => json!({
                    "ok": false,
                    "responder": parsed.responder,
                    "error": err.to_string(),
                }),
            }
        }
        Request::HttpValidate {
            method,
            pathname,
            pane_id_query,
            plan_query,
            body,
        } => {
            let mut host = EmptyHost;
            let mut tracker = PromptTracker::new("diff-run");
            let mut oc = OpenCodePromptState::new();
            let opts = PromptAnswerOptions::default();
            let req = PromptHttpRequest {
                method,
                pathname,
                pane_id_query,
                plan_query,
                body,
            };
            match handle_prompt_request(&mut host, &mut tracker, &mut oc, &req, &opts) {
                None => json!({ "handled": false }),
                Some(resp) => json!({
                    "handled": true,
                    "status": resp.status,
                    "error_code": resp.error_code(),
                }),
            }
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
        let resp = handle_line(&line);
        serde_json::to_writer(&mut out, &resp).map_err(|e| io::Error::other(e.to_string()))?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
