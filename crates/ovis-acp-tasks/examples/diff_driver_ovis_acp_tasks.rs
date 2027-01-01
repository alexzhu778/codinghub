//! NDJSON stdin/stdout differential test driver for `ovis-acp-tasks`.
//!
//! Reads one JSON command per line from stdin and writes one JSON result per line to stdout.
//! Covers `question_form`, `questions`, `agent_tasks` (`is_task_agent`, `list_only_agent`,
//! `holds_task_turn`, `read_task_line`, `task_count`, `agy_tasks`), and `background_agent`
//! (`handle_background_agent_request`).

use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_acp_tasks::acp::question_form::{QuestionAudience, has_question_forms, question_form};
use ovis_acp_tasks::acp::questions::{
    AnswerOutcome, KeeperQuestions, QuestionInput, QuestionOutcome, QuestionReply,
    QuestionRespondResult, respond_with,
};
use ovis_acp_tasks::{
    BackgroundAgentDeps, BackgroundAgentRequest, OpencodeAgentDetailResult, OpencodeDetailRefusal,
    OpencodeSessionInfo, PaneLookupError, Row, handle_background_agent_request, holds_task_turn,
    is_task_agent, list_only_agent,
};
use ovis_claude_subagents::{
    BackgroundAgentDetailResult, DetailRefusal, HerdrPane, PaneSessionInfo,
};
use ovis_conversation_and_ledgers::agent_task_lines::{
    NonPiTaskAgent, START_SLACK_MS, SessionTasks, agy_tasks, read_task_line, task_count,
};
use serde_json::{Map, Value, json};

fn audience_str(a: QuestionAudience) -> &'static str {
    match a {
        QuestionAudience::Person => "person",
        QuestionAudience::Parent => "parent",
    }
}

fn outcome_str(o: QuestionOutcome) -> &'static str {
    match o {
        QuestionOutcome::Answered => "answered",
        QuestionOutcome::Cancelled => "cancelled",
    }
}

fn respond_result_str(r: QuestionRespondResult) -> &'static str {
    match r {
        QuestionRespondResult::Answered => "answered",
        QuestionRespondResult::Changed => "changed",
        QuestionRespondResult::Invalid => "invalid",
    }
}

fn handle_has_question_forms(req: &Map<String, Value>) -> Value {
    let harness = req.get("harness").and_then(Value::as_str).unwrap_or("");
    json!({ "ok": has_question_forms(harness) })
}

fn handle_question_form(req: &Map<String, Value>) -> Value {
    let harness = req.get("harness").and_then(Value::as_str).unwrap_or("");
    let params = req
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match question_form(harness, &params) {
        None => json!({ "form": Value::Null }),
        Some(f) => {
            let fields: Vec<Value> = f
                .fields
                .into_iter()
                .map(|field| {
                    let choices: Vec<Value> = field
                        .choices
                        .into_iter()
                        .map(|c| {
                            let mut cm = Map::new();
                            cm.insert("value".to_owned(), Value::String(c.value));
                            cm.insert("label".to_owned(), Value::String(c.label));
                            cm.insert(
                                "description".to_owned(),
                                c.description.map_or(Value::Null, Value::String),
                            );
                            Value::Object(cm)
                        })
                        .collect();
                    let mut m = Map::new();
                    m.insert("key".to_owned(), Value::String(field.key));
                    m.insert("prompt".to_owned(), Value::String(field.prompt));
                    m.insert("choices".to_owned(), Value::Array(choices));
                    m.insert("multiple".to_owned(), Value::Bool(field.multiple));
                    m.insert(
                        "custom".to_owned(),
                        field.custom.map_or(Value::Null, Value::String),
                    );
                    m.insert("optional".to_owned(), Value::Bool(field.optional));
                    Value::Object(m)
                })
                .collect();
            json!({
                "form": {
                    "audience": audience_str(f.audience),
                    "fields": fields,
                }
            })
        }
    }
}

