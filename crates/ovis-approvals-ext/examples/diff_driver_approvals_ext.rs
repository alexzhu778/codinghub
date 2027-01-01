//! NDJSON differential-testing driver for `ovis-approvals-ext`.
//!
//! Reads one JSON command per line from stdin and writes one JSON result per line to stdout.

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_approvals_ext::codex_models::model_page;
use ovis_approvals_ext::codex_status::{ask_of, token_context};
use ovis_approvals_ext::extension::{
    ContextUsageResult, context_usage, delta_event, extension_args, permission_decision, run_turn,
    to_answer, to_card,
};
use ovis_approvals_ext::omp::omp_approvals;
use ovis_approvals_ext::pi::pi_approvals;
use ovis_approvals_ext::types::{ApprovalDecision, HookCommand};
use serde_json::{Value, json};

fn parse_optional_args(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
    )
}

fn parse_hook(v: &Value) -> HookCommand {
    let command = v
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let args = v
        .get("args")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    HookCommand { command, args }
}

fn handle_command(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let omp = omp_approvals();
    let pi = pi_approvals();

    match op {
        "extension_args" => {
            let args = parse_optional_args(req.get("args"));
            let hook = parse_hook(req.get("hook").unwrap_or(&Value::Null));
            let dir = req.get("dir").and_then(Value::as_str).unwrap_or("");
            let glue = req.get("glue").and_then(Value::as_str).unwrap_or("");
            match extension_args(args.as_deref(), &hook, Path::new(dir), glue) {
                Ok(out) => {
                    let file_content = out
                        .get(1)
                        .and_then(|p| fs::read_to_string(p).ok())
                        .unwrap_or_default();
                    let basename = out
                        .get(1)
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    json!({
                        "args": out,
                        "basename": basename,
                        "file_content": file_content
                    })
                }
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        "to_card" => {
            let event = req.get("event").unwrap_or(&Value::Null);
            json!({ "result": to_card(event) })
        }
        "run_turn" => {
            let event = req.get("event").unwrap_or(&Value::Null);
            json!({ "result": run_turn(event) })
        }
        "context_usage" => {
            let event = req.get("event").unwrap_or(&Value::Null);
            match context_usage(event) {
                ContextUsageResult::NotContextEvent => {
                    json!({ "state": "undefined", "value": Value::Null })
                }
                ContextUsageResult::Unknown => json!({ "state": "null", "value": Value::Null }),
                ContextUsageResult::Measured(ctx) => json!({ "state": "value", "value": ctx }),
            }
        }
        "delta_event" => {
            let event = req.get("event").unwrap_or(&Value::Null);
            json!({ "result": delta_event(event) })
        }
        "permission_decision" => {
            let label = req.get("label").and_then(Value::as_str).unwrap_or("");
            json!({ "result": permission_decision(label) })
        }
        "to_answer" => {
            let decision = match req.get("decision").and_then(Value::as_str) {
                Some("allow") => Some(ApprovalDecision::Allow),
                Some("deny") => Some(ApprovalDecision::Deny),
                _ => None,
            };
            json!({ "result": to_answer(decision) })
        }
        "omp_supports" => {
            let version = req.get("version").and_then(Value::as_str).unwrap_or("");
            json!({ "result": omp.supports(version) })
        }
        "omp_decision" => {
            let label = req.get("label").and_then(Value::as_str).unwrap_or("");
            json!({ "result": omp.decision(label) })
        }
        "omp_launch_args" => {
            let args = parse_optional_args(req.get("args"));
            let hook = parse_hook(req.get("hook").unwrap_or(&Value::Null));
            let dir = req.get("dir").and_then(Value::as_str).unwrap_or("");
            match omp.launch_args(args.as_deref(), &hook, Path::new(dir)) {
                Ok(Some(out)) => {
                    let file_content = out
                        .get(1)
                        .and_then(|p| fs::read_to_string(p).ok())
                        .unwrap_or_default();
                    let basename = out
                        .get(1)
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    json!({
                        "args": out,
                        "basename": basename,
                        "file_content": file_content
                    })
                }
                Ok(None) => {
                    json!({ "args": Value::Null, "basename": Value::Null, "file_content": Value::Null })
                }
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        "pi_supports" => {
            let version = req.get("version").and_then(Value::as_str).unwrap_or("");
            json!({ "result": pi.supports(version) })
        }
        "pi_decision" => {
            let label = req.get("label").and_then(Value::as_str).unwrap_or("");
            json!({ "result": pi.decision(label) })
        }
        "pi_launch_args" => {
            let args = parse_optional_args(req.get("args"));
            let hook = parse_hook(req.get("hook").unwrap_or(&Value::Null));
            let dir = req.get("dir").and_then(Value::as_str).unwrap_or("");
            match pi.launch_args(args.as_deref(), &hook, Path::new(dir)) {
                Ok(Some(out)) => {
                    let file_content = out
                        .get(1)
                        .and_then(|p| fs::read_to_string(p).ok())
                        .unwrap_or_default();
                    let basename = out
                        .get(1)
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    json!({
                        "args": out,
                        "basename": basename,
                        "file_content": file_content
                    })
                }
                Ok(None) => {
                    json!({ "args": Value::Null, "basename": Value::Null, "file_content": Value::Null })
                }
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        "token_context" => {
            let params = req.get("params").unwrap_or(&Value::Null);
            json!({ "result": token_context(params) })
        }
        "ask_of" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            let params = req.get("params").unwrap_or(&Value::Null);
            json!({ "result": ask_of(key, params) })
        }
        "model_page" => {
            let result = req.get("result").unwrap_or(&Value::Null);
            json!({ "result": model_page(result) })
        }
        _ => json!({ "error": format!("unknown op: {op}") }),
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
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_command(&req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }

    Ok(())
}
