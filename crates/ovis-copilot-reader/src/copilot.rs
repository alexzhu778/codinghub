//! Port of `ovis/server/copilot.ts`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use js_blank::is_js_blank;
use ovis_agent_rules::tool_output::{ToolPart, trim_output};
use ovis_claude_transcript::transcript_records::{MAX_TURNS, tool_summary};
use ovis_conversation_and_ledgers::codex_images::{MAX_IMAGE_BYTES, image_type, inline_image_type};
use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
use ovis_dialogs_core::shared::slice_utf16;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::copilot_store::open_copilot_file;
use crate::error::CopilotReaderError;
use crate::hmac::{ct_eq, fill_random_bytes, hex_decode, hex_encode, hmac_sha256};

/// Maximum byte length of a single JSONL record parsed for tool output lookup (8 MiB).
pub const RECORD_MAX: usize = 8 * 1024 * 1024;
/// Maximum byte length of a `session.binary_asset` record scanned by [`copilot_image`].
pub const ASSET_RECORD_MAX: usize = (MAX_IMAGE_BYTES * 4).div_ceil(3) + 64 * 1024;
const ASSET_WINDOW: usize = 1024 * 1024;
const SCAN_MAX: usize = 32 * 1024 * 1024;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// Regex pattern matching a Copilot interned image reference (`copilot:<64-hex>`).
pub const COPILOT_IMAGE_REF_PATTERN: &str = r"^copilot:([a-f0-9]{64})$";

fn call_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9_:.-]{1,128}$").ok())
        .as_ref()
}

fn output_ref_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([A-Za-z0-9_:.-]{1,128})@([0-9a-z]+)@([0-9a-z]+)@([0-9a-f]{32})$").ok()
    })
    .as_ref()
}

/// Returns the compiled regex for `COPILOT_IMAGE_REF`.
#[must_use]
pub fn copilot_image_ref_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(COPILOT_IMAGE_REF_PATTERN).ok())
        .as_ref()
}

fn asset_id_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^sha256:([a-f0-9]{64})$").ok())
        .as_ref()
}

fn output_key() -> &'static [u8; 32] {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    KEY.get_or_init(|| {
        let mut buf = [0u8; 32];
        fill_random_bytes(&mut buf);
        buf
    })
}

fn set_aside_mark() -> &'static str {
    static MARK: OnceLock<String> = OnceLock::new();
    MARK.get_or_init(|| {
        let mut buf = [0u8; 16];
        fill_random_bytes(&mut buf);
        format!("\0copilot-set-aside:{}:", hex_encode(&buf))
    })
    .as_str()
}

fn is_raster_type(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn text_str(value: Option<&Value>) -> Option<&str> {
    let s = value?.as_str()?;
    (!is_js_blank(s)).then_some(s)
}

fn to_radix_36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::with_capacity(13);
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

fn output_seal(id: &str, request_at: u64, result_at: u64, request: &str, result: &str) -> String {
    let header = format!("{id}\0{request_at}\0{result_at}\0");
    let digest = hmac_sha256(
        output_key(),
        &[
            header.as_bytes(),
            request.as_bytes(),
            b"\0",
            result.as_bytes(),
        ],
    );
    hex_encode(&digest[..16])
}

fn output_ref(id: &str, request_at: u64, result_at: u64, request: &str, result: &str) -> String {
    format!(
        "{id}@{}@{}@{}",
        to_radix_36(request_at),
        to_radix_36(result_at),
        output_seal(id, request_at, result_at, request, result)
    )
}

/// Reference to an interned raster picture in a Copilot session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopilotPicture {
    pub media_type: String,
    #[serde(rename = "ref")]
    pub ref_id: String,
}

/// Decoded binary image read from a `session.binary_asset` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// A parsed root JSONL record from a Copilot transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct CopilotRecord {
    pub record_type: String,
    pub data: Map<String, Value>,
    pub timestamp: Option<String>,
    pub offset: Option<usize>,
    pub raw: Option<String>,
}

