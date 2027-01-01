//! NDJSON stdin/stdout differential test driver for `ovis-pi-omp-stores`.
//! Covers all 5 ported modules: `pi`, `pi_ask_bridge`, `pi_subagents`, `omp`, `omp_process`.

use std::io::{self, BufRead, Write};

use ovis_file_reader::user_home::ProcessEnv;
use ovis_pi_omp_stores::omp::{
    is_omp_helper, is_omp_process, omp_agent_dir, omp_config_dir, omp_launch, omp_launch_dir,
    omp_store_layout,
};
use ovis_pi_omp_stores::omp_process::omp_routing_environ;
use ovis_pi_omp_stores::pi::{is_pi_process, pi_unwritten_header_id};
use ovis_pi_omp_stores::pi_ask_bridge::{BoundPiAskFlow, PiAskDraftStore};
use ovis_pi_omp_stores::pi_subagents::pi_subagent_runs_dir;
use serde_json::{Value, json};

fn str_vec(val: &Value) -> Vec<String> {
    val.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn opt_str_vec(val: &Value) -> Option<Vec<String>> {
    if val.is_null() {
        None
    } else {
        Some(str_vec(val))
    }
}

fn handle(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "is_pi_process" => {
            let argv = str_vec(&req["argv"]);
            json!({ "ok": true, "result": is_pi_process(&argv) })
        }
        "pi_unwritten_header_id" => {
            let path = req["path"].as_str().unwrap_or("");
            json!({ "ok": true, "result": pi_unwritten_header_id(path) })
        }
        "pi_ask_user_prompt" => {
            let pane_id = req["paneId"].as_str().unwrap_or("");
            let transcript = req["transcript"].as_str().unwrap_or("");
            match serde_json::from_value::<BoundPiAskFlow>(req["bound"].clone()) {
                Ok(bound) => {
                    let mut store = PiAskDraftStore::new();
                    let (parsed, _form) = store.pi_ask_user_prompt(pane_id, transcript, &bound);
                    let option_labels: Vec<String> = parsed
                        .prompt
                        .options
                        .iter()
                        .map(|o| o.label.clone())
                        .collect();
                    json!({
                        "ok": true,
                        "result": {
                            "agent": parsed.prompt.agent,
                            "title": parsed.prompt.title,
                            "optionLabels": option_labels,
                        }
                    })
                }
                Err(err) => json!({ "ok": false, "error": err.to_string() }),
            }
        }
        "pi_subagent_runs_dir" => {
            let environ = opt_str_vec(&req["environ"]);
            let cwd = req["cwd"].as_str().unwrap_or("");
            let platform = req["platform"].as_str().unwrap_or("linux");
            let uid = req["uid"].as_u64().map(|v| v as u32);
            let tmpdir = req["tmpdir"].as_str().unwrap_or("/tmp");
            let res =
                pi_subagent_runs_dir(environ.as_deref(), &ProcessEnv, cwd, platform, uid, tmpdir);
            json!({ "ok": true, "result": res })
        }
        "is_omp_process" => {
            let argv = str_vec(&req["argv"]);
            json!({ "ok": true, "result": is_omp_process(&argv) })
        }
        "is_omp_helper" => {
            let argv = str_vec(&req["argv"]);
            json!({ "ok": true, "result": is_omp_helper(&argv) })
        }
        "omp_launch" => {
            let argv = str_vec(&req["argv"]);
            let res = omp_launch(&argv).map(|l| {
                json!({
                    "cwd": l.cwd,
                    "sessionDir": l.session_dir,
                    "profile": l.profile,
                    "extensions": l.extensions,
                    "noExtensions": l.no_extensions,
                })
            });
            json!({ "ok": true, "result": res })
        }
        "omp_agent_dir" => {
            let argv = str_vec(&req["argv"]);
            let environ = opt_str_vec(&req["environ"]);
            let home = req["home"].as_str().unwrap_or("");
            json!({ "ok": true, "result": omp_agent_dir(&argv, environ.as_deref(), home) })
        }
        "omp_config_dir" => {
            let argv = str_vec(&req["argv"]);
            let environ = opt_str_vec(&req["environ"]);
            let home = req["home"].as_str().unwrap_or("");
            json!({ "ok": true, "result": omp_config_dir(&argv, environ.as_deref(), home) })
        }
        "omp_launch_dir" => {
            let argv = str_vec(&req["argv"]);
            let platform = req["platform"].as_str().unwrap_or("linux");
            json!({ "ok": true, "result": omp_launch_dir(&argv, platform) })
        }
        "omp_store_layout" => {
            let argv = str_vec(&req["argv"]);
            let environ = opt_str_vec(&req["environ"]);
            let platform = req["platform"].as_str().unwrap_or("linux");
            let home = req["home"].as_str();
            let res = omp_store_layout(&argv, environ.as_deref(), platform, home).map(|l| {
                json!({
                    "sessions": l.sessions,
                    "terminalSessions": l.terminal_sessions,
                    "depth": l.depth,
                })
            });
            json!({ "ok": true, "result": res })
        }
        "omp_routing_environ" => {
            let environ = opt_str_vec(&req["environ"]);
            json!({ "ok": true, "result": omp_routing_environ(environ.as_deref()) })
        }
        _ => json!({ "ok": false, "error": format!("unknown op: {op}") }),
    }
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
            Ok(req) => handle(&req),
            Err(err) => json!({ "ok": false, "error": err.to_string() }),
        };
        let _ = writeln!(out, "{resp}");
        let _ = out.flush();
    }
}
