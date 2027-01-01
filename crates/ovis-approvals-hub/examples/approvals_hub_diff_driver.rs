use std::io::{self, BufRead, Write};
use std::sync::Arc;

use indexmap::IndexMap;
use ovis_acp_protocol::AcpApproval;
use ovis_approvals_hub::{
    acp_card, acp_card_kinds, claude_approvals, held_body, is_nonce, is_pid, key_digest,
    line_object, preloaded, relay_options, seal, showable, unseal_str, ApprovalAdapter,
    ApprovalDecision, ApprovalDialog, ApprovalHub, ApprovalRequest, HubOptions, ManualClock,
    QuestionAnswer, RelaySide, SimpleApprovalSource,
};
use serde_json::{json, Map, Value};

fn parse_side(s: &str) -> RelaySide {
    if s == "answer" {
        RelaySide::Answer
    } else {
        RelaySide::Request
    }
}

fn parse_decision(v: &Value) -> Option<ApprovalDecision> {
    match v.as_str() {
        Some("allow") => Some(ApprovalDecision::Allow),
        Some("deny") => Some(ApprovalDecision::Deny),
        _ => None,
    }
}

fn handle_command(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "relay_primitives" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            let nonce_val = req.get("nonce_val").unwrap_or(&Value::Null);
            let pid_val = req.get("pid_val").unwrap_or(&Value::Null);
            let line = req.get("line").and_then(Value::as_str).unwrap_or("");
            let argv: Vec<String> = req
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let exec_argv: Vec<String> = req
                .get("exec_argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            json!({
                "digest": key_digest(key),
                "is_nonce": is_nonce(nonce_val),
                "is_pid": is_pid(pid_val),
                "line_object_ok": line_object(line).is_some(),
                "relay_options": relay_options(&argv),
                "preloaded": preloaded(&exec_argv),
            })
        }
        "relay_seal_roundtrip" => {
            let key = req.get("key").and_then(Value::as_str).unwrap_or("");
            let side = parse_side(req.get("side").and_then(Value::as_str).unwrap_or("request"));
            let nonce = req.get("nonce").and_then(Value::as_str).unwrap_or("");
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let pid = req.get("pid").and_then(Value::as_u64);
            let ts_sealed = req.get("ts_sealed").and_then(Value::as_str).unwrap_or("");
            let check_key = req.get("check_key").and_then(Value::as_str).unwrap_or(key);
            let check_side = parse_side(
                req.get("check_side")
                    .and_then(Value::as_str)
                    .unwrap_or(side.as_str()),
            );
            let check_nonce = req
                .get("check_nonce")
                .and_then(Value::as_str)
                .unwrap_or(nonce);
            let check_pid = if req.get("check_pid").is_some() {
                req.get("check_pid").and_then(Value::as_u64)
            } else {
                pid
            };
            let unsealed_from_ts =
                unseal_str(check_key, check_side, check_nonce, ts_sealed, check_pid);
            let rust_sealed = seal(key, side, nonce, text, pid).ok();
            json!({
                "unsealed_from_ts": unsealed_from_ts,
                "rust_sealed": rust_sealed,
            })
        }
        "showable_and_held_body" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let command = req.get("command").and_then(Value::as_str).unwrap_or("");
            let description = req.get("description").and_then(Value::as_str);
            json!({
                "showable": showable(text),
                "held_body": held_body(command, description),
            })
        }
        "claude_ops" => {
            let adapter = claude_approvals();
            let version = req.get("version").and_then(Value::as_str).unwrap_or("");
            let label = req.get("label").and_then(Value::as_str).unwrap_or("");
            let event = req.get("event").unwrap_or(&Value::Null);
            let decision = req.get("decision").and_then(parse_decision);
            let answered: Option<QuestionAnswer> = req.get("answered").and_then(|a| {
                let obj = a.as_object()?;
                let input = obj.get("input")?.as_object()?.clone();
                let mut answers = IndexMap::new();
                for (k, v) in obj.get("answers")?.as_object()? {
                    answers.insert(k.clone(), v.as_str()?.to_owned());
                }
                Some(QuestionAnswer { input, answers })
            });
            let refuse_reason = req
                .get("refuse_reason")
                .and_then(Value::as_str)
                .unwrap_or("");
            json!({
                "supports": adapter.supports(version),
                "decision": adapter.decision(label),
                "to_card": adapter.to_card(event),
                "turn": adapter.turn(event),
                "command": adapter.command(event),
                "mode": adapter.mode(event),
                "to_answer": adapter.to_answer(decision, answered.as_ref()),
                "refuse_prompt": adapter.refuse_prompt(refuse_reason),
            })
        }
        "acp_card" => {
            let harness = req.get("harness").and_then(Value::as_str).unwrap_or("fake");
            let approval: Option<AcpApproval> = req
                .get("approval")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            match approval {
                Some(a) => json!({
                    "card": acp_card(harness, &a),
                    "kinds": acp_card_kinds(&a),
                }),
                None => json!({ "error": "invalid_approval" }),
            }
        }
        "hub_seq" => {
            let clock = Arc::new(ManualClock::new(0));
            let mut hub = ApprovalHub::new(
                std::env::temp_dir().join("ovis-diff-hub-unused"),
                vec![Arc::new(claude_approvals())],
                HubOptions {
                    clock: clock.clone(),
                    ..HubOptions::default()
                },
            );
            let source = Arc::new(SimpleApprovalSource::new("codex", |label| match label {
                "Yes" => Some(ApprovalDecision::Allow),
                "No" => Some(ApprovalDecision::Deny),
                _ => None,
            }));
            let mut ids: Map<String, Value> = Map::new();
            let mut results: Vec<Value> = Vec::new();

            if let Some(steps) = req.get("steps").and_then(Value::as_array) {
                for step in steps {
                    let action = step.get("action").and_then(Value::as_str).unwrap_or("");
                    let out = match action {
                        "advance" => {
                            let ms = step.get("ms").and_then(Value::as_i64).unwrap_or(0);
                            clock.advance(ms);
                            json!({ "ok": true })
                        }
                        "hold" => {
                            let pane = step.get("pane").and_then(Value::as_str).unwrap_or("p1");
                            let tag = step.get("tag").and_then(Value::as_str).unwrap_or("h0");
                            let cmd = step.get("command").and_then(Value::as_str).unwrap_or("");
                            let desc = step
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let subject = step
                                .get("subject")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let dialog = step
                                .get("dialog")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let card = ApprovalRequest {
                                command: cmd.to_owned(),
                                description: desc,
                                subject,
                                dialog,
                                question: None,
                                input: None,
                            };
                            let handle = hub.hold(pane, source.clone(), card, |_| {});
                            let held = handle.is_some();
                            if let Some(h) = handle {
                                ids.insert(tag.to_owned(), Value::String(h.id));
                            }
                            json!({ "held": held })
                        }
                        "shown" => {
                            let pane = step.get("pane").and_then(Value::as_str).unwrap_or("p1");
                            let dialog = step.get("dialog").and_then(|d| {
                                if d.is_null() {
                                    None
                                } else {
                                    Some(ApprovalDialog {
                                        command: d
                                            .get("command")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned),
                                        kind: d
                                            .get("kind")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned),
                                    })
                                }
                            });
                            let (card, _) = hub.shown(pane, dialog.as_ref());
                            let matched_tag = card.as_ref().and_then(|c| {
                                ids.iter()
                                    .find(|(_, v)| v.as_str() == Some(c.id.as_str()))
                                    .map(|(k, _)| k.clone())
                            });
                            json!({
                                "command": card.as_ref().map(|c| c.command.clone()),
                                "description": card.as_ref().and_then(|c| c.description.clone()),
                                "tag": matched_tag,
                                "held_count": hub.held(pane).len(),
                            })
                        }
                        "checks" => {
                            let pane = step.get("pane").and_then(Value::as_str).unwrap_or("p1");
                            let tag = step.get("tag").and_then(Value::as_str).unwrap_or("h0");
                            let id = ids
                                .get(tag)
                                .and_then(Value::as_str)
                                .unwrap_or("0000000000000000");
                            let d = step.get("dialog").unwrap_or(&Value::Null);
                            let dialog = ApprovalDialog {
                                command: d
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                kind: d.get("kind").and_then(Value::as_str).map(str::to_owned),
                            };
                            json!({
                                "holds": hub.holds(pane, &dialog, id),
                                "only_open": hub.only_open(pane, &dialog, id),
                                "shows_only": hub.shows_only(pane, &dialog, id),
                            })
                        }
                        "answer" => {
                            let pane = step.get("pane").and_then(Value::as_str).unwrap_or("p1");
                            let tag = step.get("tag").and_then(Value::as_str).unwrap_or("h0");
                            let id = ids
                                .get(tag)
                                .and_then(Value::as_str)
                                .unwrap_or("0000000000000000");
                            let d = step.get("dialog").unwrap_or(&Value::Null);
                            let dialog = ApprovalDialog {
                                command: d
                                    .get("command")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                kind: d.get("kind").and_then(Value::as_str).map(str::to_owned),
                            };
                            let dec = step
                                .get("decision")
                                .and_then(parse_decision)
                                .unwrap_or(ApprovalDecision::Allow);
                            let (ok, _) = hub.answer(pane, &dialog, id, dec);
                            json!({ "ok": ok, "held_count": hub.held(pane).len() })
                        }
                        "rebind" => {
                            let from = step.get("from").and_then(Value::as_str).unwrap_or("p1");
                            let to = step.get("to").and_then(Value::as_str).unwrap_or("p2");
                            hub.rebind(from, to);
                            json!({ "from_count": hub.held(from).len(), "to_count": hub.held(to).len() })
                        }
                        "forget" => {
                            let pane = step.get("pane").and_then(Value::as_str).unwrap_or("p1");
                            hub.forget(pane);
                            json!({ "held_count": hub.held(pane).len() })
                        }
                        _ => json!({ "error": "unknown_step" }),
                    };
                    results.push(out);
                }
            }
            json!({ "results": results })
        }
        _ => json!({ "error": "unknown_op" }),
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
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_command(&req),
            Err(err) => json!({ "error": err.to_string() }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
