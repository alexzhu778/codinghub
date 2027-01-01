//! Port of `ovis/server/muse.ts`.
//!
//! Reads Muse Code's `session.jsonl` logs into structured conversation turns, extracts the latest
//! configured/completed model, and streams bound tool output by reference ID.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use js_blank::is_js_blank;
use ovis_claude_transcript::stubs::{ToolPart, trim_output};
use ovis_claude_transcript::transcript_records::tool_summary;
use ovis_conversation_and_ledgers::conversation_shared::open_bound;
use ovis_conversation_and_ledgers::datetime::format_iso_ms;
use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::MuseUnavailable;

const CHUNK_BYTES: usize = 1024 * 1024;

fn records_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "approval_wait.effect.started",
            "approval_wait.effect.terminal",
            "async.owner.attempt_admitted",
            "command.invoked",
            "peer_message.admission.requested",
            "peer_message.admission.settled",
            "reminder.cleanup_effect.started",
            "reminder.cleanup_effect.terminal",
            "run.model.configured",
            "runtime.branch_seed.diagnostics",
            "runtime.command_intake.branch.received",
            "runtime.command_intake.conversation_rewind.received",
            "runtime.command_intake.received",
            "runtime.command_intake.session_name.received",
            "runtime.command_intake.settled",
            "runtime.model_reconfigure.completed",
            "runtime.model_selection.initialized",
            "runtime.reasoning_effort_reconfigure",
            "runtime.retained_fact",
            "runtime.session",
            "runtime.session.capture_selection",
            "runtime.session.message_receipt.read",
            "runtime.session.message_receipt.state",
            "runtime.session.metadata",
            "runtime.session.route_facts",
            "runtime.session.task",
            "runtime.session.task_source_committed",
            "runtime.session_handoff.goal_safety",
            "runtime.session_start.intake_v2",
            "runtime.session_start.intake_v3",
            "runtime.user_intent.accepted",
            "runtime.user_intent.materialized",
            "session.end",
            "session.fork.compaction",
            "session.fork.created",
            "session.fork.model_prefix",
            "session.fork.turn",
            "session.login.completed",
            "session.name.changed",
            "session.opened.observed",
            "session.resource_pressure.observed",
            "session.resumed",
            "session.side.boundary",
            "session.side.started",
            "session.started",
            "session.startup_phases.observed",
            "session.subscription_entrypoint.impression",
            "session.workspace_branch.observed",
            "subagent.control.attempt_admitted",
            "subagent.control.child_session_bound",
            "subagent.control.owner_command_recorded",
            "subagent.control.owner_state_changed",
            "subagent.control.result_ready",
            "subagent.control.resume_context_recorded",
            "subagent.control.runtime_observed",
            "subagent.control.spawn_accepted",
            "subagent.control.start_attested",
            "subagent.control.status_updated",
            "subagent.control.wait_parked",
            "tool_batch.effect.started",
            "tool_batch.effect.terminal",
            "user_shell.command",
            "user_shell.result",
        ]
        .into_iter()
        .collect()
    })
}

fn session_kinds_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "agent_tree_initialized",
            "approval",
            "run",
            "security_mode",
            "task",
        ]
        .into_iter()
        .collect()
    })
}

fn run_events_set() -> &'static HashSet<&'static str> {
    static SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| {
        [
            "assistant_message_committed",
            "assistant_tool_calls_committed",
            "context_block_diagnostic",
            "context_block_updated",
            "context_compaction_candidate",
            "context_compaction_fallback",
            "context_compaction_installed",
            "context_projection_checkpoint",
            "context_projection_checkpoint_skipped",
            "goal_descendant_attachment",
            "goal_descendant_launch_accepted",
            "goal_progress_nudge_fired",
            "goal_run_binding",
            "goal_usage_attribution",
            "hook_run_started",
            "hook_run_terminal",
            "inbox_delivery_anomaly",
            "inbox_item_drained",
            "inbox_item_queued",
            "memory_reminder_child_session_linked",
            "model_completed",
            "model_failure_terminal_intent",
            "model_input_file_uploaded",
            "model_input_trace_recorded",
            "model_request_configured",
            "model_response_created",
            "model_user_messages",
            "provider_request_options_configured",
            "reasoning_committed",
            "reasoning_summary_committed",
            "reasoning_summary_delta",
            "reminder_installed",
            "reminder_proposal",
            "reminder_reconciler_outcome",
            "reminder_snoozed",
            "resource_usage_sampled",
            "run_fatal_error_classified",
            "run_retracted",
            "skill_read_observed",
            "skill_reminder_decision",
            "started",
            "task_backgrounded",
            "task_stream_linked",
            "terminal",
            "todo_snapshot_updated",
            "tool_result_batch_committed",
            "tool_result_model_visible_content",
            "tool_results_cleared",
            "user_input_prompt_requested",
            "user_input_prompt_settled",
            "user_prompt_display",
            "workflow_child_journal_replay_recorded",
            "workflow_child_lifecycle",
            "workflow_launch_reconciled",
            "workflow_run_launched",
            "workflow_script_fact",
        ]
        .into_iter()
        .collect()
    })
}