fn handle_questions_seq(req: &Map<String, Value>) -> Value {
    let mut now_ms = req
        .get("initialNow")
        .and_then(Value::as_i64)
        .unwrap_or(1_700_000_000_000);
    let mut kq = KeeperQuestions::new();
    let steps = req
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut results = Vec::with_capacity(steps.len());
    for step in steps {
        let Some(obj) = step.as_object() else {
            results.push(json!({ "error": "invalid_step" }));
            continue;
        };
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let res = match kind {
            "set_now" => {
                now_ms = obj.get("now").and_then(Value::as_i64).unwrap_or(now_ms);
                json!({ "now": now_ms })
            }
            "add" => {
                let harness = obj.get("harness").and_then(Value::as_str).unwrap_or("");
                let seq = obj.get("seq").and_then(Value::as_u64).unwrap_or(1);
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let live = obj.get("live").and_then(Value::as_bool).unwrap_or(true);
                let ts = obj.get("ts").and_then(Value::as_i64).or(Some(now_ms));
                let params = obj
                    .get("params")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let row = Row {
                    seq,
                    dir: "from-agent".to_owned(),
                    ts,
                    client: None,
                    raw: obj
                        .get("raw")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_else(|| Value::Object(params.clone()).to_string()),
                };
                kq.add(harness, &row, id, &params, live, now_ms);
                json!({ "added": true })
            }
            "handoff" => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let changed = kq.handoff(id, now_ms);
                json!({ "changed": changed })
            }
            "remove" => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let outcome = match obj.get("outcome").and_then(Value::as_str) {
                    Some("answered") => Some(QuestionOutcome::Answered),
                    Some("cancelled") => Some(QuestionOutcome::Cancelled),
                    _ => None,
                };
                kq.remove(id, outcome);
                json!({ "removed": true })
            }
            "clear" => {
                kq.clear();
                json!({ "cleared": true })
            }
            "respond" => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let mode = obj.get("mode").and_then(Value::as_str);
                let indices: Vec<usize> = obj
                    .get("indices")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_u64)
                            .map(|v| v as usize)
                            .collect()
                    })
                    .unwrap_or_default();
                let text = obj.get("text").and_then(Value::as_str).map(str::to_owned);
                let mut sent: Option<Value> = None;
                let r = respond_with(
                    &mut kq,
                    id,
                    mode,
                    &QuestionInput { indices, text },
                    now_ms,
                    |req_id, reply, req_mode| {
                        sent = Some(match reply {
                            QuestionReply::Cancel => json!({
                                "id": req_id,
                                "action": "cancel",
                                "mode": req_mode,
                            }),
                            QuestionReply::Accept { content } => json!({
                                "id": req_id,
                                "action": "accept",
                                "content": content,
                                "mode": req_mode,
                            }),
                        });
                        AnswerOutcome::Won
                    },
                );
                json!({
                    "result": respond_result_str(r),
                    "sent": sent,
                })
            }
            "current" => match kq.current(now_ms) {
                None => json!({ "current": Value::Null }),
                Some(c) => json!({
                    "current": {
                        "id": c.id,
                        "parent": c.parent,
                        "message": c.message,
                        "fieldKey": c.field.as_ref().map(|f| f.key.clone()),
                        "fieldPrompt": c.field.as_ref().map(|f| f.prompt.clone()),
                    }
                }),
            },
            "outcome" => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("");
                json!({ "outcome": kq.outcome(id).map(outcome_str) })
            }
            _ => json!({ "error": "unknown_step" }),
        };
        results.push(res);
    }
    json!({ "results": results })
}

fn handle_task_agent_predicates(req: &Map<String, Value>) -> Value {
    let agent = req.get("agent").and_then(Value::as_str);
    json!({
        "isTaskAgent": is_task_agent(agent),
        "listOnlyAgent": list_only_agent(agent),
        "holdsTaskTurn": holds_task_turn(agent),
    })
}