fn asset_pictures(values: Option<&Value>, kind: Option<&str>) -> Vec<CopilotPicture> {
    let Some(arr) = values.and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(re) = asset_id_re() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for value in arr {
        let Some(asset) = value.as_object() else {
            continue;
        };
        let Some(asset_id) = asset.get("assetId").and_then(Value::as_str) else {
            continue;
        };
        let Some(digest) = re
            .captures(asset_id)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
        else {
            continue;
        };
        if let Some(expected_kind) = kind
            && asset.get("type").and_then(Value::as_str) != Some(expected_kind)
        {
            continue;
        }
        let Some(mime) = asset.get("mimeType").and_then(Value::as_str) else {
            continue;
        };
        if !is_raster_type(mime) {
            continue;
        }
        if asset
            .get("byteLength")
            .and_then(Value::as_f64)
            .is_some_and(|n| n > MAX_IMAGE_BYTES as f64)
        {
            continue;
        }
        let ref_id = format!("copilot:{digest}");
        if seen.insert(ref_id.clone()) {
            out.push(CopilotPicture {
                media_type: mime.to_string(),
                ref_id,
            });
        }
    }
    out
}

/// Extracts interned raster pictures attached to a `user.message` payload.
#[must_use]
pub fn copilot_prompt_pictures(data: &Value) -> Vec<CopilotPicture> {
    asset_pictures(
        data.as_object().and_then(|obj| obj.get("attachments")),
        None,
    )
}

/// Returns `true` if a `user.message` payload opens a visible prompt (non-blank content or attached pictures).
#[must_use]
pub fn copilot_prompt_opens(data: &Value) -> bool {
    let Some(content) = data
        .as_object()
        .and_then(|obj| obj.get("content"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    !is_js_blank(content) || !copilot_prompt_pictures(data).is_empty()
}

/// A task parent can occur on a root prompt; only agent identity marks a child.
#[must_use]
pub fn copilot_root_record(value: &Value) -> bool {
    let Some(entry) = value.as_object() else {
        return false;
    };
    let entry_agent_none = entry.get("agentId").is_none_or(Value::is_null);
    let data_agent_none = entry
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| d.get("agentId"))
        .is_none_or(Value::is_null);
    entry_agent_none && data_agent_none
}

/// Replaces a valid `session.binary_asset` JSONL line with a compact per-process placeholder
/// preserving its exact byte length for offset accounting.
#[must_use]
pub fn copilot_set_aside(line: &str) -> String {
    if !line.starts_with(r#"{"type":"session.binary_asset","#) {
        return line.to_string();
    }
    let Ok(entry) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    let is_asset = entry.as_object().is_some_and(|obj| {
        obj.get("type").and_then(Value::as_str) == Some("session.binary_asset")
            && obj.get("data").is_some_and(Value::is_object)
    });
    if is_asset {
        format!("{}{}", set_aside_mark(), line.len())
    } else {
        line.to_string()
    }
}

fn parse_set_aside_len(line: &str) -> Option<usize> {
    let rest = line.strip_prefix(set_aside_mark())?;
    if rest.is_empty() || rest.len() > 10 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<usize>().ok()
}

/// Parses root CLI JSONL records, skipping nested agents and ephemeral streaming updates.
pub fn copilot_records(
    jsonl: &str,
    strict: bool,
    base_offset: Option<usize>,
) -> Result<Vec<CopilotRecord>, CopilotReaderError> {
    let mut records = Vec::new();
    let lines: Vec<&str> = jsonl.split('\n').collect();
    let last_index = lines.len().saturating_sub(1);
    let mut offset = base_offset.unwrap_or(0);

    for (index, line) in lines.iter().enumerate() {
        let at = offset;
        if base_offset.is_some() {
            offset = offset.saturating_add(line.len()).saturating_add(1);
        }
        if let Some(replaced_len) = parse_set_aside_len(line) {
            if base_offset.is_some() {
                offset = offset
                    .saturating_add(replaced_len)
                    .saturating_sub(line.len());
            }
            continue;
        }
        if is_js_blank(line) {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                if strict && index < last_index {
                    return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                }
                continue;
            }
        };
        let Some(entry) = value.as_object() else {
            if strict {
                return Err(CopilotReaderError::unavailable("transcript_unreadable"));
            }
            continue;
        };
        let Some(record_type) = entry.get("type").and_then(Value::as_str) else {
            if strict {
                return Err(CopilotReaderError::unavailable("transcript_unreadable"));
            }
            continue;
        };
        if !copilot_root_record(&value) {
            continue;
        }
        let Some(data) = entry.get("data").and_then(Value::as_object) else {
            if strict {
                return Err(CopilotReaderError::unavailable("transcript_unreadable"));
            }
            continue;
        };
        let timestamp = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        records.push(CopilotRecord {
            record_type: record_type.to_string(),
            data: data.clone(),
            timestamp,
            offset: base_offset.map(|_| at),
            raw: base_offset.map(|_| (*line).to_string()),
        });
    }

    Ok(records)
}

