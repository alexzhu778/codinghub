use std::cell::RefCell;
use std::io::{self, BufRead, Write};
use std::rc::Rc;

use ovis_acp_protocol::{
    approval, choices, listed_models, model_selects, parse_line, select_option, AcpApproval,
    AnnouncedToolCall, AnswerHandle, AnswerOutcome, AnswerStart, CallStatus, KeeperAnswers,
    KeeperError, KeeperRequests, RequestOutcome, RequestStart, Row, SubmitOutcome,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

#[derive(Debug, Deserialize)]
struct SequenceBatch {
    ops: Vec<Op>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Op {
    ParseLine {
        line: String,
    },
    Approval {
        row: Row,
        keeper_id: String,
        params: Map<String, Value>,
        announced: Option<AnnouncedToolCall>,
    },
    Choices {
        options: Value,
    },
    SelectOption {
        value: Value,
    },
    ModelSelects {
        config_options: Option<Vec<Value>>,
    },
    ListedModels {
        models: Option<Vec<Value>>,
    },
    AnsAnswer {
        id: String,
        option_id: String,
        asked: Option<AcpApproval>,
        assign_by: Option<String>,
    },
    AnsAcknowledge {
        id: String,
        by: Option<String>,
        option_id: Option<String>,
    },
    AnsDropped {
        id: String,
        by: Option<String>,
        answering: bool,
    },
    AnsClose,
    ReqSubmit {
        session_id: String,
        prompt: Vec<Map<String, Value>>,
        expected_mode: Option<String>,
    },
    ReqRequest {
        method: String,
        params: Value,
        aborted: bool,
    },
    ReqDelivered {
        key: Value,
    },
    ReqAnswered {
        message: Map<String, Value>,
    },
    ReqAbort {
        id: u64,
    },
    ReqDropped,
    Advance {
        delta_ms: i64,
    },
}

fn err_json(err: &KeeperError) -> Value {
    match err {
        KeeperError::Request { code, message } => json!({
            "kind": "request_error",
            "code": code,
            "message": message,
        }),
        KeeperError::Disconnected => json!({
            "kind": "disconnected",
            "message": err.to_string(),
        }),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.trim().is_empty() {
            continue;
        }
        let batch: SequenceBatch = serde_json::from_str(&line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

        let mut answers = KeeperAnswers::new();
        let mut answer_handles: Vec<Option<AnswerHandle>> = Vec::new();
        let written: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
        let written_cb = Rc::clone(&written);
        let mut reqs = KeeperRequests::new(move |msg| {
            written_cb.borrow_mut().push(msg);
        });
        let mut req_ids: Vec<u64> = Vec::new();
        let mut now_ms: i64 = 0;

        for op in batch.ops {
            written.borrow_mut().clear();
            let ret: Value = match op {
                Op::ParseLine { line } => json!(parse_line(&line)),
                Op::Approval {
                    row,
                    keeper_id,
                    params,
                    announced,
                } => json!(approval(&row, &keeper_id, &params, announced.as_ref())),
                Op::Choices { options } => json!(choices(&options)),
                Op::SelectOption { value } => json!(select_option(&value)),
                Op::ModelSelects { config_options } => {
                    json!(model_selects(config_options.as_deref()))
                }
                Op::ListedModels { models } => json!(listed_models(models.as_deref())),
                Op::AnsAnswer {
                    id,
                    option_id,
                    asked,
                    assign_by,
                } => {
                    let start =
                        answers.answer(&id, &option_id, asked.as_ref(), now_ms, |_asked, by| {
                            *by = assign_by;
                        });
                    match start {
                        AnswerStart::Immediate(outcome) => {
                            answer_handles.push(None);
                            json!({ "kind": "immediate", "outcome": outcome })
                        }
                        AnswerStart::Pending(h) => {
                            answer_handles.push(Some(h));
                            json!({ "kind": "pending" })
                        }
                    }
                }
                Op::AnsAcknowledge { id, by, option_id } => {
                    answers.acknowledge(&id, by.as_deref(), option_id.as_deref());
                    Value::Null
                }
                Op::AnsDropped { id, by, answering } => {
                    answers.dropped(&id, by.as_deref(), answering);
                    Value::Null
                }
                Op::AnsClose => {
                    answers.close();
                    Value::Null
                }
                Op::ReqSubmit {
                    session_id,
                    prompt,
                    expected_mode,
                } => {
                    let id = reqs.submit(&session_id, &prompt, expected_mode.as_deref(), now_ms);
                    req_ids.push(id);
                    json!({ "id": id })
                }
                Op::ReqRequest {
                    method,
                    params,
                    aborted,
                } => match reqs.request(&method, params, aborted) {
                    RequestStart::Pending(id) => {
                        req_ids.push(id);
                        json!({ "kind": "pending", "id": id })
                    }
                    RequestStart::ImmediateErr(e) => {
                        json!({ "kind": "error", "error": err_json(&e) })
                    }
                },
                Op::ReqDelivered { key } => {
                    reqs.delivered(&key);
                    Value::Null
                }
                Op::ReqAnswered { message } => {
                    reqs.answered(&message);
                    Value::Null
                }
                Op::ReqAbort { id } => {
                    reqs.abort(id);
                    Value::Null
                }
                Op::ReqDropped => {
                    reqs.dropped();
                    Value::Null
                }
                Op::Advance { delta_ms } => {
                    now_ms += delta_ms;
                    answers.tick(now_ms);
                    reqs.tick(now_ms);
                    json!(now_ms)
                }
            };

            let ans_outcomes: Vec<Option<AnswerOutcome>> = answer_handles
                .iter()
                .map(|opt| opt.and_then(|h| answers.outcome(h)))
                .collect();
            let req_statuses: Vec<Value> = req_ids
                .iter()
                .map(|&id| match reqs.status(id) {
                    CallStatus::Pending => json!({ "state": "pending" }),
                    CallStatus::Submit(SubmitOutcome::Delivered) => {
                        json!({ "state": "delivered" })
                    }
                    CallStatus::Submit(SubmitOutcome::Err(e)) => {
                        json!({ "state": "err", "error": err_json(&e) })
                    }
                    CallStatus::Request(RequestOutcome::Ok(v)) => {
                        json!({ "state": "ok", "result": v })
                    }
                    CallStatus::Request(RequestOutcome::Err(e)) => {
                        json!({ "state": "err", "error": err_json(&e) })
                    }
                })
                .collect();

            let step = json!({
                "ret": ret,
                "written": *written.borrow(),
                "ans_outcomes": ans_outcomes,
                "ans_pending": answers.pending_count(),
                "req_statuses": req_statuses,
                "req_in_flight": reqs.in_flight_count(),
                "req_receipts": reqs.receipts_count(),
            });
            serde_json::to_writer(&mut out, &step).map_err(io::Error::other)?;
            out.write_all(b"\n")?;
        }
        out.flush()?;
    }
    Ok(())
}
