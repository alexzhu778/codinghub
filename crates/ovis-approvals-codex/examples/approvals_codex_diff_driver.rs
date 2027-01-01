use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use ovis_approvals_codex::{
    codex_answer, codex_card, codex_decision, codex_resume_argv, launcher_script, private_chain,
    server_args, shell_script, supports_codex_server, FileChange, FolderStat,
};
use ovis_approvals_hub::{ApprovalDecision, ApprovalRequest};
use serde_json::{json, Value};

fn decision_to_str(d: ApprovalDecision) -> &'static str {
    match d {
        ApprovalDecision::Allow => "allow",
        ApprovalDecision::Deny => "deny",
    }
}

fn str_to_decision(s: &str) -> ApprovalDecision {
    if s == "allow" {
        ApprovalDecision::Allow
    } else {
        ApprovalDecision::Deny
    }
}

fn card_to_json(card: Option<ApprovalRequest>) -> Value {
    match card {
        None => Value::Null,
        Some(c) => serde_json::to_value(c).unwrap_or(Value::Null),
    }
}

fn parse_string_vec(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_changes(v: Option<&Value>) -> Option<HashMap<String, Vec<FileChange>>> {
    let obj = v?.as_object()?;
    let mut map = HashMap::new();
    for (k, list) in obj {
        let mut items = Vec::new();
        if let Some(arr) = list.as_array() {
            for entry in arr {
                let path = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let kind = entry
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let diff = entry
                    .get("diff")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let move_path = entry
                    .get("movePath")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                items.push(FileChange {
                    path,
                    kind,
                    diff,
                    move_path,
                });
            }
        }
        map.insert(k.clone(), items);
    }
    Some(map)
}

fn handle(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "supports_codex_server" => {
            let version = req.get("version").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": supports_codex_server(version) })
        }
        "shell_script" => {
            let command = req.get("command").and_then(Value::as_str).unwrap_or("");
            json!({ "script": shell_script(command) })
        }
        "codex_card" => {
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let params = req.get("params").unwrap_or(&Value::Null);
            let changes = parse_changes(req.get("changes"));
            let card = codex_card(method, params, changes.as_ref());
            json!({ "card": card_to_json(card) })
        }
        "codex_answer" => {
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            let params = req.get("params").unwrap_or(&Value::Null);
            let decision = str_to_decision(
                req.get("decision")
                    .and_then(Value::as_str)
                    .unwrap_or("deny"),
            );
            let ans = codex_answer(method, params, decision);
            json!({ "answer": ans.map(Value::Object).unwrap_or(Value::Null) })
        }
        "codex_decision" => {
            let label = req.get("label").and_then(Value::as_str).unwrap_or("");
            let dec = codex_decision(label).map(decision_to_str);
            json!({ "decision": dec })
        }
        "server_args" => {
            let args = req.get("args").map(parse_string_vec).unwrap_or_default();
            let res = server_args(&args).map(|s| {
                json!({
                    "server": s.server,
                    "tui": s.tui,
                })
            });
            json!({ "result": res })
        }
        "codex_resume_argv" => {
            let argv = req.get("argv").map(parse_string_vec).unwrap_or_default();
            let thread = req.get("thread").and_then(Value::as_str).unwrap_or("");
            let res = codex_resume_argv(&argv, thread);
            json!({ "result": res })
        }
        "launcher_script" => {
            let dir = req.get("dir").and_then(Value::as_str).unwrap_or("");
            let server = req.get("server").map(parse_string_vec).unwrap_or_default();
            let tui = req.get("tui").map(parse_string_vec).unwrap_or_default();
            let plain = req.get("plain").map(parse_string_vec).unwrap_or_default();
            match launcher_script(dir, &server, &tui, &plain) {
                Ok(script) => json!({ "script": script }),
                Err(err) => json!({ "error": err.to_string() }),
            }
        }
        "private_chain" => {
            let folders: Vec<FolderStat> = req
                .get("folders")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|f| FolderStat {
                            uid: f.get("uid").and_then(Value::as_u64).unwrap_or(0) as u32,
                            mode: f.get("mode").and_then(Value::as_u64).unwrap_or(0) as u32,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let uid = req.get("uid").and_then(Value::as_u64).map(|u| u as u32);
            json!({ "ok": private_chain(&folders, uid) })
        }
        _ => json!({ "error": format!("unknown op: {op}") }),
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                writeln!(out, "{}", json!({ "error": e.to_string() }))?;
                out.flush()?;
                continue;
            }
        };
        let resp = handle(&req);
        writeln!(out, "{resp}")?;
        out.flush()?;
    }
    Ok(())
}
