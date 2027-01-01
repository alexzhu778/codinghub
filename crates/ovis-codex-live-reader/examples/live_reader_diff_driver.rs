use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, Write};

use ovis_codex_live_reader::{
    Candidate, CodexConversationMode, FirstExchangeCandidate, ProcessRow, Said, ShortCandidate,
    as_codex_title, codex_app_server_socket, codex_args_at, codex_conversation_mode,
    codex_home_in_ps_line, codex_turn_end, footed_short_transcript, footed_tail_transcript,
    is_codex_executable, is_codex_interpreter, match_codex_first_exchange, match_codex_transcript,
    match_short_codex_answers, option_value, parse_codex_transcript, resumed_thread, titled_thread,
    windows_shell_codex,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Request {
    op: String,
    #[serde(default)]
    payload: Value,
}

#[derive(Serialize)]
struct Response {
    result: Value,
}

#[derive(Deserialize)]
struct CandidateIn {
    path: String,
    text: String,
    #[serde(default)]
    cut: bool,
}

#[derive(Deserialize)]
struct FirstExchangeIn {
    path: String,
    text: String,
    #[serde(default)]
    first_user_message: Option<String>,
    #[serde(default)]
    created_at_ms: Option<f64>,
}

#[derive(Deserialize)]
struct WinProcIn {
    pid: i64,
    parent: i64,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    command_line: Option<String>,
    #[serde(default)]
    started: Option<f64>,
}

fn mode_str(mode: CodexConversationMode) -> &'static str {
    match mode {
        CodexConversationMode::Local => "local",
        CodexConversationMode::Remote => "remote",
        CodexConversationMode::Rejected => "rejected",
        CodexConversationMode::Unavailable => "unavailable",
    }
}

