//! Differential test driver for `ovis-devin-muse-pack`.
//!
//! Reads newline-delimited JSON requests from stdin and writes one JSON response
//! line per request to stdout. Covers all 8 ported modules.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::Path;

use indexmap::IndexSet;
use ovis_devin_muse_pack::{
    DevinHistoryTracker, DevinMessageNodeRow, DevinPageOptions, DevinSessionRow,
    DevinToolCallStateRow, MUSE_RECORD, MemoryDevinStore, devin_pane_commands, devin_prompt_skill,
    devin_session_skills, devin_tool_skill, devin_user_text, is_devin_process_for_platform,
    is_muse_executable, muse_model, muse_prompt, muse_result, muse_session, muse_session_live,
    muse_tool_output, parse_devin_trust, parse_muse_lock, parse_muse_transcript,
};
use ovis_skills_scanner::types::ProcessRoots;
use serde::Deserialize;
use serde_json::{Map, Value, json};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    DevinConversation {
        state_key: String,
        sessions: Vec<DevinSessionRow>,
        nodes: Vec<DevinMessageNodeRow>,
        tool_calls: Vec<DevinToolCallStateRow>,
        #[serde(default = "default_true")]
        has_cogs: bool,
        session_id: String,
        cwd: String,
        db_path: String,
        since: Option<String>,
        before: Option<String>,
        from: Option<String>,
        limit: Option<f64>,
        prompts: Option<f64>,
    },
    DevinForget {
        state_key: String,
        session_id: Option<String>,
        cwd: Option<String>,
        db_path: Option<String>,
    },
    DevinIsProcess {
        argv: Vec<String>,
        is_win32: bool,
    },
    DialogsDevinTrust {
        screen: String,
    },
    SkillsDevinCommands {
        cwd: Option<String>,
        home: String,
        process_env: Option<Vec<String>>,
        version: Option<String>,
        server_env: Option<HashMap<String, String>>,
    },
    SkillInvocationsDevin {
        kind: String,
        cogs_json: Option<String>,
        text: Option<String>,
        expanded: Option<String>,
        active: Option<Vec<String>>,
        name: Option<String>,
        arguments: Option<Map<String, Value>>,
        status: Option<String>,
        content: Option<String>,
        metadata: Option<Value>,
    },
    MuseParse {
        content: String,
        session: String,
    },
    MuseSession {
        path: String,
    },
    MuseToolOutput {
        path: String,
        reference: String,
    },
    MuseHelpers {
        kind: String,
        text: Option<String>,
        model: Option<String>,
        entry: Option<Map<String, Value>>,
    },
    MuseStore {
        kind: String,
        command: Option<String>,
        text: Option<String>,
        path: Option<String>,
    },
    DialogsMuseRecord {
        log: String,
    },
}

fn default_true() -> bool {
    true
}

