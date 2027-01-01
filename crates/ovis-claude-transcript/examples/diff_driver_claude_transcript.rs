#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use ovis_claude_transcript::claude_transcript::{
    ClaudeTranscriptOptions, DEFAULT_HEAD_BYTES, DEFAULT_TAIL_BYTES, claude_last_turn_end,
    claude_transcript_start, claude_turn_end, create_claude_transcript_parser,
    local_command_stdout, parse_claude_transcript, unwrap_pastes, without_picture_bytes,
};
use ovis_claude_transcript::stubs::{ConversationPart, SubagentDetail, plain_file};
use ovis_claude_transcript::transcript_records::{
    MAX_TURNS, OmpTranscriptOptions, TranscriptParser, create_omp_transcript_parser, hc_notes,
    is_context_clear, parse_omp_transcript, record, tool_summary, with_hc_notes,
};
use serde_json::{Value, json};

fn parse_subagents(val: Option<&Value>) -> HashMap<String, SubagentDetail> {
    let mut map = HashMap::new();
    let Some(obj) = val.and_then(Value::as_object) else {
        return map;
    };
    for (k, v) in obj {
        if let Some(d) = v.as_object() {
            map.insert(
                k.clone(),
                SubagentDetail {
                    title: d.get("title").and_then(Value::as_str).map(str::to_owned),
                    agent: d.get("agent").and_then(Value::as_str).map(str::to_owned),
                },
            );
        }
    }
    map
}

fn handle(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "parse_omp_transcript" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let max_turns = req
                .get("max_turns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(MAX_TURNS);
            let opts = OmpTranscriptOptions {
                images: req.get("images").and_then(Value::as_bool).unwrap_or(false),
                call_ids: req
                    .get("call_ids")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                blobs: req.get("blobs").and_then(Value::as_str).map(PathBuf::from),
                task_titles: None,
            };
            let turns = parse_omp_transcript(text, max_turns, opts);
            let apply_hc = req.get("with_hc").and_then(Value::as_bool).unwrap_or(false);
            let final_turns = if apply_hc {
                with_hc_notes(turns)
            } else {
                turns
            };
            json!({ "turns": final_turns })
        }
        "omp_stream" => {
            let chunks: Vec<&str> = req
                .get("chunks")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let tail = req.get("tail").and_then(Value::as_str).unwrap_or("");
            let opts = OmpTranscriptOptions {
                images: req.get("images").and_then(Value::as_bool).unwrap_or(false),
                call_ids: req
                    .get("call_ids")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                blobs: req.get("blobs").and_then(Value::as_str).map(PathBuf::from),
                task_titles: None,
            };
            let mut parser = create_omp_transcript_parser(opts);
            let mut snapshots = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                parser.write(chunk);
                snapshots.push(parser.snapshot(tail));
            }
            let final_snap = parser.snapshot("");
            json!({ "snapshots": snapshots, "final": final_snap })
        }
        "parse_claude_transcript" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let max_turns = req
                .get("max_turns")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(MAX_TURNS);
            let opts = ClaudeTranscriptOptions {
                subagents: parse_subagents(req.get("subagents")),
                noticed: Default::default(),
            };
            let turns = parse_claude_transcript(text, max_turns, opts);
            let apply_hc = req.get("with_hc").and_then(Value::as_bool).unwrap_or(false);
            let final_turns = if apply_hc {
                with_hc_notes(turns)
            } else {
                turns
            };
            json!({ "turns": final_turns })
        }
        "claude_stream" => {
            let chunks: Vec<&str> = req
                .get("chunks")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let tail = req.get("tail").and_then(Value::as_str).unwrap_or("");
            let opts = ClaudeTranscriptOptions {
                subagents: parse_subagents(req.get("subagents")),
                noticed: Default::default(),
            };
            let mut parser = create_claude_transcript_parser(opts);
            let mut snapshots = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                parser.write(chunk);
                snapshots.push(parser.snapshot(tail));
            }
            let final_snap = parser.snapshot("");
            json!({ "snapshots": snapshots, "final": final_snap })
        }
        "claude_turn_end" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            json!({ "end": claude_turn_end(text) })
        }
        "claude_last_turn_end" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let from = req.get("from").and_then(Value::as_u64).unwrap_or(0);
            let tail_bytes = req
                .get("tail_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TAIL_BYTES);
            let end = plain_file(&path)
                .and_then(|file| claude_last_turn_end(&path, &file, from, tail_bytes));
            json!({ "end": end })
        }
        "claude_transcript_start" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let head_bytes = req
                .get("head_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_HEAD_BYTES);
            let start = plain_file(&path)
                .and_then(|file| claude_transcript_start(&path, &file, head_bytes));
            json!({ "start": start })
        }
        "hc_notes" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let notes: Option<Vec<ConversationPart>> = hc_notes(text).map(|list| {
                list.into_iter()
                    .map(|n| n.into_conversation_part())
                    .collect()
            });
            json!({ "notes": notes })
        }
        "is_context_clear" => {
            let entry = req.get("entry").cloned().unwrap_or(Value::Null);
            let source = req.get("source").and_then(Value::as_str).unwrap_or("");
            json!({ "clear": is_context_clear(&entry, source) })
        }
        "tool_summary" => {
            let name = req.get("name").and_then(Value::as_str).unwrap_or("");
            let input = req.get("input").map(record).unwrap_or_default();
            json!({ "summary": tool_summary(name, &input) })
        }
        "unwrap_pastes" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            json!({ "text": unwrap_pastes(text) })
        }
        "without_picture_bytes" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            json!({ "text": without_picture_bytes(text) })
        }
        "local_command_stdout" => {
            let stdout = local_command_stdout(req.get("content"));
            json!({ "stdout": stdout })
        }
        _ => json!({ "error": format!("unknown op: {op}") }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle(&req),
            Err(e) => json!({ "error": format!("invalid json: {e}") }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err() {
            break;
        }
        if writeln!(out).is_err() {
            break;
        }
        if out.flush().is_err() {
            break;
        }
    }
}