fn str_val(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn optional_text(value: Option<&Value>) -> bool {
    value.is_none() || value.is_some_and(Value::is_string)
}

fn every_obj(value: Option<&Value>, pred: impl Fn(&Map<String, Value>) -> bool) -> bool {
    let Some(Value::Array(items)) = value else {
        return false;
    };
    items.iter().all(|item| item.as_object().is_some_and(&pred))
}

/// The session a log belongs to: Muse names its parent folder after it.
#[must_use]
pub fn muse_session(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string()
}

fn known(entry: &Map<String, Value>, session: &str) -> bool {
    if let Some(retained_frame) = entry.get("retained_frame") {
        return retained_frame.as_str() == Some("session_permission_transaction")
            && entry.get("frame_schema_version").and_then(Value::as_i64) == Some(1);
    }
    let stream = entry.get("stream").and_then(Value::as_object);
    if stream.and_then(|s| s.get("kind")).and_then(Value::as_str) != Some("session")
        || stream.and_then(|s| s.get("id")).and_then(Value::as_str) != Some(session)
        || entry.get("schema_version").and_then(Value::as_i64) != Some(1)
    {
        return false;
    }
    if let Some(marker) = entry.get("retained_marker") {
        return marker.as_str() == Some("omitted_live_only");
    }
    let payload_type = str_val(entry.get("payload_type"));
    let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
        return false;
    };
    if !records_set().contains(payload_type) {
        return false;
    }
    if payload_type == "runtime.user_intent.accepted" {
        return every_obj(payload.get("model_messages"), |message| {
            every_obj(message.get("content"), |block| {
                let kind = block.get("kind").and_then(Value::as_str);
                if kind == Some("text") {
                    block.get("text").is_some_and(Value::is_string)
                } else {
                    kind == Some("asset")
                }
            })
        });
    }
    if payload_type != "runtime.session" {
        return true;
    }
    let kind = str_val(payload.get("kind"));
    if !session_kinds_set().contains(kind) {
        return false;
    }
    if kind != "run" {
        return true;
    }
    let Some(event) = payload.get("event").and_then(Value::as_object) else {
        return false;
    };
    let event_kind = str_val(event.get("kind"));
    if !run_events_set().contains(event_kind) {
        return false;
    }
    match event_kind {
        "assistant_message_committed" | "reasoning_summary_committed" => {
            event.get("text").is_some_and(Value::is_string)
        }
        "assistant_tool_calls_committed" => every_obj(event.get("tool_calls"), |call| {
            call.get("name").is_some_and(Value::is_string) && optional_text(call.get("call_id"))
        }),
        "tool_result_batch_committed" => every_obj(event.get("results"), |item| {
            item.get("text").is_some_and(Value::is_string)
                && optional_text(item.get("tool_call_id"))
        }),
        "context_compaction_installed" => event
            .get("replacement")
            .and_then(Value::as_object)
            .is_some_and(|rep| {
                rep.get("kind").and_then(Value::as_str) == Some("summary_text")
                    && rep.get("text").is_some_and(Value::is_string)
            }),
        _ => true,
    }
}

fn iso_from_micros(value: Option<&Value>) -> Option<String> {
    let micros = value?.as_f64()?;
    if !micros.is_finite() {
        return None;
    }
    let ms = (micros / 1000.0).floor() as i64;
    format_iso_ms(ms)
}