struct PendingTool {
    turn_idx: usize,
    part_idx: usize,
    request_at: Option<usize>,
    request: Option<String>,
}

/// Parses a Copilot JSONL transcript into bounded [`ConversationTurn`]s.
pub fn parse_copilot_transcript(
    jsonl: &str,
    max_turns: Option<usize>,
    base_offset: Option<usize>,
) -> Result<Vec<ConversationTurn>, CopilotReaderError> {
    let max_turns = max_turns.unwrap_or(MAX_TURNS);
    let records = copilot_records(jsonl, true, base_offset)?;
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut pending: HashMap<String, PendingTool> = HashMap::new();
    let mut completion_tools: HashMap<String, String> = HashMap::new();
    let mut finished = false;
    let mut completion: Option<String> = None;

    let flush_completion = |turns: &mut [ConversationTurn], completion: &mut Option<String>| {
        let Some(comp) = completion.take() else {
            return;
        };
        let Some(last) = turns.last_mut() else {
            return;
        };
        if last.role != TurnRole::Assistant {
            return;
        }
        let last_text_idx = last
            .parts
            .iter()
            .rposition(|p| p.get("kind").and_then(Value::as_str) == Some("text"));
        if let Some(idx) = last_text_idx
            && last.parts[idx].get("text").and_then(Value::as_str) == Some(comp.as_str())
        {
            if let Some(obj) = last.parts[idx].as_object_mut() {
                obj.insert(
                    "phase".to_string(),
                    Value::String("final_answer".to_string()),
                );
            }
            return;
        }
        let has_final = last.parts.iter().any(|p| {
            p.get("kind").and_then(Value::as_str) == Some("text")
                && p.get("phase").and_then(Value::as_str) == Some("final_answer")
        });
        if !has_final {
            last.parts.push(json!({
                "kind": "text",
                "text": comp,
                "phase": "final_answer",
            }));
        }
    };

    let ensure_assistant =
        |turns: &mut Vec<ConversationTurn>, finished: &mut bool, ts: Option<String>| -> usize {
            if let Some(last) = turns.last()
                && last.role == TurnRole::Assistant
                && !*finished
            {
                return turns.len() - 1;
            }
            turns.push(ConversationTurn {
                role: TurnRole::Assistant,
                ts,
                end_ts: None,
                text_rows: None,
                parts: Vec::new(),
            });
            *finished = false;
            turns.len() - 1
        };

    let add_tool = |turns: &mut Vec<ConversationTurn>,
                    pending: &mut HashMap<String, PendingTool>,
                    completion_tools: &mut HashMap<String, String>,
                    finished: &mut bool,
                    data: &Map<String, Value>,
                    ts: Option<String>,
                    name: &str,
                    intention: Option<&str>,
                    at: Option<usize>,
                    raw: Option<&str>| {
        let Some(id) = data.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        if !call_id_re().is_some_and(|re| re.is_match(id)) || pending.contains_key(id) {
            return;
        }
        let raw_args = data.get("arguments");
        let args: Map<String, Value> = match raw_args {
            Some(Value::Object(map)) => map.clone(),
            Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            _ => Map::new(),
        };
        let summary = text_str(data.get("toolTitle"))
            .map(ToString::to_string)
            .or_else(|| intention.map(ToString::to_string))
            .unwrap_or_else(|| tool_summary(name, &args));
        let raw_input = match raw_args {
            Some(Value::String(s)) => s.clone(),
            _ => serde_json::to_string_pretty(&Value::Object(args.clone()))
                .unwrap_or_else(|_| "{}".to_string()),
        };
        let input = slice_utf16(&raw_input, 16_000);
        let part = json!({
            "kind": "tool",
            "name": name,
            "summary": summary,
            "input": input,
            "output": "",
        });
        let turn_idx = ensure_assistant(turns, finished, ts);
        let part_idx = turns[turn_idx].parts.len();
        turns[turn_idx].parts.push(part);
        pending.insert(
            id.to_string(),
            PendingTool {
                turn_idx,
                part_idx,
                request_at: at,
                request: raw.map(ToString::to_string),
            },
        );
        if name == "task_complete"
            && let Some(sum) = text_str(args.get("summary"))
        {
            completion_tools.insert(id.to_string(), sum.to_string());
        }
    };

    for record in records {
        let CopilotRecord {
            record_type,
            data,
            timestamp,
            offset,
            raw,
        } = record;

        match record_type.as_str() {
            "user.message" => {
                if !data.get("content").is_some_and(Value::is_string) {
                    return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                }
                let content = text_str(data.get("content")).map(ToString::to_string);
                let data_val = Value::Object(data);
                let pictures = copilot_prompt_pictures(&data_val);
                if content.is_some() || !pictures.is_empty() {
                    flush_completion(&mut turns, &mut completion);
                    let mut parts =
                        Vec::with_capacity(usize::from(content.is_some()) + pictures.len());
                    if let Some(text) = content {
                        parts.push(json!({ "kind": "text", "text": text }));
                    }
                    for pic in pictures {
                        parts.push(json!({
                            "kind": "image",
                            "media_type": pic.media_type,
                            "ref": pic.ref_id,
                        }));
                    }
                    turns.push(ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        text_rows: None,
                        parts,
                    });
                    pending.clear();
                    completion_tools.clear();
                    finished = false;
                }
            }
            "assistant.message" => {
                let content_val = data.get("content");
                let content_missing_or_null = content_val.is_none_or(Value::is_null);
                let tool_requests_val = data.get("toolRequests");
                let bad_content =
                    !content_missing_or_null && !content_val.is_some_and(Value::is_string);
                let missing_both =
                    content_missing_or_null && !tool_requests_val.is_some_and(Value::is_array);
                let bad_requests = tool_requests_val.is_some_and(|v| !v.is_array());
                if bad_content || missing_both || bad_requests {
                    return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                }

                let content = text_str(content_val).map(ToString::to_string);
                let requests: &[Value] = tool_requests_val
                    .and_then(Value::as_array)
                    .map_or(&[], Vec::as_slice);
                if content.is_none() && requests.is_empty() {
                    continue;
                }
                let turn_idx = ensure_assistant(&mut turns, &mut finished, timestamp.clone());
                if let Some(ts) = &timestamp {
                    turns[turn_idx].end_ts = Some(ts.clone());
                }
                if let Some(text) = content {
                    let phase = data.get("phase").and_then(Value::as_str);
                    let mut part = Map::new();
                    part.insert("kind".to_string(), Value::String("text".to_string()));
                    part.insert("text".to_string(), Value::String(text));
                    if matches!(phase, Some("final_answer" | "commentary"))
                        && let Some(p) = phase
                    {
                        part.insert("phase".to_string(), Value::String(p.to_string()));
                    }
                    turns[turn_idx].parts.push(Value::Object(part));
                }
                for candidate in requests {
                    let Some(request) = candidate.as_object() else {
                        return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                    };
                    let Some(call_id) = request.get("toolCallId").and_then(Value::as_str) else {
                        return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                    };
                    let Some(name) = text_str(request.get("name")) else {
                        return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                    };
                    let args_val = request.get("arguments");
                    let args_ok =
                        args_val.is_none_or(|v| v.is_null() || v.is_string() || v.is_object());
                    if !call_id_re().is_some_and(|re| re.is_match(call_id)) || !args_ok {
                        return Err(CopilotReaderError::unavailable("transcript_unreadable"));
                    }
                    add_tool(
                        &mut turns,
                        &mut pending,
                        &mut completion_tools,
                        &mut finished,
                        request,
                        timestamp.clone(),
                        name,
                        text_str(request.get("intentionSummary")),
                        offset,
                        raw.as_deref(),
                    );
                }
                if data.get("phase").and_then(Value::as_str) == Some("final_answer") {
                    finished = true;
                }
            }
            "tool.execution_start" => {
                let name = text_str(data.get("toolName")).unwrap_or("tool");
                add_tool(
                    &mut turns,
                    &mut pending,
                    &mut completion_tools,
                    &mut finished,
                    &data,
                    timestamp,
                    name,
                    None,
                    offset,
                    raw.as_deref(),
                );
            }
            "tool.execution_complete" => {
                let Some(id) = data.get("toolCallId").and_then(Value::as_str) else {
                    continue;
                };
                let Some(call) = pending.remove(id) else {
                    continue;
                };
                let result_obj = data.get("result").and_then(Value::as_object);
                let output = text_str(result_obj.and_then(|r| r.get("content"))).unwrap_or("");
                let ref_str = match (
                    call.request_at,
                    call.request.as_deref(),
                    offset,
                    raw.as_deref(),
                ) {
                    (Some(req_at), Some(req_raw), Some(res_at), Some(res_raw))
                        if req_raw.len() <= RECORD_MAX && res_raw.len() <= RECORD_MAX =>
                    {
                        output_ref(id, req_at as u64, res_at as u64, req_raw, res_raw)
                    }
                    _ => id.to_string(),
                };

                if let Some(part_obj) = turns
                    .get_mut(call.turn_idx)
                    .and_then(|t| t.parts.get_mut(call.part_idx))
                    .and_then(Value::as_object_mut)
                {
                    let tool_name = part_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut tool_part = ToolPart {
                        name: tool_name,
                        output: String::new(),
                        output_ref: None,
                        output_size: None,
                    };
                    trim_output(&mut tool_part, output, &ref_str, None);
                    part_obj.insert("output".to_string(), Value::String(tool_part.output));
                    if let Some(oref) = tool_part.output_ref {
                        part_obj.insert("output_ref".to_string(), Value::String(oref));
                    }
                    if let Some(osize) = tool_part.output_size {
                        part_obj.insert("output_size".to_string(), json!(osize));
                    }
                    let images = asset_pictures(
                        result_obj.and_then(|r| r.get("binaryResultsForLlm")),
                        Some("image"),
                    );
                    if !images.is_empty()
                        && let Ok(val) = serde_json::to_value(&images)
                    {
                        part_obj.insert("images".to_string(), val);
                    }
                    if data.get("success") == Some(&Value::Bool(false)) {
                        part_obj.insert("error".to_string(), Value::Bool(true));
                    }
                }

                let failed = data.get("success") == Some(&Value::Bool(false));
                if let Some(comp_summary) = completion_tools.remove(id)
                    && !failed
                    && completion.is_none()
                {
                    completion = Some(comp_summary);
                }
            }
            "session.task_complete" => {
                if turns.last().is_some_and(|t| t.role == TurnRole::User) {
                    ensure_assistant(&mut turns, &mut finished, timestamp);
                }
                if let Some(summary) = text_str(data.get("summary")) {
                    completion = Some(summary.to_string());
                }
            }
            "assistant.turn_end" => {
                if let Some(last) = turns.last_mut()
                    && last.role == TurnRole::Assistant
                    && let Some(ts) = timestamp
                {
                    last.end_ts = Some(ts);
                }
            }
            _ => {}
        }
    }

    flush_completion(&mut turns, &mut completion);
    turns.retain(|turn| !turn.parts.is_empty());
    if max_turns > 0 && turns.len() > max_turns {
        let drop_count = turns.len() - max_turns;
        turns.drain(..drop_count);
    }
    Ok(turns)
}