fn handle(req: Request) -> Value {
    match req.op.as_str() {
        "is_codex_interpreter" => {
            let exe = req
                .payload
                .get("executable")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!(is_codex_interpreter(exe))
        }
        "is_codex_executable" => {
            let argv: Vec<String> = req
                .payload
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(is_codex_executable(&argv))
        }
        "codex_args_at" => {
            let argv: Vec<String> = req
                .payload
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(codex_args_at(&argv))
        }
        "option_value" => {
            let argv: Vec<String> = req
                .payload
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let name = req
                .payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!(option_value(&argv, name))
        }
        "codex_app_server_socket" => {
            let argv: Vec<String> = req
                .payload
                .get("argv")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(codex_app_server_socket(&argv))
        }
        "codex_conversation_mode" => {
            let argv: Option<Vec<String>> = req.payload.get("argv").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    serde_json::from_value(v.clone()).ok()
                }
            });
            let mode = codex_conversation_mode(argv.as_deref());
            json!(mode_str(mode))
        }
        "windows_shell_codex" => {
            let shell_pid = req
                .payload
                .get("shell_pid")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let entries: Vec<WinProcIn> = req
                .payload
                .get("entries")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let rows: Vec<ProcessRow> = entries
                .into_iter()
                .map(|e| ProcessRow {
                    pid: e.pid,
                    parent: e.parent,
                    path: e.path,
                    command_line: e.command_line,
                    started: e.started.map(|v| v as i64),
                })
                .collect();
            let found = windows_shell_codex(shell_pid, &rows);
            match found {
                None => Value::Null,
                Some(list) => {
                    let out: Vec<Value> = list
                        .into_iter()
                        .map(|p| json!({ "pid": p.pid, "argv": p.argv }))
                        .collect();
                    json!(out)
                }
            }
        }
        "codex_home_in_ps_line" => {
            let text = req
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!(codex_home_in_ps_line(text))
        }
        "resumed_thread" => {
            let argvs: Vec<Vec<String>> = req
                .payload
                .get("argvs")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(resumed_thread(&argvs))
        }
        "titled_thread" => {
            let title = req.payload.get("title").and_then(Value::as_str);
            json!(titled_thread(title))
        }
        "as_codex_title" => {
            let text = req
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json!(as_codex_title(text, screen))
        }
        "match_codex_transcript" => {
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cands_in: Vec<CandidateIn> = req
                .payload
                .get("candidates")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let cands: Vec<Candidate> = cands_in
                .into_iter()
                .map(|c| Candidate {
                    path: c.path,
                    text: c.text,
                })
                .collect();
            let scrutinized: HashSet<String> = req
                .payload
                .get("scrutinized")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let blocks = req
                .payload
                .get("blocks")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let footer_owners: Option<HashSet<String>> =
                req.payload.get("footer_owners").and_then(|v| {
                    if v.is_null() {
                        None
                    } else {
                        serde_json::from_value(v.clone()).ok()
                    }
                });
            let said: HashMap<String, Said> = HashMap::new();
            json!(match_codex_transcript(
                screen,
                &cands,
                &scrutinized,
                &said,
                blocks,
                footer_owners.as_ref(),
            ))
        }
        "footed_short_transcript" => {
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cands_in: Vec<CandidateIn> = req
                .payload
                .get("candidates")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let cands: Vec<Candidate> = cands_in
                .into_iter()
                .map(|c| Candidate {
                    path: c.path,
                    text: c.text,
                })
                .collect();
            let owners: HashSet<String> = req
                .payload
                .get("owners")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let whole_paths: HashSet<String> = req
                .payload
                .get("whole")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(footed_short_transcript(screen, &cands, &owners, |p| {
                whole_paths.contains(p)
            }))
        }
        "footed_tail_transcript" => {
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cands_in: Vec<CandidateIn> = req
                .payload
                .get("candidates")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let cands: Vec<Candidate> = cands_in
                .into_iter()
                .map(|c| Candidate {
                    path: c.path,
                    text: c.text,
                })
                .collect();
            let owners: HashSet<String> = req
                .payload
                .get("owners")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let whole_paths: HashSet<String> = req
                .payload
                .get("whole")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(footed_tail_transcript(
                screen,
                &cands,
                &owners,
                |p| whole_paths.contains(p),
                Vec::new,
            ))
        }
        "match_short_codex_answers" => {
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cands_in: Vec<CandidateIn> = req
                .payload
                .get("candidates")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let cands: Vec<ShortCandidate> = cands_in
                .into_iter()
                .map(|c| ShortCandidate {
                    path: c.path,
                    text: c.text,
                    cut: c.cut,
                })
                .collect();
            json!(match_short_codex_answers(screen, &cands))
        }
        "match_codex_first_exchange" => {
            let screen = req
                .payload
                .get("screen")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let cands_in: Vec<FirstExchangeIn> = req
                .payload
                .get("candidates")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let cands: Vec<FirstExchangeCandidate> = cands_in
                .into_iter()
                .map(|c| FirstExchangeCandidate {
                    path: c.path,
                    text: c.text,
                    first_user_message: c.first_user_message,
                    created_at_ms: c.created_at_ms,
                })
                .collect();
            let started_at_ms = req
                .payload
                .get("started_at_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let excluded: HashSet<String> = req
                .payload
                .get("excluded")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            json!(match_codex_first_exchange(
                screen,
                &cands,
                started_at_ms,
                &excluded,
            ))
        }
        "codex_turn_end" => {
            let rollout = req
                .payload
                .get("rollout")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let end = codex_turn_end(rollout).map(|e| match e {
                ovis_codex_live_reader::CodexTurnEnd::Failed => "failed",
                ovis_codex_live_reader::CodexTurnEnd::Answered => "answered",
                ovis_codex_live_reader::CodexTurnEnd::Running => "running",
            });
            json!(end)
        }
        "parse_codex_transcript" => {
            let text = req
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let max_turns = req
                .payload
                .get("max_turns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(100);
            let turns = parse_codex_transcript(text, max_turns);
            let summary: Vec<Value> = turns
                .into_iter()
                .map(|t| {
                    let role = serde_json::to_value(t.role).unwrap_or(Value::Null);
                    let parts_count = t.parts.len();
                    json!({
                        "role": role,
                        "parts_count": parts_count,
                    })
                })
                .collect();
            json!(summary)
        }
        _ => json!({ "error": format!("unknown op: {}", req.op) }),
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
        let resp = match serde_json::from_str::<Request>(&line) {
            Ok(req) => Response {
                result: handle(req),
            },
            Err(err) => Response {
                result: json!({ "error": err.to_string() }),
            },
        };
        serde_json::to_writer(&mut out, &resp)?;
        out.write_all(b"\n")?;
        out.flush()?;
    }
    Ok(())
}