/// Extracts a user prompt from a `runtime.user_intent.accepted` record.
#[must_use]
pub fn muse_prompt(entry: &Map<String, Value>) -> Option<String> {
    if entry.get("payload_type").and_then(Value::as_str) != Some("runtime.user_intent.accepted") {
        return None;
    }
    let messages = entry
        .get("payload")
        .and_then(Value::as_object)
        .and_then(|p| p.get("model_messages"))
        .and_then(Value::as_array)?;
    let mut texts: Vec<&str> = Vec::new();
    let mut asset_count = 0usize;
    for msg in messages {
        let Some(content) = msg
            .as_object()
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            let Some(obj) = block.as_object() else {
                continue;
            };
            match obj.get("kind").and_then(Value::as_str) {
                Some("text") => {
                    let t = str_val(obj.get("text"));
                    if !is_js_blank(t) {
                        texts.push(t);
                    }
                }
                Some("asset") => {
                    asset_count += 1;
                }
                _ => {}
            }
        }
    }
    if !texts.is_empty() {
        Some(texts.join("\n\n"))
    } else if asset_count > 0 {
        let pics: Vec<String> = (1..=asset_count).map(|n| format!("[Image #{n}]")).collect();
        Some(pics.join(" "))
    } else {
        None
    }
}

fn run_event(entry: &Map<String, Value>) -> Option<&Map<String, Value>> {
    if entry.get("payload_type").and_then(Value::as_str) != Some("runtime.session") {
        return None;
    }
    let payload = entry.get("payload").and_then(Value::as_object)?;
    if payload.get("kind").and_then(Value::as_str) != Some("run") {
        return None;
    }
    payload.get("event").and_then(Value::as_object)
}

/// Unwrapped tool result text and error verdict from [`muse_result`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuseResult {
    pub text: String,
    pub error: bool,
}

/// Unwraps Muse's JSON result envelope (`{ output, exit_code }`) and harness denial/failure verdicts.
#[must_use]
pub fn muse_result(text: &str) -> MuseResult {
    if text.starts_with("tool denied:") || text.starts_with("tool failed:") {
        return MuseResult {
            text: text.to_string(),
            error: true,
        };
    }
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(text)
        && let Some(output) = parsed.get("output").and_then(Value::as_str)
    {
        let error = parsed
            .get("exit_code")
            .and_then(Value::as_f64)
            .is_some_and(|code| code != 0.0);
        return MuseResult {
            text: output.to_string(),
            error,
        };
    }
    MuseResult {
        text: text.to_string(),
        error: false,
    }
}

fn tool_part_to_value(tool: &ToolPart) -> Value {
    let mut map = Map::new();
    map.insert("kind".to_string(), Value::String("tool".to_string()));
    map.insert("name".to_string(), Value::String(tool.name.clone()));
    map.insert("summary".to_string(), Value::String(tool.summary.clone()));
    map.insert("input".to_string(), Value::String(tool.input.clone()));
    map.insert("output".to_string(), Value::String(tool.output.clone()));
    if let Some(ref r) = tool.output_ref {
        map.insert("output_ref".to_string(), Value::String(r.clone()));
    }
    if let Some(sz) = tool.output_size {
        map.insert("output_size".to_string(), Value::Number(sz.into()));
    }
    if tool.error == Some(true) {
        map.insert("error".to_string(), Value::Bool(true));
    }
    Value::Object(map)
}

fn value_to_tool_part(val: &Value) -> Option<ToolPart> {
    let obj = val.as_object()?;
    Some(ToolPart {
        name: str_val(obj.get("name")).to_string(),
        summary: str_val(obj.get("summary")).to_string(),
        input: str_val(obj.get("input")).to_string(),
        output: str_val(obj.get("output")).to_string(),
        output_ref: obj
            .get("output_ref")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        output_size: obj
            .get("output_size")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        error: obj.get("error").and_then(Value::as_bool),
        images: None,
        call_id: None,
        state: None,
        skill: None,
    })
}

