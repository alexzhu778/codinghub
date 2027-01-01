//! NDJSON differential-testing driver for `ovis-copilot-reader`.
//! Reads one JSON request per line from stdin and writes one JSON response per line to stdout.

use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use ovis_copilot_reader::hmac::hex_encode;
use ovis_copilot_reader::{
    CopilotAskRecord, CopilotRecord, ProcessSession, copilot_api_transcript,
    copilot_explicit_resume, copilot_image, copilot_offset_output, copilot_other_editor,
    copilot_output, copilot_prompt_opens, copilot_prompt_pictures, copilot_question,
    copilot_question_command, copilot_records, copilot_root_record, copilot_set_aside,
    copilot_transcript_file, copilot_unwritten_session, open_copilot_file,
    parse_copilot_transcript,
};
use ovis_dialogs_registry_records::record::AgentRecord;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn handle_request(req: &Value) -> Value {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    match op {
        "parse_transcript" => {
            let jsonl = req.get("jsonl").and_then(Value::as_str).unwrap_or("");
            let max_turns = req
                .get("maxTurns")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let base_offset = req
                .get("baseOffset")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let apply_set_aside = req
                .get("applySetAside")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let input = if apply_set_aside {
                jsonl
                    .split('\n')
                    .map(copilot_set_aside)
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                jsonl.to_string()
            };
            match parse_copilot_transcript(&input, max_turns, base_offset) {
                Ok(turns) => json!({ "ok": true, "turns": turns }),
                Err(err) => json!({
                    "ok": false,
                    "reason": err.unavailable_reason().unwrap_or("error"),
                }),
            }
        }
        "copilot_records" => {
            let jsonl = req.get("jsonl").and_then(Value::as_str).unwrap_or("");
            let strict = req.get("strict").and_then(Value::as_bool).unwrap_or(false);
            let base_offset = req
                .get("baseOffset")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            match copilot_records(jsonl, strict, base_offset) {
                Ok(records) => {
                    let rows: Vec<Value> = records
                        .into_iter()
                        .map(|r| {
                            let mut obj = serde_json::Map::new();
                            obj.insert("type".to_string(), json!(r.record_type));
                            obj.insert("data".to_string(), Value::Object(r.data));
                            obj.insert("timestamp".to_string(), json!(r.timestamp));
                            if let Some(off) = r.offset {
                                obj.insert("offset".to_string(), json!(off));
                            }
                            if let Some(raw) = r.raw {
                                obj.insert("raw".to_string(), json!(raw));
                            }
                            Value::Object(obj)
                        })
                        .collect();
                    json!({ "ok": true, "records": rows })
                }
                Err(err) => json!({
                    "ok": false,
                    "reason": err.unavailable_reason().unwrap_or("error"),
                }),
            }
        }
        "prompt_meta" => {
            let data = req.get("data").unwrap_or(&Value::Null);
            let entry = req.get("entry").unwrap_or(&Value::Null);
            json!({
                "ok": true,
                "pictures": copilot_prompt_pictures(data),
                "opens": copilot_prompt_opens(data),
                "root": copilot_root_record(entry),
            })
        }
        "copilot_image" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let ref_str = req.get("ref").and_then(Value::as_str).unwrap_or("");
            match copilot_image(&path, ref_str) {
                Some(img) => json!({
                    "ok": true,
                    "found": true,
                    "mediaType": img.media_type,
                    "sha256": hex_encode(&Sha256::digest(&img.bytes)),
                    "len": img.bytes.len(),
                }),
                None => json!({ "ok": true, "found": false }),
            }
        }
        "output_roundtrip" => {
            let path = PathBuf::from(req.get("path").and_then(Value::as_str).unwrap_or(""));
            let call_id = req.get("callId").and_then(Value::as_str).unwrap_or("");
            let output_max = req
                .get("outputMax")
                .and_then(Value::as_u64)
                .unwrap_or(100_000) as usize;
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            let offset_ref = parse_copilot_transcript(&content, None, Some(0))
                .ok()
                .and_then(|turns| {
                    turns.into_iter().find_map(|t| {
                        t.parts.into_iter().find_map(|p| {
                            p.get("output_ref")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                    })
                });
            let offset_res = match (File::open(&path).ok(), offset_ref.as_deref()) {
                (Some(f), Some(oref)) => copilot_offset_output(&f, oref, output_max),
                _ => None,
            };
            let forged_res = match (File::open(&path).ok(), offset_ref.as_deref()) {
                (Some(f), Some(oref)) => {
                    let mut forged = oref.to_string();
                    let last = forged.pop().unwrap_or('0');
                    forged.push(if last == '0' { '1' } else { '0' });
                    copilot_offset_output(&f, &forged, output_max)
                }
                _ => None,
            };
            let legacy_res = File::open(&path)
                .ok()
                .and_then(|mut f| copilot_output(&mut f, call_id, output_max));
            json!({
                "ok": true,
                "hasOffsetRef": offset_ref.is_some(),
                "offsetOutput": offset_res,
                "forgedOutput": forged_res,
                "legacyOutput": legacy_res,
            })
        }
        "store_checks" => {
            let argv: Vec<String> = req
                .get("argv")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let env: Option<Vec<String>> = req.get("env").and_then(Value::as_array).map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            });
            let session_id = req.get("sessionId").and_then(Value::as_str).unwrap_or("");
            let file_path =
                PathBuf::from(req.get("filePath").and_then(Value::as_str).unwrap_or(""));
            let held: Option<ProcessSession> = req.get("held").and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    serde_json::from_value(v.clone()).ok()
                }
            });
            let session_arg = req.get("sessionArg").and_then(Value::as_str);

            let explicit_resume = copilot_explicit_resume(&argv);
            let unwritten = copilot_unwritten_session(held.as_ref(), &argv);
            let transcript = copilot_transcript_file(session_arg, held.as_ref());
            let api_transcript = copilot_api_transcript(session_id, env.as_deref(), &argv);
            let open_ok = open_copilot_file(&file_path).is_ok();
            json!({
                "ok": true,
                "explicitResume": explicit_resume,
                "unwritten": unwritten,
                "transcriptFile": transcript,
                "apiTranscript": api_transcript,
                "openOk": open_ok,
            })
        }
        "copilot_question" => {
            let screen = req.get("screen").and_then(Value::as_str).unwrap_or("");
            let call = req.get("call").and_then(Value::as_str).unwrap_or("");
            let other_editor = copilot_other_editor(screen);
            let parsed = copilot_question(screen, call).map(|card| {
                let cmd = copilot_question_command(&card);
                json!({
                    "prompt": card.prompt,
                    "responder": card.responder,
                    "menuLabels": card.menu_labels,
                    "selectedIndex": card.selected_index,
                    "rejectWithEscapeIndex": card.reject_with_escape_index,
                    "optionSteps": card.option_steps,
                    "command": cmd,
                })
            });
            json!({
                "ok": true,
                "otherEditor": other_editor,
                "parsed": parsed,
            })
        }
        "copilot_records_dialog" => {
            let text = req.get("text").and_then(Value::as_str).unwrap_or("");
            let approval = CopilotRecord
                .pending(text)
                .map(|r| json!({ "id": r.id, "command": r.command }));
            let ask = CopilotAskRecord
                .pending(text)
                .map(|r| json!({ "id": r.id, "command": r.command }));
            json!({
                "ok": true,
                "approval": approval,
                "ask": ask,
            })
        }
        _ => json!({ "ok": false, "reason": "unknown_op" }),
    }
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else {
            break;
        };
        if line.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => handle_request(&req),
            Err(err) => json!({ "ok": false, "reason": format!("bad_json: {err}") }),
        };
        if serde_json::to_writer(&mut out, &resp).is_err()
            || writeln!(out).is_err()
            || out.flush().is_err()
        {
            break;
        }
    }
}
