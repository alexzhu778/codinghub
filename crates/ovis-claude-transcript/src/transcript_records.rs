//! Port of `work/ovis/server/transcript-records.ts`.
//!
//! 9-engine pruning applied: `omo-ask` and OmO-only goal/wake branches are removed.
//! Supports Claude, Codex, OMP, Pi, and other retained engines.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::js_blank::{is_js_blank, js_trim, js_trim_end};
use crate::stubs::{ConversationPart, ConversationTurn};
use crate::stubs::{
    JS_WS, OmoTaskResult, SkillActivity, SubagentDetail, TaskNotification, TaskStatus, TextPhase,
    ToolImage, ToolPart, TurnRole, asked_questions, compile_re, inline_image_type,
    json_number_from_f64, omp_blob_digest, omp_blob_image_type, skill_invocation_prompt,
    skill_prompt_message, trim_output, utf16_len, utf16_slice_prefix,
};

pub const MAX_TURNS: usize = 100;
pub const OMO_TASK_RESULT_MAX: usize = 16_000;

pub const PI_PROMPT_IMAGE_REF_PATTERN: &str = r"^pi-prompt:([A-Za-z0-9_.\-]{1,128}):(\d{1,3})$";
pub const PI_IMAGE_REF_PATTERN: &str = r"^pi:([A-Za-z0-9_:.|\-]{1,128}):(\d{1,3})$";
pub const CLAUDE_HANDBACK_POINTER_PATTERN: &str = r#"^This agent's report was delivered to you as a message from "([^"]+)" \(its SubagentHandback call\)"#;

/// Check JavaScript truthiness of an optional JSON value.
#[must_use]
pub(crate) fn is_js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// Extract a JSON object map from a value, returning an empty map for non-objects.
#[must_use]
pub fn record(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn first_string<'a>(values: &[Option<&'a Value>]) -> Option<&'a str> {
    values.iter().find_map(|v| v.and_then(Value::as_str))
}