/// Parses a Muse `session.jsonl` log into conversation turns.
pub fn parse_muse_transcript(
    text: &str,
    session: &str,
) -> Result<Vec<ConversationTurn>, MuseUnavailable> {
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut calls: HashMap<String, (usize, usize)> = HashMap::new();

    let push_answer = |turns: &mut Vec<ConversationTurn>,
                       ts: Option<String>,
                       parts: Vec<Value>|
     -> (usize, usize) {
        if let Some(last) = turns.last_mut()
            && last.role == TurnRole::Assistant
        {
            let base = last.parts.len();
            last.parts.extend(parts);
            if let Some(t) = ts {
                last.end_ts = Some(t);
            }
            (turns.len() - 1, base)
        } else {
            let turn_idx = turns.len();
            turns.push(ConversationTurn {
                role: TurnRole::Assistant,
                ts: ts.clone(),
                end_ts: ts,
                text_rows: None,
                parts,
            });
            (turn_idx, 0)
        }
    };

    let lines: Vec<&str> = text.split('\n').collect();
    let last_idx = lines.len().saturating_sub(1);
    for (at, line) in lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let entry = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(map)) => map,
            Ok(_) => Map::new(),
            Err(_) => {
                if at < last_idx {
                    return Err(MuseUnavailable);
                }
                continue;
            }
        };
        if !known(&entry, session) {
            return Err(MuseUnavailable);
        }
        let ts = iso_from_micros(entry.get("recorded_at"));
        if let Some(prompt) = muse_prompt(&entry) {
            let mut part = Map::new();
            part.insert("kind".to_string(), Value::String("text".to_string()));
            part.insert("text".to_string(), Value::String(prompt));
            turns.push(ConversationTurn {
                role: TurnRole::User,
                ts,
                end_ts: None,
                text_rows: None,
                parts: vec![Value::Object(part)],
            });
            continue;
        }
        let Some(event) = run_event(&entry) else {
            continue;
        };
        let event_kind = str_val(event.get("kind"));
        if event_kind == "assistant_message_committed" {
            let content = str_val(event.get("text"));
            if !is_js_blank(content) {
                let mut part = Map::new();
                part.insert("kind".to_string(), Value::String("text".to_string()));
                part.insert("text".to_string(), Value::String(content.to_string()));
                if event.get("phase").and_then(Value::as_str) == Some("commentary") {
                    part.insert("phase".to_string(), Value::String("commentary".to_string()));
                }
                push_answer(&mut turns, ts, vec![Value::Object(part)]);
            }
        } else if event_kind == "reasoning_summary_committed" {
            let content = str_val(event.get("text"));
            if !is_js_blank(content) {
                let mut part = Map::new();
                part.insert("kind".to_string(), Value::String("thinking".to_string()));
                part.insert("text".to_string(), Value::String(content.to_string()));
                push_answer(&mut turns, ts, vec![Value::Object(part)]);
            }
        } else if event_kind == "assistant_tool_calls_committed" {
            let mut parts: Vec<Value> = Vec::new();
            let mut call_offsets: Vec<(String, usize)> = Vec::new();
            if let Some(Value::Array(tool_calls)) = event.get("tool_calls") {
                for raw in tool_calls {
                    let call = raw.as_object().cloned().unwrap_or_default();
                    let raw_name = str_val(call.get("name"));
                    let name = if raw_name.is_empty() {
                        "tool"
                    } else {
                        raw_name
                    };
                    let input = match call.get("args") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => {
                            serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string())
                        }
                        None => "{}".to_string(),
                    };
                    let args = serde_json::from_str::<Value>(&input)
                        .ok()
                        .and_then(|v| v.as_object().cloned())
                        .unwrap_or_default();
                    let tool = ToolPart {
                        name: name.to_string(),
                        summary: tool_summary(name, &args),
                        input,
                        output: String::new(),
                        output_ref: None,
                        output_size: None,
                        error: None,
                        images: None,
                        call_id: None,
                        state: None,
                        skill: None,
                    };
                    let offset = parts.len();
                    parts.push(tool_part_to_value(&tool));
                    let call_id = str_val(call.get("call_id"));
                    if !call_id.is_empty() {
                        call_offsets.push((call_id.to_string(), offset));
                    }
                }
            }
            if !parts.is_empty() {
                let (turn_idx, base) = push_answer(&mut turns, ts, parts);
                for (cid, offset) in call_offsets {
                    calls.insert(cid, (turn_idx, base + offset));
                }
            }
        } else if event_kind == "tool_result_batch_committed" {
            if let Some(Value::Array(results)) = event.get("results") {
                for raw in results {
                    let item = raw.as_object().cloned().unwrap_or_default();
                    let id = str_val(item.get("tool_call_id"));
                    let loc = if let Some(&existing) = calls.get(id) {
                        existing
                    } else {
                        let fallback = ToolPart {
                            name: "Tool output".to_string(),
                            summary: String::new(),
                            input: String::new(),
                            output: String::new(),
                            output_ref: None,
                            output_size: None,
                            error: None,
                            images: None,
                            call_id: None,
                            state: None,
                            skill: None,
                        };
                        push_answer(&mut turns, ts.clone(), vec![tool_part_to_value(&fallback)])
                    };
                    if let Some(slot) = turns.get_mut(loc.0).and_then(|t| t.parts.get_mut(loc.1))
                        && let Some(mut tool) = value_to_tool_part(slot)
                    {
                        let res = muse_result(str_val(item.get("text")));
                        trim_output(&mut tool, &res.text, id, None);
                        if id.is_empty() {
                            tool.output_ref = None;
                            tool.output_size = None;
                        }
                        if res.error {
                            tool.error = Some(true);
                        }
                        *slot = tool_part_to_value(&tool);
                    }
                }
            }
        } else if event_kind == "terminal"
            && event.get("terminal").and_then(Value::as_str) == Some("completed")
        {
            if let Some(last) = turns.last_mut()
                && last.role == TurnRole::Assistant
                && let Some(part) = last.parts.last_mut().and_then(Value::as_object_mut)
                && part.get("kind").and_then(Value::as_str) == Some("text")
                && !part.contains_key("phase")
            {
                part.insert(
                    "phase".to_string(),
                    Value::String("final_answer".to_string()),
                );
            }
        } else if event_kind == "context_compaction_installed"
            && let Some(replacement) = event.get("replacement").and_then(Value::as_object)
            && replacement.get("kind").and_then(Value::as_str) == Some("summary_text")
        {
            let summary = str_val(replacement.get("text"));
            if !is_js_blank(summary) {
                let mut part = Map::new();
                part.insert("kind".to_string(), Value::String("compact".to_string()));
                part.insert("text".to_string(), Value::String(summary.to_string()));
                turns.push(ConversationTurn {
                    role: TurnRole::User,
                    ts,
                    end_ts: None,
                    text_rows: None,
                    parts: vec![Value::Object(part)],
                });
            }
        }
    }

    Ok(turns)
}