fn handle_read_task_lines(req: &Map<String, Value>) -> Value {
    let agent = match req.get("agent").and_then(Value::as_str) {
        Some("grok") => NonPiTaskAgent::Grok,
        Some("agy") => NonPiTaskAgent::Agy,
        Some("kimi") => NonPiTaskAgent::Kimi,
        _ => return json!({ "error": "unsupported_agent" }),
    };
    let now_ms = req
        .get("nowMs")
        .and_then(Value::as_i64)
        .unwrap_or(1_794_196_800_000);
    let started = req.get("started").and_then(Value::as_i64);
    let slack = req
        .get("slack")
        .and_then(Value::as_i64)
        .unwrap_or(START_SLACK_MS);
    let mut state = SessionTasks::default();
    if let Some(lines) = req.get("lines").and_then(Value::as_array) {
        for line in lines {
            if let Some(s) = line.as_str() {
                read_task_line(agent, &mut state, s);
            }
        }
    }
    let tc = task_count(&state, started, now_ms, slack);
    let tasks = if agent == NonPiTaskAgent::Agy {
        Some(
            agy_tasks(&state, started, now_ms, slack)
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "title": t.title,
                        "status": t.status,
                    })
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    json!({
        "running": tc.running,
        "turnRunning": tc.turn_running,
        "promptAt": tc.prompt_at,
        "capped": tc.capped,
        "agyTasks": tasks,
    })
}

struct MockBgDeps {
    pane: Option<HerdrPane>,
    has_session: bool,
    now_ms: i64,
}

impl BackgroundAgentDeps for MockBgDeps {
    fn pane_get(&mut self, pane_id: &str) -> Result<HerdrPane, PaneLookupError> {
        match &self.pane {
            Some(p) if p.pane_id == pane_id => Ok(p.clone()),
            _ => Err(PaneLookupError::not_found(pane_id)),
        }
    }

    fn ensure_claude(&mut self, _pane: &HerdrPane) {}

    fn claude_session_of(&self, _pane_id: &str) -> Option<PaneSessionInfo> {
        if self.has_session {
            Some(PaneSessionInfo {
                path: "/nonexistent/session.jsonl".to_owned(),
                live: true,
                started_at: None,
                read: 0,
            })
        } else {
            None
        }
    }

    fn has_opencode(&self) -> bool {
        false
    }

    fn opencode_session_of(&self, _pane_id: &str) -> Option<OpencodeSessionInfo> {
        None
    }

    fn read_opencode_detail(
        &mut self,
        _store: &Path,
        _session: &str,
        _agent_id: &str,
    ) -> OpencodeAgentDetailResult {
        OpencodeAgentDetailResult::Refusal(OpencodeDetailRefusal::NotFound)
    }

    fn read_claude_detail(
        &mut self,
        _parent_path: &Path,
        _agent_id: &str,
    ) -> BackgroundAgentDetailResult {
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound,
        }
    }

    fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

fn handle_background_agent(req: &Map<String, Value>) -> Value {
    let method = req
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("GET")
        .to_owned();
    let pane_id = req.get("paneId").and_then(Value::as_str).map(str::to_owned);
    let agent_id = req
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let pane = req
        .get("pane")
        .and_then(Value::as_object)
        .map(|o| HerdrPane {
            pane_id: o
                .get("paneId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            agent: o.get("agent").and_then(Value::as_str).map(str::to_owned),
            cwd: None,
            agent_session: None,
        });
    let has_session = req
        .get("hasSession")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let now_ms = req
        .get("nowMs")
        .and_then(Value::as_i64)
        .unwrap_or(1_760_000_000_000);

    let mut deps = MockBgDeps {
        pane,
        has_session,
        now_ms,
    };
    let res = handle_background_agent_request(
        &BackgroundAgentRequest {
            method,
            pane_id,
            agent_id,
        },
        &mut deps,
    );
    json!({
        "status": res.status,
        "error": res.error_code(),
    })
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(req)) => {
                let op = req.get("op").and_then(Value::as_str).unwrap_or("");
                match op {
                    "has_question_forms" => handle_has_question_forms(&req),
                    "question_form" => handle_question_form(&req),
                    "questions_seq" => handle_questions_seq(&req),
                    "task_agent_predicates" => handle_task_agent_predicates(&req),
                    "read_task_lines" => handle_read_task_lines(&req),
                    "background_agent_req" => handle_background_agent(&req),
                    _ => json!({ "error": format!("unknown op: {op}") }),
                }
            }
            _ => json!({ "error": "invalid_json" }),
        };
        if writeln!(out, "{resp}").is_err() {
            break;
        }
    }
    let _ = out.flush();
}