/// Extract concatenated text from either a plain string or an array of `{ text }` blocks.
#[must_use]
pub fn result_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for part in arr {
                if let Some(s) = part
                    .as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                {
                    out.push_str(s);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn label(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn amount_num(value: Option<&Value>) -> Option<serde_json::Number> {
    let f = value?.as_f64()?;
    json_number_from_f64(f)
}

/// Whether `value` represents a context-clear entry for `source`.
#[must_use]
pub fn is_context_clear(value: &Value, source: &str) -> bool {
    let Some(entry) = value.as_object() else {
        return false;
    };
    if source == "codex-transcript" || source == "scrollback" {
        return false;
    }
    if source != "claude-transcript" {
        return entry.get("type").and_then(Value::as_str) == Some("custom")
            && entry.get("customType").and_then(Value::as_str) == Some("context_clear");
    }
    let Some(message) = entry.get("message").and_then(Value::as_object) else {
        return false;
    };
    if entry.get("type").and_then(Value::as_str) != Some("user")
        || is_js_truthy(entry.get("isMeta"))
        || is_js_truthy(entry.get("isCompactSummary"))
        || message.get("role").and_then(Value::as_str) != Some("user")
    {
        return false;
    }
    let Some(content) = message.get("content").and_then(Value::as_str) else {
        return false;
    };
    static CLEAR_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = CLEAR_RE.get_or_init(|| {
        compile_re(&format!(
            r"^{JS_WS}*<command-name>{JS_WS}*/clear{JS_WS}*</command-name>(?:{JS_WS}*<command-message>clear</command-message>)?(?:{JS_WS}*<command-args>{JS_WS}*</command-args>)?{JS_WS}*$"
        ))
    });
    re.as_ref().is_some_and(|r| r.is_match(content))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticePart {
    pub text: String,
    pub source: Option<String>,
}

impl NoticePart {
    #[must_use]
    pub fn into_conversation_part(self) -> ConversationPart {
        ConversationPart::Notice {
            text: self.text,
            source: self.source,
        }
    }
}

/// Parse `<hc>` / `<hc from="...">` herdr-core notes when they make up the entire prompt.
#[must_use]
pub fn hc_notes(text: &str) -> Option<Vec<NoticePart>> {
    static TAG_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FROM_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let tag_re = TAG_RE
        .get_or_init(|| compile_re(&format!(r"<(/?)hc({JS_WS}[^<>]*)?>")))
        .as_ref()?;
    let from_re = FROM_RE
        .get_or_init(|| compile_re(&format!(r#"(?:^|{JS_WS})from="([^"]*)""#)))
        .as_ref()?;

    let mut notes: Vec<NoticePart> = Vec::new();
    let mut depth: i32 = 0;
    let mut open: usize = 0;
    let mut attributes = "";
    let mut after: usize = 0;

    for cap in tag_re.captures_iter(text) {
        let m0 = cap.get(0)?;
        let is_close = cap.get(1).is_some_and(|m| !m.as_str().is_empty());
        if is_close {
            depth -= 1;
            if depth < 0 {
                return None;
            }
            if depth > 0 {
                continue;
            }
            let body = js_trim(&text[open..m0.start()]);
            if body.is_empty() {
                return None;
            }
            let from = from_re
                .captures(attributes)
                .and_then(|c| c.get(1))
                .map(|m| js_trim(m.as_str()))
                .filter(|s| !s.is_empty());
            let source = match from {
                Some(name) => format!("peer:{name}"),
                None => "hc".to_owned(),
            };
            notes.push(NoticePart {
                text: body.to_owned(),
                source: Some(source),
            });
            after = m0.end();
        } else {
            let prev_depth = depth;
            depth += 1;
            if prev_depth > 0 {
                continue;
            }
            if !is_js_blank(&text[after..m0.start()]) {
                return None;
            }
            attributes = cap.get(2).map_or("", |m| m.as_str());
            open = m0.end();
        }
    }

    if depth != 0 || notes.is_empty() || !is_js_blank(&text[after..]) {
        return None;
    }
    if notes.len() == 1 || notes.iter().all(|n| n.source.as_deref() == Some("hc")) {
        Some(notes)
    } else {
        None
    }
}

/// Expand any user turn whose sole part is text consisting exclusively of `<hc>` notes.
#[must_use]
pub fn with_hc_notes(turns: Vec<ConversationTurn>) -> Vec<ConversationTurn> {
    let mut out = Vec::with_capacity(turns.len());
    for turn in turns {
        let matched = if turn.role == TurnRole::User && turn.parts.len() == 1 {
            match &turn.parts[0] {
                ConversationPart::Text { text, .. } => hc_notes(text),
                _ => None,
            }
        } else {
            None
        };
        if let Some(notes) = matched {
            for note in notes {
                out.push(ConversationTurn {
                    role: turn.role,
                    ts: turn.ts.clone(),
                    end_ts: turn.end_ts.clone(),
                    parts: vec![note.into_conversation_part()],
                });
            }
        } else {
            out.push(turn);
        }
    }
    out
}

/// Extract a Claude Code cross-session peer message notice.
#[must_use]
pub fn claude_peer_notice(value: &Value) -> Option<NoticePart> {
    static ENVELOPE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static FROM_NAME_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let entry = value.as_object()?;
    let is_attachment = entry.get("type").and_then(Value::as_str) == Some("attachment");
    let queued = if is_attachment {
        Some(
            entry
                .get("attachment")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
        )
    } else {
        None
    };

    if let Some(ref q) = queued {
        if q.get("type").and_then(Value::as_str) != Some("queued_command") {
            return None;
        }
    } else if !(entry.get("type").and_then(Value::as_str) == Some("user")
        && entry.get("isMeta").and_then(Value::as_bool) == Some(true))
    {
        return None;
    }

    let origin_val = match queued {
        Some(ref q) => q.get("origin"),
        None => entry.get("origin"),
    };
    let origin = origin_val.and_then(Value::as_object)?;
    if origin.get("kind").and_then(Value::as_str) != Some("peer") {
        return None;
    }

    let envelope = match queued {
        Some(ref q) => q.get("prompt").and_then(Value::as_str),
        None => entry
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str),
    };

    let env_re = ENVELOPE_RE.get_or_init(|| {
        compile_re(r"(?s)<cross-session-message\b([^>]*)>\n?(.*?)\n?</cross-session-message>")
    });
    let from_re = FROM_NAME_RE.get_or_init(|| compile_re(r#"\bfrom-name="([^"]+)""#));

    let parsed = envelope.and_then(|e| env_re.as_ref()?.captures(e));
    let body = origin
        .get("body")
        .and_then(Value::as_str)
        .or_else(|| parsed.as_ref().and_then(|c| c.get(2)).map(|m| m.as_str()))
        .unwrap_or("");
    let name_from_origin = origin
        .get("name")
        .and_then(Value::as_str)
        .map(js_trim)
        .filter(|s| !s.is_empty());
    let name = name_from_origin
        .or_else(|| {
            let attrs = parsed.as_ref()?.get(1)?.as_str();
            from_re
                .as_ref()?
                .captures(attrs)?
                .get(1)
                .map(|m| m.as_str())
        })
        .unwrap_or("");

    if is_js_blank(body) {
        None
    } else {
        Some(NoticePart {
            text: body.to_owned(),
            source: Some(format!("peer:{name}")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeHandback {
    pub task_id: String,
    pub report: String,
}

/// Extract a Claude Code background subagent hand-back report.
#[must_use]
pub fn claude_handback(value: &Value) -> Option<ClaudeHandback> {
    static FRAME_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static LEADING_BLANK_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let entry = value.as_object()?;
    let origin = if entry.get("type").and_then(Value::as_str) == Some("attachment") {
        entry
            .get("attachment")
            .and_then(Value::as_object)
            .and_then(|q| q.get("origin"))
            .and_then(Value::as_object)?
    } else {
        entry.get("origin").and_then(Value::as_object)?
    };
    if origin.get("kind").and_then(Value::as_str) != Some("peer") {
        return None;
    }
    let task_id = origin
        .get("senderTaskId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let body = origin.get("body").and_then(Value::as_str)?;

    let frame_re = FRAME_RE
        .get_or_init(|| compile_re(r"(?s)^\[Subagent hand-back\][^\n]*\n(.*)$"))
        .as_ref()?;
    let cap = frame_re.captures(body)?;
    let raw_body = cap.get(1)?.as_str();

    let unindented = raw_body
        .split('\n')
        .map(|line| line.strip_prefix("  ").unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");

    let blank_re = LEADING_BLANK_RE
        .get_or_init(|| compile_re(r"^(?:[ \t]*\n)+"))
        .as_ref()?;
    let stripped = blank_re.replace(&unindented, "");
    let report = js_trim_end(&stripped);
    if !report.is_empty() && utf16_len(report) <= OMO_TASK_RESULT_MAX {
        Some(ClaudeHandback {
            task_id: task_id.to_owned(),
            report: report.to_owned(),
        })
    } else {
        None
    }
}

/// Extract the sender task id from a `CLAUDE_HANDBACK_POINTER` message if it matches.
#[must_use]
pub fn claude_handback_pointer(text: &str) -> Option<String> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| compile_re(CLAUDE_HANDBACK_POINTER_PATTERN))
        .as_ref()?;
    let cap = re.captures(text)?;
    Some(cap.get(1)?.as_str().to_owned())
}

/// Deduplication key (`from|msg_id`) for a Claude peer message delivery.
#[must_use]
pub fn claude_peer_id(value: &Value) -> Option<String> {
    let entry = value.as_object()?;
    let origin = if entry.get("type").and_then(Value::as_str) == Some("attachment") {
        entry
            .get("attachment")
            .and_then(Value::as_object)
            .and_then(|q| q.get("origin"))
            .and_then(Value::as_object)?
    } else {
        entry.get("origin").and_then(Value::as_object)?
    };
    if origin.get("kind").and_then(Value::as_str) != Some("peer") {
        return None;
    }
    let from = origin
        .get("from")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let msg_id = origin
        .get("msg_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some(format!("{from}|{msg_id}"))
}

/// Normalize Pi/OMP-family message records across provider field-name spellings.
#[must_use]
pub fn pi_message(value: &Value) -> Option<Map<String, Value>> {
    let entry = value.as_object()?;
    let message = entry
        .get("message")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if entry.get("type").and_then(Value::as_str) != Some("message")
        || message.get("display").and_then(Value::as_bool) == Some(false)
        || entry.get("display").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }

    let raw: Vec<Value> = match message.get("content") {
        Some(Value::String(s)) => {
            let mut blk = Map::new();
            blk.insert("type".to_owned(), Value::String("text".to_owned()));
            blk.insert("text".to_owned(), Value::String(s.clone()));
            vec![Value::Object(blk)]
        }
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };

    let content: Vec<Value> = raw
        .into_iter()
        .map(|val| {
            let mut block = record(&val);
            let btype = block.get("type").and_then(Value::as_str).map(str::to_owned);
            if btype.as_deref() == Some("toolCall") {
                let name =
                    first_string(&[block.get("toolName"), block.get("name")]).map(str::to_owned);
                let id = first_string(&[
                    block.get("toolCallId"),
                    block.get("id"),
                    block.get("callId"),
                ])
                .map(str::to_owned);
                let args = block
                    .get("toolInput")
                    .filter(|v| !v.is_null())
                    .or_else(|| block.get("input").filter(|v| !v.is_null()))
                    .or_else(|| block.get("arguments"))
                    .cloned();
                if let Some(n) = name {
                    block.insert("name".to_owned(), Value::String(n));
                } else {
                    block.remove("name");
                }
                if let Some(i) = id {
                    block.insert("id".to_owned(), Value::String(i));
                } else {
                    block.remove("id");
                }
                if let Some(a) = args {
                    block.insert("arguments".to_owned(), a);
                } else {
                    block.remove("arguments");
                }
            } else if btype.as_deref() == Some("toolResult") {
                let id = first_string(&[
                    block.get("toolCallId"),
                    block.get("callId"),
                    block.get("id"),
                ])
                .map(str::to_owned);
                let out = block
                    .get("output")
                    .filter(|v| !v.is_null())
                    .or_else(|| block.get("content").filter(|v| !v.is_null()))
                    .or_else(|| block.get("result"))
                    .cloned();
                if let Some(i) = id {
                    block.insert("toolCallId".to_owned(), Value::String(i));
                } else {
                    block.remove("toolCallId");
                }
                if let Some(o) = out {
                    block.insert("content".to_owned(), o);
                } else {
                    block.remove("content");
                }
            }
            Value::Object(block)
        })
        .collect();

    let mut normalized = message;
    let top_id =
        first_string(&[normalized.get("toolCallId"), normalized.get("callId")]).map(str::to_owned);
    if let Some(i) = top_id {
        normalized.insert("toolCallId".to_owned(), Value::String(i));
    } else {
        normalized.remove("toolCallId");
    }
    normalized.insert("content".to_owned(), Value::Array(content));
    Some(normalized)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiPicture {
    pub media_type: Option<String>,
    pub data: String,
}

fn pi_pictures(content: Option<&Value>, blobs: Option<&Path>) -> Vec<PiPicture> {
    let Some(arr) = content.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for val in arr {
        let Some(image) = val.as_object() else {
            continue;
        };
        if image.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(data) = image.get("data").and_then(Value::as_str) else {
            continue;
        };
        let declared = image
            .get("mimeType")
            .and_then(Value::as_str)
            .or_else(|| image.get("media_type").and_then(Value::as_str));
        if let Some(blob_dir) = blobs
            && data.starts_with("blob:")
        {
            if omp_blob_digest(declared, Some(data)).is_some() {
                let media_type =
                    omp_blob_image_type(blob_dir, declared, Some(data)).map(str::to_owned);
                out.push(PiPicture {
                    media_type,
                    data: data.to_owned(),
                });
            }
            continue;
        }
        if let Some(mt) = inline_image_type(declared, Some(data)) {
            out.push(PiPicture {
                media_type: Some(mt.to_owned()),
                data: data.to_owned(),
            });
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiResult {
    pub id: String,
    pub text: String,
    pub error: bool,
    pub images: Vec<Option<String>>,
}

/// Extract tool results from a normalized Pi/OMP message.
#[must_use]
pub fn pi_results(message: &Map<String, Value>, blobs: Option<&Path>) -> Vec<PiResult> {
    let blocks: Vec<Map<String, Value>> =
        if message.get("role").and_then(Value::as_str) == Some("toolResult") {
            vec![message.clone()]
        } else if let Some(arr) = message.get("content").and_then(Value::as_array) {
            arr.iter()
                .filter_map(|b| {
                    let m = b.as_object()?;
                    if m.get("type").and_then(Value::as_str) == Some("toolResult") {
                        Some(m.clone())
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

    let mut out = Vec::new();
    for block in blocks {
        let Some(id) = block.get("toolCallId").and_then(Value::as_str) else {
            continue;
        };
        let images = pi_pictures(block.get("content"), blobs)
            .into_iter()
            .map(|p| p.media_type)
            .collect();
        out.push(PiResult {
            id: id.to_owned(),
            text: result_text(block.get("content")),
            error: block.get("isError").and_then(Value::as_bool) == Some(true),
            images,
        });
    }
    out
}

#[must_use]
pub fn is_valid_pi_prompt_image_ref(s: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_re(PI_PROMPT_IMAGE_REF_PATTERN))
        .as_ref()
        .is_some_and(|r| r.is_match(s))
}

#[must_use]
pub fn is_valid_pi_image_ref(s: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_re(PI_IMAGE_REF_PATTERN))
        .as_ref()
        .is_some_and(|r| r.is_match(s))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiPromptImage {
    pub media_type: String,
    pub ref_id: String,
    pub data: String,
}

/// Extract inline or blob images from a Pi/OMP user prompt entry.
#[must_use]
pub fn pi_prompt_images(
    entry: &Value,
    message: &Map<String, Value>,
    blobs: Option<&Path>,
) -> Vec<PiPromptImage> {
    let Some(id) = entry
        .as_object()
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    if message.get("role").and_then(Value::as_str) != Some("user")
        || !message.get("content").is_some_and(Value::is_array)
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (index, pic) in pi_pictures(message.get("content"), blobs)
        .into_iter()
        .enumerate()
    {
        let ref_id = format!("pi-prompt:{id}:{index}");
        if let Some(media_type) = pic.media_type
            && is_valid_pi_prompt_image_ref(&ref_id)
        {
            out.push(PiPromptImage {
                media_type,
                ref_id,
                data: pic.data,
            });
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiImageBlock {
    pub media_type: String,
    pub data: String,
}

/// Retrieve a specific image block from a normalized Pi/OMP tool result message.
#[must_use]
pub fn pi_image_block(
    message: &Map<String, Value>,
    tool_call_id: &str,
    index: usize,
) -> Option<PiImageBlock> {
    let blocks: Vec<&Map<String, Value>> =
        if message.get("role").and_then(Value::as_str) == Some("toolResult") {
            vec![message]
        } else if let Some(arr) = message.get("content").and_then(Value::as_array) {
            arr.iter()
                .filter_map(|b| {
                    let m = b.as_object()?;
                    if m.get("type").and_then(Value::as_str) == Some("toolResult") {
                        Some(m)
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

    let block = blocks
        .into_iter()
        .find(|b| b.get("toolCallId").and_then(Value::as_str) == Some(tool_call_id))?;
    let pic = pi_pictures(block.get("content"), None)
        .into_iter()
        .nth(index)?;
    let media_type = pic.media_type.filter(|s| !s.is_empty())?;
    Some(PiImageBlock {
        media_type,
        data: pic.data,
    })
}

fn is_irc_custom_type(s: &str) -> bool {
    matches!(s, "irc:incoming" | "irc:autoreply" | "irc:relay")
}

/// Extract a Pi/OMP `custom_message` notice.
#[must_use]
pub fn pi_notice(value: &Value) -> Option<NoticePart> {
    static OPEN_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static CLOSE_RE: OnceLock<Option<Regex>> = OnceLock::new();

    let entry = value.as_object()?;
    if entry.get("type").and_then(Value::as_str) != Some("custom_message")
        || entry.get("display").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }
    let content = entry.get("content").and_then(Value::as_str)?;
    let custom_type = entry.get("customType").and_then(Value::as_str);
    let attribution = entry.get("attribution");
    if (attribution.and_then(Value::as_str) == Some("agent") || attribution.is_none())
        && custom_type.is_some_and(is_irc_custom_type)
    {
        return None;
    }
    if custom_type == Some("harness_digest") {
        return None;
    }
    let open_re = OPEN_RE
        .get_or_init(|| compile_re(&format!(r"^<system-notice>{JS_WS}*")))
        .as_ref()?;
    let close_re = CLOSE_RE
        .get_or_init(|| compile_re(&format!(r"{JS_WS}*</system-notice>$")))
        .as_ref()?;
    let trimmed = js_trim(content);
    let no_open = open_re.replace(trimmed, "");
    let no_close = close_re.replace(&no_open, "");
    let text = js_trim(&no_close);
    if text.is_empty() {
        return None;
    }
    Some(NoticePart {
        text: text.to_owned(),
        source: custom_type.map(str::to_owned),
    })
}

fn grouped_texts(text: &str, agents: &[String]) -> Vec<String> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut starts: Vec<usize> = Vec::with_capacity(agents.len());
    for (index, agent) in agents.iter().enumerate() {
        if agent.is_empty() {
            return Vec::new();
        }
        let from = starts.last().map_or(0, |last| last + 1);
        let prefix = format!("{}. {agent}", index + 1);
        let Some(at) = lines
            .iter()
            .enumerate()
            .skip(from)
            .find_map(|(n, line)| line.starts_with(&prefix).then_some(n))
        else {
            return Vec::new();
        };
        starts.push(at);
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, &start)| {
            let end = starts.get(index + 1).copied().unwrap_or(lines.len());
            js_trim(&lines[start..end].join("\n")).to_owned()
        })
        .collect()
}

/// Extract Pi `pi-subagents` completion results from a `subagent-notify` `custom_message`.
#[must_use]
pub fn pi_subagent_results(
    value: &Value,
    titles: &HashMap<String, String>,
) -> Option<Vec<OmoTaskResult>> {
    let entry = value.as_object()?;
    if entry.get("type").and_then(Value::as_str) != Some("custom_message")
        || entry.get("customType").and_then(Value::as_str) != Some("subagent-notify")
    {
        return None;
    }
    let details = entry.get("details").and_then(Value::as_object)?;
    let runs = details.get("runs").and_then(Value::as_array)?;
    let said = entry
        .get("content")
        .and_then(Value::as_str)
        .map_or("", |c| {
            let head = c.split("\n\nParent action:").next().unwrap_or(c);
            js_trim(head)
        });
    let texts: Vec<String> = if runs.len() == 1 {
        vec![said.to_owned()]
    } else {
        let agents: Vec<String> = runs
            .iter()
            .map(|r| label(r.as_object().and_then(|o| o.get("agent"))).unwrap_or_default())
            .collect();
        grouped_texts(said, &agents)
    };

    let mut tasks = Vec::new();
    for (index, val) in runs.iter().enumerate() {
        let run = record(val);
        let agent = label(run.get("agent"));
        let Some(raw) = label(run.get("status")) else {
            continue;
        };
        let id = label(run.get("runId")).unwrap_or_else(|| index.to_string());
        let result = texts.get(index).cloned().unwrap_or_default();
        let status = match raw.as_str() {
            "completed" => TaskStatus::Completed,
            "paused" | "stopped" => TaskStatus::Cancelled,
            _ => TaskStatus::Failed,
        };
        let title = titles
            .get(&id)
            .cloned()
            .or_else(|| agent.clone())
            .unwrap_or_else(|| id.clone());
        let cut = utf16_len(&result) > OMO_TASK_RESULT_MAX;
        let clipped = utf16_slice_prefix(&result, OMO_TASK_RESULT_MAX).to_owned();
        tasks.push(OmoTaskResult {
            id,
            title,
            agent,
            model: None,
            status,
            duration_ms: amount_num(run.get("durationMs")),
            turns: None,
            tool_calls: None,
            tokens: None,
            result: clipped,
            result_cut: cut.then_some(true),
        });
    }
    if tasks.is_empty() { None } else { Some(tasks) }
}

/// Build a task-result card for a finished Claude Code subagent.
#[must_use]
pub fn agent_task_result(
    notice: &TaskNotification,
    detail: Option<&SubagentDetail>,
) -> OmoTaskResult {
    static AGENT_TITLE_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = AGENT_TITLE_RE.get_or_init(|| compile_re(r#"^Agent "(.*)""#));
    let title = detail
        .and_then(|d| d.title.clone())
        .or_else(|| {
            re.as_ref()
                .and_then(|r| r.captures(&notice.summary))
                .and_then(|c| c.get(1))
                .map(|m| js_trim(m.as_str()).to_owned())
        })
        .unwrap_or_else(|| notice.task_id.clone());
    let cut = utf16_len(&notice.result) > OMO_TASK_RESULT_MAX;
    let clipped = utf16_slice_prefix(&notice.result, OMO_TASK_RESULT_MAX).to_owned();
    OmoTaskResult {
        id: notice.task_id.clone(),
        title,
        agent: detail.and_then(|d| d.agent.clone()),
        model: None,
        status: notice.status,
        duration_ms: None,
        turns: None,
        tool_calls: None,
        tokens: None,
        result: clipped,
        result_cut: cut.then_some(true),
    }
}

/// Compute the 1-line summary (capped at 120 UTF-16 code units) for a tool call.
#[must_use]
pub fn tool_summary(name: &str, input: &Map<String, Value>) -> String {
    if name == "task" {
        let items: Vec<Map<String, Value>> = match input.get("tasks").and_then(Value::as_array) {
            Some(arr) => arr.iter().map(record).collect(),
            None => vec![input.clone()],
        };
        let titles: Vec<String> = items
            .iter()
            .filter_map(|item| {
                label(item.get("task_summary")).or_else(|| label(item.get("description")))
            })
            .collect();
        if !titles.is_empty() {
            let joined = titles.join(" \u{00b7} ");
            return utf16_slice_prefix(&joined, 120).to_owned();
        }
    }
    if name == "subagent"
        && let Some(said) = label(input.get("label")).or_else(|| label(input.get("task")))
    {
        return utf16_slice_prefix(&said, 120).to_owned();
    }
    if let Some(asked) = asked_questions(name, input) {
        let joined = asked
            .iter()
            .map(|q| q.question.as_str())
            .collect::<Vec<_>>()
            .join(" \u{00b7} ");
        return utf16_slice_prefix(&joined, 120).to_owned();
    }
    let said = if input.get("code").is_some_and(Value::is_string) {
        label(input.get("summary"))
    } else if input.get("command").is_some_and(Value::is_string)
        || input.get("prompt").is_some_and(Value::is_string)
    {
        label(input.get("description"))
    } else {
        None
    };
    if let Some(s) = said {
        return utf16_slice_prefix(&s, 120).to_owned();
    }
    let first = [
        "command",
        "file_path",
        "notebook_path",
        "path",
        "pattern",
        "description",
        "url",
    ]
    .iter()
    .find_map(|key| input.get(*key).filter(|v| !v.is_null()));
    if let Some(Value::String(s)) = first {
        utf16_slice_prefix(s, 120).to_owned()
    } else {
        name.to_owned()
    }
}

/// Streaming transcript parser interface shared by OMP/Pi and Claude parsers.
pub trait TranscriptParser {
    fn write(&mut self, text: &str);
    fn snapshot(&self, tail: &str) -> Vec<ConversationTurn>;
}

#[derive(Debug, Clone, Default)]
pub struct OmpTranscriptOptions {
    pub images: bool,
    pub blobs: Option<PathBuf>,
    pub call_ids: bool,
    pub task_titles: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone)]
struct InternalTurn {
    id: u64,
    turn: ConversationTurn,
}

#[derive(Debug, Clone)]
struct OmpParseState {
    next_turn_id: u64,
    turns: Vec<InternalTurn>,
    pending: HashMap<String, (u64, usize)>,
    task_titles: HashMap<String, String>,
    settled: bool,
}

impl OmpParseState {
    fn new(options: &OmpTranscriptOptions) -> Self {
        Self {
            next_turn_id: 1,
            turns: Vec::new(),
            pending: HashMap::new(),
            task_titles: options.task_titles.clone().unwrap_or_default(),
            settled: false,
        }
    }

    fn push_turn(&mut self, turn: ConversationTurn) -> u64 {
        let id = self.next_turn_id;
        self.next_turn_id += 1;
        self.turns.push(InternalTurn { id, turn });
        id
    }

    fn assistant_turn_idx(&mut self, ts: Option<&str>) -> usize {
        if let Some(last) = self.turns.last()
            && last.turn.role == TurnRole::Assistant
            && !self.settled
        {
            return self.turns.len() - 1;
        }
        let id = self.next_turn_id;
        self.next_turn_id += 1;
        self.turns.push(InternalTurn {
            id,
            turn: ConversationTurn {
                role: TurnRole::Assistant,
                ts: ts.map(str::to_owned),
                end_ts: None,
                parts: Vec::new(),
            },
        });
        self.turns.len() - 1
    }

    fn tool_part_mut(&mut self, turn_id: u64, part_idx: usize) -> Option<&mut ToolPart> {
        let entry = self.turns.iter_mut().find(|t| t.id == turn_id)?;
        match entry.turn.parts.get_mut(part_idx)? {
            ConversationPart::Tool(tool) => Some(tool),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OmpTranscriptParser {
    state: OmpParseState,
    images: bool,
    call_ids: bool,
    blobs: Option<PathBuf>,
}

impl OmpTranscriptParser {
    #[must_use]
    pub fn new(options: OmpTranscriptOptions) -> Self {
        Self {
            state: OmpParseState::new(&options),
            images: options.images,
            call_ids: options.call_ids,
            blobs: options.blobs,
        }
    }

    fn apply_results(&mut self, message: &Map<String, Value>) {
        let blobs = self.blobs.as_deref();
        for result in pi_results(message, blobs) {
            let Some((turn_id, part_idx)) = self.state.pending.remove(&result.id) else {
                continue;
            };
            let run_id_from_msg = message
                .get("details")
                .and_then(Value::as_object)
                .and_then(|d| label(d.get("runId")));
            let mut title_update: Option<(String, String)> = None;
            if let Some(tool) = self.state.tool_part_mut(turn_id, part_idx) {
                if tool.name == "subagent"
                    && let Some(run_id) = run_id_from_msg
                    && tool.summary != tool.name
                {
                    title_update = Some((run_id, tool.summary.clone()));
                }
                trim_output(tool, &result.text, &result.id, None);
                if result.error {
                    tool.error = Some(true);
                }
                if self.images && !result.images.is_empty() {
                    let named: Vec<ToolImage> = result
                        .images
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, media_type)| {
                            let media_type = media_type?;
                            let ref_id = format!("pi:{}:{index}", result.id);
                            if is_valid_pi_image_ref(&ref_id) {
                                Some(ToolImage { media_type, ref_id })
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !named.is_empty() {
                        tool.images = Some(named);
                    }
                }
            }
            if let Some((run_id, title)) = title_update {
                self.state.task_titles.insert(run_id, title);
            }
        }
    }

    fn write_line(&mut self, line: &str) {
        if is_js_blank(line) {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if !entry.is_object() {
            return;
        }
        if is_context_clear(&entry, "omp-transcript") {
            self.state.turns.clear();
            self.state.pending.clear();
            return;
        }
        let timestamp = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned);

        if let Some(skill_prompt) = skill_prompt_message(&entry) {
            let mut parts = vec![ConversationPart::Text {
                text: skill_prompt.request,
                phase: None,
                failed: None,
            }];
            for skill in skill_prompt.skills {
                parts.push(ConversationPart::Skill { skill });
            }
            self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts,
            });
            return;
        }

        if let Some(notice) = pi_notice(&entry) {
            self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts: vec![notice.into_conversation_part()],
            });
            return;
        }

        if let Some(results) = pi_subagent_results(&entry, &self.state.task_titles) {
            self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts: vec![ConversationPart::TaskResult { tasks: results }],
            });
            return;
        }

        if entry.get("type").and_then(Value::as_str) == Some("compaction") {
            if let Some(summary) = entry.get("summary").and_then(Value::as_str)
                && !is_js_blank(summary)
            {
                let (tokens_before, tokens_after, tokens_saved) = compaction_tokens(&entry);
                self.state.push_turn(ConversationTurn {
                    role: TurnRole::User,
                    ts: timestamp,
                    end_ts: None,
                    parts: vec![ConversationPart::Compact {
                        text: summary.to_owned(),
                        tokens_before,
                        tokens_after,
                        tokens_saved,
                    }],
                });
            }
            return;
        }

        let Some(message) = pi_message(&entry) else {
            return;
        };

        let role = message.get("role").and_then(Value::as_str);
        if role != Some("assistant") {
            self.apply_results(&message);
        }

        if role == Some("user") {
            let pictures: Vec<ConversationPart> = if self.images {
                pi_prompt_images(&entry, &message, self.blobs.as_deref())
                    .into_iter()
                    .map(|p| ConversationPart::Image {
                        media_type: p.media_type,
                        ref_id: p.ref_id,
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let prompt = match message.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|part| {
                        let obj = part.as_object()?;
                        if obj.get("type").and_then(Value::as_str) == Some("text") {
                            let s = obj.get("text").and_then(Value::as_str)?;
                            (!s.is_empty()).then_some(s)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };

            if prompt.is_empty() {
                if !pictures.is_empty() {
                    self.state.push_turn(ConversationTurn {
                        role: TurnRole::User,
                        ts: timestamp,
                        end_ts: None,
                        parts: pictures,
                    });
                }
                return;
            }

            let invocation = skill_invocation_prompt(&prompt);
            let (asked, skills): (String, Vec<SkillActivity>) = match invocation {
                None => (prompt, Vec::new()),
                Some(inv) => {
                    let text = if inv.request.is_empty() {
                        inv.skills
                            .iter()
                            .map(|s| format!("/skill:{}", s.name))
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        inv.request
                    };
                    (text, inv.skills)
                }
            };

            let mut parts = pictures;
            parts.push(ConversationPart::Text {
                text: asked,
                phase: None,
                failed: None,
            });
            for skill in skills {
                parts.push(ConversationPart::Skill { skill });
            }
            self.state.push_turn(ConversationTurn {
                role: TurnRole::User,
                ts: timestamp,
                end_ts: None,
                parts,
            });
            return;
        }

        if role == Some("assistant")
            && let Some(content_arr) = message.get("content").and_then(Value::as_array)
        {
            let turn_idx = self.state.assistant_turn_idx(timestamp.as_deref());
            let turn_id = self.state.turns[turn_idx].id;
            if let Some(ref ts) = timestamp
                && !ts.is_empty()
            {
                self.state.turns[turn_idx].turn.end_ts = Some(ts.clone());
            }
            let stop_reason = message.get("stopReason").and_then(Value::as_str);

            for block in content_arr {
                let Some(b) = block.as_object() else {
                    continue;
                };
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            self.state.turns[turn_idx]
                                .turn
                                .parts
                                .push(ConversationPart::Text {
                                    text: t.to_owned(),
                                    phase: (stop_reason == Some("stop"))
                                        .then_some(TextPhase::FinalAnswer),
                                    failed: None,
                                });
                        }
                    }
                    Some("thinking") => {
                        let thinking = b
                            .get("thinking")
                            .and_then(Value::as_str)
                            .or_else(|| b.get("text").and_then(Value::as_str))
                            .unwrap_or("");
                        if !thinking.is_empty() {
                            self.state.turns[turn_idx].turn.parts.push(
                                ConversationPart::Thinking {
                                    text: thinking.to_owned(),
                                },
                            );
                        }
                    }
                    Some("toolCall") => {
                        if let Some(name) = b.get("name").and_then(Value::as_str) {
                            let input_val = b
                                .get("arguments")
                                .filter(|v| v.is_object() || v.is_array())
                                .cloned()
                                .unwrap_or_else(|| Value::Object(Map::new()));
                            let input_map = record(&input_val);
                            let summary = match b.get("intent").and_then(Value::as_str) {
                                Some(intent) if !intent.is_empty() => intent.to_owned(),
                                _ => tool_summary(name, &input_map),
                            };
                            let call_id_raw = b.get("id").and_then(Value::as_str);
                            let part = ToolPart {
                                name: name.to_owned(),
                                summary: utf16_slice_prefix(&summary, 120).to_owned(),
                                input: serde_json::to_string_pretty(&input_val)
                                    .unwrap_or_else(|_| "{}".to_owned()),
                                output: String::new(),
                                error: None,
                                skill: None,
                                output_ref: None,
                                output_size: None,
                                images: None,
                                call_id: if self.call_ids {
                                    call_id_raw.map(str::to_owned)
                                } else {
                                    None
                                },
                                state: None,
                            };
                            let part_idx = self.state.turns[turn_idx].turn.parts.len();
                            self.state.turns[turn_idx]
                                .turn
                                .parts
                                .push(ConversationPart::Tool(part));
                            if let Some(id) = call_id_raw {
                                self.state
                                    .pending
                                    .insert(id.to_owned(), (turn_id, part_idx));
                            }
                        }
                    }
                    _ => {}
                }
            }

            // A provider can place a result beside its call in the same assistant record.
            self.apply_results(&message);

            if stop_reason == Some("error")
                && let Some(err_msg) = message.get("errorMessage").and_then(Value::as_str)
                && !err_msg.is_empty()
            {
                self.state.turns[turn_idx]
                    .turn
                    .parts
                    .push(ConversationPart::Text {
                        text: format!("Error: {err_msg}"),
                        phase: None,
                        failed: Some(true),
                    });
            }
            self.state.settled = stop_reason == Some("stop");
        }
    }
}

impl TranscriptParser for OmpTranscriptParser {
    fn write(&mut self, text: &str) {
        for line in text.split('\n') {
            self.write_line(line);
        }
    }

    fn snapshot(&self, tail: &str) -> Vec<ConversationTurn> {
        if !is_js_blank(tail) {
            let mut preview = self.clone();
            preview.write(tail);
            return preview
                .state
                .turns
                .into_iter()
                .map(|t| t.turn)
                .filter(|t| !t.parts.is_empty())
                .collect();
        }
        self.state
            .turns
            .iter()
            .map(|t| t.turn.clone())
            .filter(|t| !t.parts.is_empty())
            .collect()
    }
}

fn compaction_tokens(entry: &Value) -> (Option<u64>, Option<u64>, Option<u64>) {
    let count = |val: Option<&Value>| -> Option<u64> {
        let n = val?.as_u64()?;
        (n > 0 && n <= 9_007_199_254_740_991).then_some(n)
    };
    let obj = entry.as_object();
    let before = count(obj.and_then(|o| o.get("tokensBefore")));
    let after = count(obj.and_then(|o| o.get("tokensAfter")));
    let saved = count(
        obj.and_then(|o| o.get("details"))
            .and_then(Value::as_object)
            .and_then(|d| d.get("structuralYield"))
            .and_then(Value::as_object)
            .and_then(|sy| sy.get("savedTokens")),
    );
    (before, after, saved)
}

#[must_use]
pub fn create_omp_transcript_parser(options: OmpTranscriptOptions) -> OmpTranscriptParser {
    OmpTranscriptParser::new(options)
}

#[must_use]
pub fn parse_omp_transcript(
    text: &str,
    max_turns: usize,
    options: OmpTranscriptOptions,
) -> Vec<ConversationTurn> {
    let mut parser = OmpTranscriptParser::new(options);
    parser.write(text);
    let mut turns: Vec<ConversationTurn> = parser
        .state
        .turns
        .into_iter()
        .map(|t| t.turn)
        .filter(|t| !t.parts.is_empty())
        .collect();
    if max_turns > 0 && turns.len() > max_turns {
        turns.drain(0..turns.len() - max_turns);
    }
    turns
}