/// Scans a Muse log for the latest `run.model.configured` or `model_completed` model name.
#[must_use]
pub fn muse_model(text: &str, mut model: Option<String>) -> Option<String> {
    for line in text.split('\n') {
        if !line.contains("\"run.model.configured\"") && !line.contains("\"model_completed\"") {
            continue;
        }
        let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let named =
            if entry.get("payload_type").and_then(Value::as_str) == Some("run.model.configured") {
                str_val(
                    entry
                        .get("payload")
                        .and_then(Value::as_object)
                        .and_then(|p| p.get("record"))
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("model_id")),
                )
            } else if let Some(event) = run_event(&entry)
                && event.get("kind").and_then(Value::as_str) == Some("model_completed")
            {
                str_val(event.get("model"))
            } else {
                ""
            };
        if !named.is_empty() {
            model = Some(named.to_string());
        }
    }
    model
}

/// Streams a bound Muse session log in 1 MiB chunks to look up a tool call's full unwrapped output.
#[must_use]
pub fn muse_tool_output(path: &Path, ref_id: &str) -> Option<String> {
    let id_json = serde_json::to_string(ref_id).ok()?;
    let session = muse_session(path);
    let mut file = open_bound(path).ok()?;
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let got = file.read(&mut chunk).ok()?;
        if got == 0 {
            break;
        }
        carry.extend_from_slice(&chunk[..got]);
        let Some(last_nl) = carry.iter().rposition(|&b| b == b'\n') else {
            continue;
        };
        let end = last_nl + 1;
        let segment = String::from_utf8_lossy(&carry[..end]);
        for line in segment.split('\n') {
            if !line.contains(&id_json) || !line.contains("\"tool_result_batch_committed\"") {
                continue;
            }
            let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let stream_id = entry
                .get("stream")
                .and_then(Value::as_object)
                .and_then(|s| s.get("id"))
                .and_then(Value::as_str);
            if stream_id != Some(session.as_str()) {
                continue;
            }
            let Some(event) = run_event(&entry) else {
                continue;
            };
            let Some(Value::Array(results)) = event.get("results") else {
                continue;
            };
            for item in results {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                if obj.get("tool_call_id").and_then(Value::as_str) == Some(ref_id) {
                    return Some(muse_result(str_val(obj.get("text"))).text);
                }
            }
        }
        carry.drain(..end);
    }
    None
}