fn handle(req: Request, trackers: &mut HashMap<String, DevinHistoryTracker>) -> Value {
    match req {
        Request::DevinConversation {
            state_key,
            sessions,
            nodes,
            tool_calls,
            has_cogs,
            session_id,
            cwd,
            db_path,
            since,
            before,
            from,
            limit,
            prompts,
        } => {
            let store = MemoryDevinStore {
                has_cogs_column: has_cogs,
                sessions,
                message_nodes: nodes,
                tool_call_state: tool_calls,
            };
            let tracker = trackers
                .entry(state_key.clone())
                .or_insert_with(|| DevinHistoryTracker::new(state_key));
            let opts = DevinPageOptions {
                since,
                before,
                from,
                limit,
                prompts,
            };
            match tracker.read_conversation(&store, &session_id, &cwd, &opts, &db_path) {
                Ok(page) => json!({ "ok": true, "page": page }),
                Err(err) => json!({
                    "ok": false,
                    "reason": err.to_string(),
                }),
            }
        }
        Request::DevinForget {
            state_key,
            session_id,
            cwd,
            db_path,
        } => {
            if let Some(tracker) = trackers.get_mut(&state_key) {
                tracker.forget(session_id.as_deref(), cwd.as_deref(), db_path.as_deref());
            }
            json!({ "ok": true })
        }
        Request::DevinIsProcess { argv, is_win32 } => {
            json!({ "result": is_devin_process_for_platform(&argv, is_win32) })
        }
        Request::DialogsDevinTrust { screen } => {
            json!({ "result": parse_devin_trust(&screen) })
        }
        Request::SkillsDevinCommands {
            cwd,
            home,
            process_env,
            version,
            server_env,
        } => {
            let process = ProcessRoots {
                agent_dir: None,
                plugin_dir: None,
                environ: process_env,
            };
            let cmds = devin_pane_commands(
                cwd.as_deref(),
                &home,
                process,
                version.as_deref(),
                server_env,
            );
            json!({ "commands": cmds })
        }
        Request::SkillInvocationsDevin {
            kind,
            cogs_json,
            text,
            expanded,
            active,
            name,
            arguments,
            status,
            content,
            metadata,
        } => match kind.as_str() {
            "session_skills" => {
                let mut set: Vec<String> = devin_session_skills(cogs_json.as_deref())
                    .into_iter()
                    .collect();
                set.sort();
                json!({ "result": set })
            }
            "prompt_skill" => {
                let active_set: IndexSet<String> = active.unwrap_or_default().into_iter().collect();
                let res = devin_prompt_skill(
                    text.as_deref().unwrap_or(""),
                    expanded.as_deref().unwrap_or(""),
                    &active_set,
                );
                json!({ "result": res })
            }
            "tool_skill" => {
                let args = arguments.unwrap_or_default();
                let res = devin_tool_skill(name.as_deref().unwrap_or(""), &args, status.as_deref());
                json!({ "result": res })
            }
            "user_text" => {
                let res = devin_user_text(content.as_deref().unwrap_or(""), metadata.as_ref());
                json!({ "result": res })
            }
            other => json!({ "error": format!("unknown skill_invocations kind: {other}") }),
        },
        Request::MuseParse { content, session } => {
            match parse_muse_transcript(&content, &session) {
                Ok(turns) => json!({ "ok": true, "turns": turns }),
                Err(err) => json!({ "ok": false, "reason": err.to_string() }),
            }
        }
        Request::MuseSession { path } => {
            json!({ "result": muse_session(Path::new(&path)) })
        }
        Request::MuseToolOutput { path, reference } => {
            json!({ "result": muse_tool_output(Path::new(&path), &reference) })
        }
        Request::MuseHelpers {
            kind,
            text,
            model,
            entry,
        } => match kind.as_str() {
            "model" => json!({ "result": muse_model(text.as_deref().unwrap_or(""), model) }),
            "prompt" => {
                let map = entry.unwrap_or_default();
                json!({ "result": muse_prompt(&map) })
            }
            "result" => {
                let r = muse_result(text.as_deref().unwrap_or(""));
                json!({ "result": { "text": r.text, "error": r.error } })
            }
            other => json!({ "error": format!("unknown muse_helpers kind: {other}") }),
        },
        Request::MuseStore {
            kind,
            command,
            text,
            path,
        } => match kind.as_str() {
            "is_executable" => {
                json!({ "result": is_muse_executable(command.as_deref().unwrap_or("")) })
            }
            "parse_lock" => {
                json!({ "result": parse_muse_lock(text.as_deref().unwrap_or("")) })
            }
            "session_live" => {
                let p = path.as_deref().unwrap_or("");
                json!({ "result": muse_session_live(Path::new(p)) })
            }
            other => json!({ "error": format!("unknown muse_store kind: {other}") }),
        },
        Request::DialogsMuseRecord { log } => {
            json!({ "result": MUSE_RECORD.pending_text(&log) })
        }
    }
}

fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut trackers: HashMap<String, DevinHistoryTracker> = HashMap::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => handle(req, &mut trackers),
            Err(err) => json!({ "error": format!("invalid request json: {err}") }),
        };
        serde_json::to_writer(&mut out, &resp)
            .map_err(|e| io::Error::other(format!("serialize error: {e}")))?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