/// Lenient base64 decoder matching Node.js `Buffer.from(s, "base64")`.
fn decode_base64_lenient(input: &str) -> Vec<u8> {
    let mut cleaned = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b == b'=' {
            break;
        }
        if b.is_ascii_alphanumeric() || b == b'+' || b == b'/' {
            cleaned.push(b);
        }
    }
    // Truncate stray single trailing base64 char (cannot form a byte).
    if cleaned.len() % 4 == 1 {
        cleaned.pop();
    }
    STANDARD_NO_PAD.decode(&cleaned).unwrap_or_default()
}

#[cfg(unix)]
fn pread_chunk(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

/// Reads the interned picture named by `ref_str` (`copilot:<sha256>`) from the Copilot transcript at `path`.
#[cfg(unix)]
#[must_use]
pub fn copilot_image(path: &Path, ref_str: &str) -> Option<CopilotImage> {
    let digest = copilot_image_ref_re()?.captures(ref_str)?.get(1)?.as_str();
    let expected_asset_id = format!("sha256:{digest}");
    let file = open_copilot_file(path).ok()?;

    let mut window = vec![0u8; ASSET_WINDOW];
    let mut line_buf: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut position = 0u64;

    let try_line = |raw_bytes: &[u8]| -> Option<CopilotImage> {
        let line = String::from_utf8_lossy(raw_bytes);
        if !line.contains("\"session.binary_asset\"") || !line.contains(digest) {
            return None;
        }
        let entry: Value = serde_json::from_str(&line).ok()?;
        let obj = entry.as_object()?;
        if obj.get("type").and_then(Value::as_str) != Some("session.binary_asset")
            || !copilot_root_record(&entry)
        {
            return None;
        }
        let data = obj.get("data").and_then(Value::as_object)?;
        if data.get("assetId").and_then(Value::as_str) != Some(expected_asset_id.as_str())
            || data.get("type").and_then(Value::as_str) != Some("image")
        {
            return None;
        }
        let mime = data.get("mimeType").and_then(Value::as_str);
        let b64 = data.get("data").and_then(Value::as_str);
        let declared = inline_image_type(mime, b64)?;
        let bytes = decode_base64_lenient(b64?);
        let actual_digest = hex_encode(&Sha256::digest(&bytes));
        if actual_digest != digest || image_type(&bytes) != Some(declared) {
            return None;
        }
        Some(CopilotImage {
            media_type: declared.to_string(),
            bytes,
        })
    };

    loop {
        let count = pread_chunk(&file, &mut window, position).ok()?;
        if count == 0 {
            if !oversized && !line_buf.is_empty() {
                return try_line(&line_buf);
            }
            return None;
        }
        position = position.saturating_add(count as u64);
        let mut at = 0usize;
        while at < count {
            let slice = &window[at..count];
            let newline = slice.iter().position(|&b| b == b'\n');
            let end = newline.unwrap_or(slice.len());
            let segment = &slice[..end];
            if !oversized && line_buf.len() + segment.len() <= ASSET_RECORD_MAX {
                line_buf.extend_from_slice(segment);
            } else {
                oversized = true;
                line_buf.clear();
            }
            if newline.is_none() {
                break;
            }
            if !oversized && let Some(img) = try_line(&line_buf) {
                return Some(img);
            }
            line_buf.clear();
            oversized = false;
            at += end + 1;
        }
    }
}

#[cfg(unix)]
fn record_at(file: &File, position: u64) -> Option<String> {
    let mut chunk = vec![0u8; 64 * 1024];
    let mut out = Vec::new();
    while out.len() <= RECORD_MAX {
        let want = chunk.len().min(RECORD_MAX + 1 - out.len());
        let count = pread_chunk(file, &mut chunk[..want], position + out.len() as u64).ok()?;
        if count == 0 {
            break;
        }
        let slice = &chunk[..count];
        let newline = slice.iter().position(|&b| b == b'\n');
        let end = newline.unwrap_or(count);
        out.extend_from_slice(&slice[..end]);
        if newline.is_some() {
            break;
        }
    }
    if out.len() > RECORD_MAX {
        return None;
    }
    Some(String::from_utf8_lossy(&out).into_owned())
}

fn format_bounded_output(content: &str, output_max: usize) -> String {
    if content.encode_utf16().count() > output_max {
        format!("{}\n… trimmed", slice_utf16(content, output_max))
    } else {
        content.to_string()
    }
}

/// Reads a tool call's full output from a signed offset reference (`<id>@<req>@<res>@<seal>`).
#[cfg(unix)]
#[must_use]
pub fn copilot_offset_output(file: &File, ref_str: &str, output_max: usize) -> Option<String> {
    let caps = output_ref_re()?.captures(ref_str)?;
    let id = caps.get(1)?.as_str();
    let request_text = caps.get(2)?.as_str();
    let result_text = caps.get(3)?.as_str();
    let seal = caps.get(4)?.as_str();

    let request_at = u64::from_str_radix(request_text, 36).ok()?;
    let result_at = u64::from_str_radix(result_text, 36).ok()?;
    if request_at > MAX_SAFE_INTEGER
        || result_at > MAX_SAFE_INTEGER
        || result_at <= request_at
        || to_radix_36(request_at) != request_text
        || to_radix_36(result_at) != result_text
    {
        return None;
    }

    let request = record_at(file, request_at)?;
    let result = record_at(file, result_at)?;
    let expected_hex = output_seal(id, request_at, result_at, &request, &result);
    let expected_bytes = hex_decode(&expected_hex)?;
    let actual_bytes = hex_decode(seal)?;
    if !ct_eq(&expected_bytes, &actual_bytes) {
        return None;
    }

    let asked: Value = serde_json::from_str(&request).ok()?;
    let answered: Value = serde_json::from_str(&result).ok()?;
    if !copilot_root_record(&asked) || !copilot_root_record(&answered) {
        return None;
    }
    let asked_obj = asked.as_object()?;
    let answered_obj = answered.as_object()?;
    let asked_type = asked_obj.get("type").and_then(Value::as_str);
    let asked_data = asked_obj.get("data").and_then(Value::as_object);
    let requested = if asked_type == Some("assistant.message")
        && let Some(reqs) = asked_data
            .and_then(|d| d.get("toolRequests"))
            .and_then(Value::as_array)
    {
        reqs.iter().any(|v| {
            v.as_object()
                .and_then(|o| o.get("toolCallId"))
                .and_then(Value::as_str)
                == Some(id)
        })
    } else {
        asked_type == Some("tool.execution_start")
            && asked_data
                .and_then(|d| d.get("toolCallId"))
                .and_then(Value::as_str)
                == Some(id)
    };
    if !requested
        || answered_obj.get("type").and_then(Value::as_str) != Some("tool.execution_complete")
    {
        return None;
    }
    let completion = answered_obj.get("data").and_then(Value::as_object)?;
    if completion.get("toolCallId").and_then(Value::as_str) != Some(id) {
        return None;
    }
    let content = completion
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("content"))
        .and_then(Value::as_str)?;
    Some(format_bounded_output(content, output_max))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Legacy direct ID lookup scanning forward in 64 KiB reads, bounded to 32 MiB total and 8 MiB per record.
#[must_use]
pub fn copilot_output(file: &mut File, ref_str: &str, output_max: usize) -> Option<String> {
    if !call_id_re()?.is_match(ref_str) {
        return None;
    }
    let needle = serde_json::to_string(ref_str).ok()?.into_bytes();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut pieces: Vec<u8> = Vec::new();
    let mut oversized = false;
    let mut mentions_ref = false;
    let mut overlap: Vec<u8> = Vec::new();
    let mut requested = false;

    enum ConsumeResult {
        Continue,
        Found(Option<String>),
    }

    let consume = |pieces: &[u8],
                   oversized: bool,
                   mentions_ref: bool,
                   requested: &mut bool|
     -> ConsumeResult {
        if oversized {
            return if mentions_ref {
                ConsumeResult::Found(None)
            } else {
                ConsumeResult::Continue
            };
        }
        if !mentions_ref {
            return ConsumeResult::Continue;
        }
        let line = String::from_utf8_lossy(pieces);
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            return ConsumeResult::Continue;
        };
        if !copilot_root_record(&entry) {
            return ConsumeResult::Continue;
        }
        let Some(obj) = entry.as_object() else {
            return ConsumeResult::Continue;
        };
        let Some(data) = obj.get("data").and_then(Value::as_object) else {
            return ConsumeResult::Continue;
        };
        let entry_type = obj.get("type").and_then(Value::as_str);
        if entry_type == Some("assistant.message")
            && let Some(reqs) = data.get("toolRequests").and_then(Value::as_array)
            && reqs.iter().any(|v| {
                v.as_object()
                    .and_then(|o| o.get("toolCallId"))
                    .and_then(Value::as_str)
                    == Some(ref_str)
            })
        {
            *requested = true;
        }
        if entry_type == Some("tool.execution_start")
            && data.get("toolCallId").and_then(Value::as_str) == Some(ref_str)
        {
            *requested = true;
        }
        if entry_type != Some("tool.execution_complete")
            || data.get("toolCallId").and_then(Value::as_str) != Some(ref_str)
        {
            return ConsumeResult::Continue;
        }
        if !*requested {
            return ConsumeResult::Found(None);
        }
        let content = data
            .get("result")
            .and_then(Value::as_object)
            .and_then(|r| r.get("content"))
            .and_then(Value::as_str);
        ConsumeResult::Found(content.map(|c| format_bounded_output(c, output_max)))
    };

    let mut scanned = 0usize;
    while scanned < SCAN_MAX {
        let want = chunk.len().min(SCAN_MAX - scanned);
        let count = file.read(&mut chunk[..want]).ok()?;
        if count == 0 {
            return match consume(&pieces, oversized, mentions_ref, &mut requested) {
                ConsumeResult::Found(res) => res,
                ConsumeResult::Continue => None,
            };
        }
        scanned += count;
        let mut at = 0usize;
        while at < count {
            let slice = &chunk[at..count];
            let newline = slice.iter().position(|&b| b == b'\n');
            let end = newline.unwrap_or(slice.len());
            let segment = &slice[..end];

            if overlap.is_empty() {
                if find_subslice(segment, &needle) {
                    mentions_ref = true;
                }
                let keep_from = segment.len().saturating_sub(needle.len().saturating_sub(1));
                overlap.clear();
                overlap.extend_from_slice(&segment[keep_from..]);
            } else {
                let mut search = Vec::with_capacity(overlap.len() + segment.len());
                search.extend_from_slice(&overlap);
                search.extend_from_slice(segment);
                if find_subslice(&search, &needle) {
                    mentions_ref = true;
                }
                let keep_from = search.len().saturating_sub(needle.len().saturating_sub(1));
                overlap.clear();
                overlap.extend_from_slice(&search[keep_from..]);
            }

            if !oversized && pieces.len() + segment.len() <= RECORD_MAX {
                pieces.extend_from_slice(segment);
            } else {
                oversized = true;
                pieces.clear();
            }

            if newline.is_none() {
                break;
            }
            if let ConsumeResult::Found(res) =
                consume(&pieces, oversized, mentions_ref, &mut requested)
            {
                return res;
            }
            pieces.clear();
            oversized = false;
            mentions_ref = false;
            overlap.clear();
            at += end + 1;
        }
    }

    None
}
