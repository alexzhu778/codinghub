//! NDJSON stdin/stdout differential test driver for `ovis-opencode-runtime`.

use std::collections::BTreeMap;
use std::io::{self, BufRead as _, Write as _};
use std::path::Path;

use ovis_opencode_runtime::{
    InMemoryMessageRow, InMemoryOpenCodeStore, InMemorySessionRow, ProcessProbe,
    ProcessProbeStatus, child_detail, filter_question_forms, opencode_auth_header,
    opencode_flag_version, opencode_permissions_read, opencode_state_dir, parse_opencode_catalog,
    parse_opencode_event, parse_pending_permissions, read_opencode_service, read_subagents,
};
use serde::Deserialize;
use serde_json::{Value, json};

struct SingleAliveProbe(u64);

impl ProcessProbe for SingleAliveProbe {
    fn probe_pid(&self, pid: u64) -> ProcessProbeStatus {
        if pid == self.0 {
            ProcessProbeStatus::Alive
        } else {
            ProcessProbeStatus::Dead
        }
    }
}

#[derive(Deserialize)]
struct SessionInput {
    id: String,
    parent_id: Option<String>,
    title: Option<String>,
    agent: Option<String>,
    model: Option<String>,
    revert: Option<String>,
    time_created: i64,
    time_updated: i64,
    time_archived: Option<i64>,
}

#[derive(Deserialize)]
struct MessageInput {
    id: String,
    session_id: String,
    #[serde(rename = "type")]
    msg_type: String,
    seq: i64,
    time_created: i64,
    time_updated: i64,
    data: String,
}

fn build_store(sessions: Vec<SessionInput>, messages: Vec<MessageInput>) -> InMemoryOpenCodeStore {
    let mut store = InMemoryOpenCodeStore::new();
    for s in sessions {
        store.insert_session(InMemorySessionRow {
            rowid: 0,
            id: s.id,
            parent_id: s.parent_id,
            title: s.title,
            agent: s.agent,
            model: s.model,
            revert: s.revert,
            time_created: s.time_created,
            time_updated: s.time_updated,
            time_archived: s.time_archived,
        });
    }
    for m in messages {
        store.insert_message(InMemoryMessageRow {
            id: m.id,
            session_id: m.session_id,
            msg_type: m.msg_type,
            seq: m.seq,
            time_created: m.time_created,
            time_updated: m.time_updated,
            data: m.data,
        });
    }
    store
}

fn handle_request(req: Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "state_dir" => {
            let env: BTreeMap<String, String> = req
                .get("env")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let home = req.get("home").and_then(Value::as_str).unwrap_or("");
            let path = opencode_state_dir(&env, Path::new(home));
            json!({ "path": path.to_string_lossy() })
        }
        "auth_header" => {
            let password = req.get("password").and_then(Value::as_str).unwrap_or("");
            json!({ "header": opencode_auth_header(password) })
        }
        "flag_version" => {
            let argv: Vec<String> = req
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!({ "version": opencode_flag_version(&argv) })
        }
        "permissions_read" => {
            let version = req.get("version").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": opencode_permissions_read(version) })
        }
        "parse_event" => {
            let block = req.get("block").and_then(Value::as_str).unwrap_or("");
            json!({ "event": parse_opencode_event(block) })
        }
        "read_service_file" => {
            let state_dir = req.get("stateDir").and_then(Value::as_str).unwrap_or("");
            let alive_pid = req.get("alivePid").and_then(Value::as_u64).unwrap_or(0);
            let probe = SingleAliveProbe(alive_pid);
            let cfg = read_opencode_service(Path::new(state_dir), &probe);
            json!({ "config": cfg })
        }
        "filter_forms" => {
            let body = req.get("body").cloned().unwrap_or(Value::Null);
            let session_id = req.get("sessionID").and_then(Value::as_str).unwrap_or("");
            json!({ "forms": filter_question_forms(&body, session_id) })
        }
        "parse_catalog" => {
            let cmd = req.get("commandBody").cloned().unwrap_or(Value::Null);
            let skill = req.get("skillBody").cloned().unwrap_or(Value::Null);
            let dir = req.get("directory").and_then(Value::as_str).unwrap_or("");
            json!({ "catalog": parse_opencode_catalog(&cmd, &skill, dir) })
        }
        "parse_permissions" => {
            let body = req.get("body").cloned().unwrap_or(Value::Null);
            let session_id = req.get("sessionID").and_then(Value::as_str).unwrap_or("");
            json!({ "requests": parse_pending_permissions(&body, session_id) })
        }
        "subagent_state" => {
            let sessions: Vec<SessionInput> = req
                .get("sessions")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let messages: Vec<MessageInput> = req
                .get("messages")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let parent_id = req.get("parentId").and_then(Value::as_str).unwrap_or("");
            let live = req.get("live").and_then(Value::as_bool).unwrap_or(true);
            let now = req.get("now").and_then(Value::as_i64).unwrap_or(0);
            let service_start = req.get("serviceStart").and_then(Value::as_i64);
            let detail = req.get("detail").and_then(Value::as_bool).unwrap_or(true);
            let parent_ends = req
                .get("parentEnds")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let store = build_store(sessions, messages);
            match read_subagents(
                &store,
                parent_id,
                live,
                now,
                service_start,
                detail,
                parent_ends,
            ) {
                Ok(state) => json!({ "state": state }),
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        "agent_detail" => {
            let sessions: Vec<SessionInput> = req
                .get("sessions")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let messages: Vec<MessageInput> = req
                .get("messages")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let session_id = req.get("sessionId").and_then(Value::as_str).unwrap_or("");
            let child_id = req.get("childId").and_then(Value::as_str).unwrap_or("");
            let store = build_store(sessions, messages);
            match child_detail(&store, session_id, child_id) {
                Ok(result) => json!({ "result": result }),
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        other => json!({ "error": format!("unknown op: {other}") }),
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
            Ok(req) => handle_request(req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
    }
    out.flush()?;
    Ok(())
}
