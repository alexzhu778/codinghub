use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};

use base64::Engine;
use ovis_claude_store::{
    ClaudeSource, ClaudeStore, FileId, LocalRuntime, PathFlavor, ProcessCandidate,
    claude_attach_args, claude_project_dir, claude_project_dir_name, claude_resume_argv,
    claude_store_key, claude_temp_bases, config_dir_in_ps_line, current_process_uid,
    default_claude_temp_roots, is_claude_process, proc_args_environment,
};
use serde_json::{Value, json};

fn opt_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn opt_str_vec(v: &Value, key: &str) -> Option<Vec<String>> {
    v.get(key).and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(|item| item.as_str().map(ToString::to_string))
            .collect()
    })
}

fn handle_request(store: &ClaudeStore<LocalRuntime>, req: &Value) -> Value {
    let Some(op) = opt_str(req, "op") else {
        return json!({ "error": "missing op" });
    };

    match op {
        "claudeProjectDir" => {
            let cwd = opt_str(req, "cwd").unwrap_or_default();
            json!({ "ok": claude_project_dir(cwd) })
        }
        "claudeProjectDirName" => {
            let entries = opt_str_vec(req, "entries").unwrap_or_default();
            json!({ "ok": claude_project_dir_name(&entries) })
        }
        "isClaudeProcess" => {
            let cand = ProcessCandidate {
                name: opt_str(req, "name").map(ToString::to_string),
                argv0: opt_str(req, "argv0").map(ToString::to_string),
                argv: opt_str_vec(req, "argv"),
            };
            json!({ "ok": is_claude_process(&cand) })
        }
        "claudeAttachArgs" => {
            let argv = opt_str_vec(req, "argv");
            let res = claude_attach_args(argv.as_deref());
            json!({ "ok": res })
        }
        "claudeResumeArgv" => {
            let argv = opt_str_vec(req, "argv").unwrap_or_default();
            let session = opt_str(req, "session").unwrap_or_default();
            let existing: HashSet<String> = opt_str_vec(req, "existingFiles")
                .unwrap_or_default()
                .into_iter()
                .collect();
            let res = claude_resume_argv(&argv, session, |p| existing.contains(p));
            json!({ "ok": res })
        }
        "configDirInPsLine" => {
            let text = opt_str(req, "text").unwrap_or_default();
            json!({ "ok": config_dir_in_ps_line(text) })
        }
        "procArgsEnvironment" => {
            let b64 = opt_str(req, "bytesBase64").unwrap_or_default();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap_or_default();
            json!({ "ok": proc_args_environment(&bytes) })
        }
        "claudeStoreKey" => {
            let store_path = opt_str(req, "store").unwrap_or_default();
            let id = req.get("id").and_then(Value::as_object).and_then(|o| {
                let dev = o.get("dev").and_then(Value::as_u64)?;
                let ino = o.get("ino").and_then(Value::as_u64)?;
                Some(FileId { dev, ino })
            });
            let flavor = match opt_str(req, "flavor") {
                Some("win32") => PathFlavor::Win32,
                _ => PathFlavor::Posix,
            };
            json!({ "ok": claude_store_key(store_path, id, flavor) })
        }
        "claudeTempBases" => {
            let uid = match req.get("uid") {
                Some(Value::Null) | None => current_process_uid(),
                Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()),
            };
            let roots = default_claude_temp_roots();
            json!({ "ok": claude_temp_bases(uid, &roots) })
        }
        "claudeStoreOf" => {
            let source: Option<ClaudeSource> = req
                .get("source")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let env_map: HashMap<String, String> = req
                .get("env")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let home_override = opt_str(req, "home");
            let info = store.claude_store_of(source.as_ref(), home_override, &env_map);
            json!({ "ok": info })
        }
        "claudeJobSession" => {
            let config_dir = opt_str(req, "configDir").unwrap_or_default();
            let job = opt_str(req, "job").unwrap_or_default();
            match store.claude_job_session(config_dir, job) {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        "claudeTranscriptFile" => {
            let session_id = opt_str(req, "sessionId").unwrap_or_default();
            let cwds_owned = opt_str_vec(req, "cwds").unwrap_or_default();
            let cwds_refs: Vec<Option<&str>> =
                cwds_owned.iter().map(|s| Some(s.as_str())).collect();
            let home = opt_str(req, "home").unwrap_or_default();
            let config_dir = opt_str(req, "configDir");
            let live_session = opt_str(req, "liveSession");
            let project_dir_name = opt_str(req, "projectDirName");
            match store.claude_transcript_file(
                session_id,
                home,
                &cwds_refs,
                config_dir,
                live_session,
                None,
                project_dir_name,
            ) {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "error": e.to_string() }),
            }
        }
        "forgetClaudeSessions" => {
            store.forget_claude_sessions();
            json!({ "ok": true })
        }
        other => json!({ "error": format!("unknown op: {other}") }),
    }
}

fn main() {
    let store = ClaudeStore::new(LocalRuntime::new());
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(&store, &req),
            Err(err) => json!({ "error": format!("invalid json: {err}") }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err()
            || out.write_all(b"\n").is_err()
            || out.flush().is_err()
        {
            break;
        }
    }
}
