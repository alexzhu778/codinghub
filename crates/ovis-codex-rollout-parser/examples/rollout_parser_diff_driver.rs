//! NDJSON differential-testing driver for `ovis-codex-rollout-parser`.
//!
//! Reads one JSON command per line from stdin and writes one JSON response per line to stdout.

use std::io::{self, BufRead, Write};
use std::path::Path;

use ovis_codex_rollout_parser::{
    PathStyle, codex_call_failed, codex_history_segments, codex_history_tail,
    codex_home_in_ps_line, codex_last_turn_end, codex_output_text, codex_rollout_path,
    codex_turn_end, directory_key, forget_all_codex_state, interactive_codex_rollout,
    parse_codex_transcript, read_range, rollout_inside_store_with_style, rollout_thread,
    same_directory, stored_cwd_condition, stored_cwds, unanswered_codex_questions,
    without_verbatim_prefix,
};
use serde_json::{Value, json};

fn handle_command(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "codexOutputText" => {
            let v = req.get("value").unwrap_or(&Value::Null);
            json!({ "ok": codex_output_text(v) })
        }
        "codexCallFailed" => {
            let s = req.get("output").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": codex_call_failed(s) })
        }
        "parseCodexTranscript" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let max_turns = req
                .get("maxTurns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(100);
            json!({ "ok": parse_codex_transcript(text, max_turns) })
        }
        "codexHomeInPsLine" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": codex_home_in_ps_line(text) })
        }
        "rolloutThread" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": rollout_thread(path) })
        }
        "interactiveCodexRollout" => {
            let payload = req.get("payload").unwrap_or(&Value::Null);
            let file_name = req.get("fileName").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": interactive_codex_rollout(payload, file_name) })
        }
        "withoutVerbatimPrefix" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": without_verbatim_prefix(path) })
        }
        "storedCwds" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": stored_cwds(cwd) })
        }
        "directoryKey" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": directory_key(cwd) })
        }
        "sameDirectory" => {
            let left = req.get("left").and_then(Value::as_str).unwrap_or("");
            let right = req.get("right").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": same_directory(left, right) })
        }
        "storedCwdCondition" => {
            let cwd = req.get("cwd").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": stored_cwd_condition(cwd) })
        }
        "rolloutInsideStore" => {
            let root = req.get("root").and_then(Value::as_str).unwrap_or("");
            let file = req.get("file").and_then(Value::as_str).unwrap_or("");
            let style = match req.get("style").and_then(Value::as_str) {
                Some("windows") => PathStyle::Windows,
                _ => PathStyle::Posix,
            };
            json!({ "ok": rollout_inside_store_with_style(root, file, style) })
        }
        "codexRolloutPath" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let home = req.get("codexHome").and_then(Value::as_str).unwrap_or("");
            match codex_rollout_path(Path::new(path), Path::new(home)) {
                Ok(p) => json!({ "ok": p.and_then(|pb| pb.to_str().map(ToString::to_string)) }),
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "readRange" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let start = req.get("start").and_then(Value::as_u64).unwrap_or(0);
            let end = req.get("end").and_then(Value::as_u64).unwrap_or(0);
            match read_range(Path::new(path), start, end) {
                Ok(s) => json!({ "ok": s }),
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "unansweredCodexQuestions" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            match unanswered_codex_questions(Path::new(path)) {
                Ok(qs) => json!({ "ok": qs }),
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "codexHistorySegments" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let home = req.get("home").and_then(Value::as_str).map(Path::new);
            match codex_history_segments(Path::new(path), home) {
                Ok(segs) => {
                    let simplified: Vec<Value> = segs
                        .into_iter()
                        .map(|s| {
                            json!({
                                "path": s.path.to_string_lossy(),
                                "end": s.end,
                            })
                        })
                        .collect();
                    json!({ "ok": simplified })
                }
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "codexHistoryTail" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let budget = req.get("budget").and_then(Value::as_u64).unwrap_or(0);
            let home = req.get("home").and_then(Value::as_str).map(Path::new);
            match codex_history_tail(Path::new(path), budget, home) {
                Ok(s) => json!({ "ok": s }),
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "codexTurnEnd" => {
            let rollout = req.get("rollout").and_then(Value::as_str).unwrap_or("");
            json!({ "ok": codex_turn_end(rollout) })
        }
        "codexLastTurnEnd" => {
            let path = req.get("path").and_then(Value::as_str).unwrap_or("");
            let tail = req.get("tailBytes").and_then(Value::as_u64);
            match codex_last_turn_end(Path::new(path), tail) {
                Ok(v) => json!({ "ok": v }),
                Err(e) => json!({ "err": e.to_string() }),
            }
        }
        "forgetAllCodexState" => {
            forget_all_codex_state();
            json!({ "ok": true })
        }
        other => json!({ "err": format!("unknown op: {other}") }),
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
            Err(e) => json!({ "err": format!("invalid json: {e}") }),
        };
        if writeln!(out, "{resp}").is_err() || out.flush().is_err() {
            break;
        }
    }
}
