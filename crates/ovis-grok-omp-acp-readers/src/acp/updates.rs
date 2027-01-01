//! ACP / Grok `session/update` projection (`server/acp/updates.ts`).

use crate::error::ReaderError;
use crate::json_order::{JsonObject, JsonValue, as_record, object_to_json_string};
use crate::protocol::{
    ConversationPart, ConversationTurn, SkillActivity, ToolEdit, ToolImage, decode_base64_lenient,
    grok_prompt_skill, inline_image_type, legacy_edit_text, sha256_base64url, sha256_hex,
    skill_document, slice_utf16_prefix, tool_summary, trim_output,
};
use indexmap::{IndexMap, IndexSet};

/// One normalized update event fed into [`project_updates`].
#[derive(Debug, Clone, PartialEq)]
pub struct UpdateEvent {
    pub update: JsonObject,
    pub ts: Option<String>,
}

/// An inline raster picture extracted from a prompt or tool update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    pub media_type: String,
    pub data: String,
}

/// Options controlling [`project_updates`].
pub struct ProjectionOptions<'a> {
    pub keeper: bool,
    pub whole_call: Option<&'a str>,
    pub image_ref: &'a mut dyn FnMut(&Picture) -> String,
    pub output_ref: &'a mut dyn FnMut(&str, &str) -> String,
}

/// Computes the lowercase hex SHA-256 digest of base64-decoded picture bytes (`digestOf`).
#[must_use]
pub fn digest_of(data: &str) -> String {
    sha256_hex(&decode_base64_lenient(data))
}

fn output_text(value: Option<&JsonValue>) -> String {
    let Some(val) = value else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut pieces = Vec::new();
    for item in arr {
        let block = as_record(Some(item));
        let content = as_record(block.get("content"));
        let piece = if block.get("type").and_then(JsonValue::as_str) == Some("content")
            && content.get("type").and_then(JsonValue::as_str) == Some("text")
            && let Some(text) = content.get("text").and_then(JsonValue::as_str)
        {
            text.to_string()
        } else if block.get("type").and_then(JsonValue::as_str) == Some("terminal")
            && block
                .get("terminalId")
                .and_then(JsonValue::as_str)
                .is_some()
        {
            object_to_json_string(&block)
        } else {
            String::new()
        };
        if !piece.is_empty() {
            pieces.push(piece);
        }
    }
    pieces.join("\n")
}

fn pictures(blocks: &[&JsonValue]) -> Vec<Picture> {
    let mut out = Vec::new();
    for block in blocks {
        let Some(image) = block.as_object() else {
            continue;
        };
        if image.get("type").and_then(JsonValue::as_str) != Some("image") {
            continue;
        }
        let Some(data) = image.get("data").and_then(JsonValue::as_str) else {
            continue;
        };
        let declared = image.get("mimeType").and_then(JsonValue::as_str);
        if let Some(media_type) = inline_image_type(declared, data) {
            out.push(Picture {
                media_type: media_type.to_string(),
                data: data.to_string(),
            });
        }
    }
    out
}

/// Extracts all valid raster pictures from a single `session/update` payload (`updatePictures`).
#[must_use]
pub fn update_pictures(u: &JsonObject) -> Vec<Picture> {
    let kind = u.get("sessionUpdate").and_then(JsonValue::as_str);
    if kind == Some("user_message_chunk") {
        let hide = u
            .get("_meta")
            .and_then(|m| m.get("hideFromScrollback"))
            .and_then(JsonValue::as_bool)
            == Some(true);
        if hide {
            return Vec::new();
        }
        return match u.get("content") {
            Some(c) => pictures(&[c]),
            None => Vec::new(),
        };
    }
    if !matches!(kind, Some("tool_call" | "tool_call_update")) {
        return Vec::new();
    }
    let Some(content_arr) = u.get("content").and_then(JsonValue::as_array) else {
        return Vec::new();
    };
    let mut inner = Vec::new();
    for block in content_arr {
        if let Some(obj) = block.as_object()
            && obj.get("type").and_then(JsonValue::as_str) == Some("content")
            && let Some(c) = obj.get("content")
        {
            inner.push(c);
        }
    }
    pictures(&inner)
}

struct ActiveCall {
    fields: JsonObject,
    turn_idx: usize,
    part_idx: usize,
    diffs: IndexMap<String, ToolEdit>,
}

fn append_text(turn: &mut ConversationTurn, value: Option<&JsonValue>) {
    let Some(s) = value.and_then(JsonValue::as_str) else {
        return;
    };
    if s.is_empty() {
        return;
    }
    if let Some(ConversationPart::Text { text, .. }) = turn.parts.last_mut() {
        text.push_str(s);
    } else {
        turn.parts.push(ConversationPart::Text {
            text: s.to_string(),
            phase: None,
            failed: None,
        });
    }
}

/// Projects a stream of ACP / Grok `session/update` events into [`ConversationTurn`]s (`projectUpdates`).
///
/// # Errors
/// Returns [`ReaderError::GrokUnavailable`] when a `rewind_marker`, malformed prompt index,
/// missing call seed, or duplicate `tool_call` is encountered.
pub fn project_updates<I>(
    events: I,
    options: &mut ProjectionOptions<'_>,
) -> Result<Vec<ConversationTurn>, ReaderError>
where
    I: IntoIterator<Item = Option<UpdateEvent>>,
{
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut user_idx: Option<usize> = None;
    let mut assistant_idx: Option<usize> = None;
    let mut prompt: Option<i64> = None;
    let mut calls: IndexMap<String, ActiveCall> = IndexMap::new();
    let mut prompt_skills: IndexMap<usize, SkillActivity> = IndexMap::new();

    for event in events {
        let Some(event) = event else {
            continue;
        };
        let u = event.update;
        let meta = as_record(u.get("_meta"));
        let session_update = u.get("sessionUpdate").and_then(JsonValue::as_str);

        if session_update == Some("rewind_marker") {
            return Err(ReaderError::GrokUnavailable);
        }
        if session_update == Some("turn_completed") {
            if let Some(a_idx) = assistant_idx
                && let Some(ConversationPart::Text { phase, .. }) = turns[a_idx].parts.last_mut()
            {
                *phase = Some("final_answer".to_string());
            }
            assistant_idx = None;
            continue;
        }
        if session_update == Some("user_message_chunk") {
            let index = if options.keeper {
                0
            } else {
                meta.get("promptIndex")
                    .and_then(JsonValue::as_safe_int)
                    .ok_or(ReaderError::GrokUnavailable)?
            };
            if user_idx.is_none() || prompt != Some(index) {
                prompt = Some(index);
                turns.push(ConversationTurn {
                    role: "user".to_string(),
                    ts: event.ts.clone(),
                    end_ts: None,
                    parts: Vec::new(),
                });
                user_idx = Some(turns.len() - 1);
                assistant_idx = None;
                calls.clear();
            }
            if let Some(u_idx) = user_idx {
                let hide =
                    meta.get("hideFromScrollback").and_then(JsonValue::as_bool) == Some(true);
                if !hide {
                    let content_text = u.get("content").and_then(|c| c.get("text"));
                    append_text(&mut turns[u_idx], content_text);
                    if !options.keeper
                        && let Some(skill) = grok_prompt_skill(u.get("content"))
                    {
                        prompt_skills.insert(u_idx, skill);
                    }
                }
                for picture in update_pictures(&u) {
                    let r#ref = (options.image_ref)(&picture);
                    turns[u_idx].parts.push(ConversationPart::Image {
                        media_type: picture.media_type,
                        r#ref,
                    });
                }
            }
            continue;
        }

        let plan = options.keeper
            && session_update == Some("plan")
            && u.get("entries").and_then(JsonValue::as_array).is_some();
        let thought = options.keeper && session_update == Some("agent_thought_chunk");
        if !plan
            && !thought
            && !matches!(
                session_update,
                Some("agent_message_chunk" | "tool_call" | "tool_call_update")
            )
        {
            continue;
        }
        if prompt.is_none() && !options.keeper {
            return Err(ReaderError::GrokUnavailable);
        }
        let a_idx = match assistant_idx {
            Some(idx) => idx,
            None => {
                turns.push(ConversationTurn {
                    role: "assistant".to_string(),
                    ts: event.ts.clone(),
                    end_ts: None,
                    parts: Vec::new(),
                });
                let idx = turns.len() - 1;
                assistant_idx = Some(idx);
                idx
            }
        };
        if let Some(ts) = event.ts {
            turns[a_idx].end_ts = Some(ts);
        }
        if plan {
            let mut obj = JsonObject::new();
            if let Some(entries) = u.get("entries") {
                obj.insert("todos".to_string(), entries.clone());
            }
            turns[a_idx].parts.push(ConversationPart::Tool {
                name: "plan".to_string(),
                summary: String::new(),
                input: object_to_json_string(&obj),
                output: String::new(),
                error: None,
                edits: None,
                skill: None,
                output_ref: None,
                output_size: None,
                images: None,
                call_id: None,
                state: None,
            });
            continue;
        }
        if thought {
            if let Some(val) = u
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(JsonValue::as_str)
                && !val.is_empty()
            {
                if let Some(ConversationPart::Thinking { text }) = turns[a_idx].parts.last_mut() {
                    text.push_str(val);
                } else {
                    turns[a_idx].parts.push(ConversationPart::Thinking {
                        text: val.to_string(),
                    });
                }
            }
            continue;
        }
        if session_update == Some("agent_message_chunk") {
            let text_val = u.get("content").and_then(|c| c.get("text"));
            append_text(&mut turns[a_idx], text_val);
            continue;
        }

        let Some(id) = u
            .get("toolCallId")
            .and_then(JsonValue::as_str)
            .map(ToString::to_string)
        else {
            if options.keeper {
                continue;
            }
            return Err(ReaderError::GrokUnavailable);
        };

        let is_new = if options.keeper {
            !calls.contains_key(&id)
        } else {
            session_update == Some("tool_call")
        };
        if is_new {
            if calls.contains_key(&id) {
                return Err(ReaderError::GrokUnavailable);
            }
            turns[a_idx].parts.push(ConversationPart::Tool {
                name: String::new(),
                summary: String::new(),
                input: String::new(),
                output: String::new(),
                error: None,
                edits: None,
                skill: None,
                output_ref: None,
                output_size: None,
                images: None,
                call_id: None,
                state: None,
            });
            let part_idx = turns[a_idx].parts.len() - 1;
            calls.insert(
                id.clone(),
                ActiveCall {
                    fields: JsonObject::new(),
                    turn_idx: a_idx,
                    part_idx,
                    diffs: IndexMap::new(),
                },
            );
        }

        let Some(call) = calls.get_mut(&id) else {
            return Err(ReaderError::GrokUnavailable);
        };

        for (key, value) in &u {
            if value.is_null()
                && (matches!(key.as_str(), "rawInput" | "rawOutput" | "name")
                    || (session_update == Some("tool_call_update")
                        && matches!(key.as_str(), "kind" | "status")))
            {
                continue;
            }
            call.fields.insert(key.clone(), value.clone());
        }

        let fields = &call.fields;
        let input = as_record(fields.get("rawInput"));
        let xai_name = fields
            .get("_meta")
            .and_then(|m| m.get("x.ai/tool"))
            .and_then(|t| t.get("name"));
        let name_val = fields.get("name").or(xai_name);
        let computed_name = if let Some(s) = name_val.and_then(JsonValue::as_str) {
            s.to_string()
        } else if fields.get("kind").and_then(JsonValue::as_str) == Some("search")
            && let Some(variant @ ("WebSearch" | "XSearch")) =
                input.get("variant").and_then(JsonValue::as_str)
        {
            variant.to_string()
        } else if let Some(kind_str) = fields.get("kind").and_then(JsonValue::as_str) {
            kind_str.to_string()
        } else {
            id.clone()
        };

        let computed_summary = match fields.get("title").and_then(JsonValue::as_str) {
            Some(title) if !title.is_empty() => slice_utf16_prefix(title, 120).to_string(),
            _ => tool_summary(&computed_name, &input),
        };

        let computed_input = match fields.get("rawInput") {
            Some(JsonValue::String(s)) => s.clone(),
            None => String::new(),
            Some(other) => other.to_json_string(),
        };

        let status = fields.get("status").and_then(JsonValue::as_str);
        let computed_error = Some(status == Some("failed"));
        let computed_call_id = if options.keeper {
            Some(id.clone())
        } else {
            None
        };
        let computed_state = if options.keeper {
            Some(
                match status {
                    Some("failed") => "error",
                    Some("completed") => "ok",
                    _ => "pending",
                }
                .to_string(),
            )
        } else {
            None
        };

        let computed_skill = if computed_name == "read_file" {
            skill_document(input.get("target_file")).map(|mut s| {
                s.status = match status {
                    Some("completed") => "loaded",
                    Some("failed") => "failed",
                    _ => "requested",
                }
                .to_string();
                s
            })
        } else {
            None
        };

        if let Some(content_arr) = fields.get("content").and_then(JsonValue::as_array) {
            for val in content_arr {
                let block = as_record(Some(val));
                if block.get("type").and_then(JsonValue::as_str) != Some("diff") {
                    continue;
                }
                let Some(path) = block.get("path").and_then(JsonValue::as_str) else {
                    continue;
                };
                let Some(new_text) = block.get("newText").and_then(JsonValue::as_str) else {
                    continue;
                };
                let old_text = match block.get("oldText") {
                    None | Some(JsonValue::Null) => "",
                    Some(JsonValue::String(s)) => s.as_str(),
                    Some(_) => continue,
                };
                let edit = ToolEdit {
                    path: path.to_string(),
                    before: old_text.to_string(),
                    after: new_text.to_string(),
                };
                let key =
                    sha256_base64url(serde_json::to_string(&edit).unwrap_or_default().as_bytes());
                call.diffs.insert(key, edit);
            }
        }

        let computed_edits = if call.diffs.is_empty() {
            None
        } else {
            Some(call.diffs.values().cloned().collect::<Vec<_>>())
        };

        let edit_text = legacy_edit_text(computed_edits.as_deref());
        let content_text = output_text(fields.get("content"));
        let combined_output = match (edit_text.is_empty(), content_text.is_empty()) {
            (true, true) => String::new(),
            (false, true) => edit_text,
            (true, false) => content_text,
            (false, false) => format!("{edit_text}\n{content_text}"),
        };

        let mut img_keys: IndexSet<String> = IndexSet::new();
        for picture in update_pictures(fields) {
            let r#ref = (options.image_ref)(&picture);
            img_keys.insert(format!("{}\0{}", picture.media_type, r#ref));
        }
        let computed_images = if img_keys.is_empty() {
            None
        } else {
            Some(
                img_keys
                    .into_iter()
                    .filter_map(|k| {
                        let sep = k.find('\0')?;
                        Some(ToolImage {
                            media_type: k[..sep].to_string(),
                            r#ref: k[sep + 1..].to_string(),
                        })
                    })
                    .collect(),
            )
        };

        let (final_output, output_ref, output_size) = if options.whole_call == Some(id.as_str()) {
            let utf16_len: usize = combined_output.chars().map(char::len_utf16).sum();
            let out = if utf16_len > 2_000_000 {
                format!(
                    "{}\n… trimmed",
                    slice_utf16_prefix(&combined_output, 2_000_000)
                )
            } else {
                combined_output
            };
            (out, None, None)
        } else {
            let r#ref = (options.output_ref)(&id, &combined_output);
            trim_output(&computed_name, &combined_output, r#ref, None)
        };

        if let Some(ConversationPart::Tool {
            name,
            summary,
            input,
            output,
            error,
            edits,
            skill,
            output_ref: o_ref,
            output_size: o_size,
            images,
            call_id,
            state,
        }) = turns
            .get_mut(call.turn_idx)
            .and_then(|t| t.parts.get_mut(call.part_idx))
        {
            *name = computed_name;
            *summary = computed_summary;
            *input = computed_input;
            *output = final_output;
            *error = computed_error;
            *edits = computed_edits;
            *skill = computed_skill;
            *o_ref = output_ref;
            *o_size = output_size;
            *images = computed_images;
            *call_id = computed_call_id;
            *state = computed_state;
        }
    }

    for (u_idx, skill) in prompt_skills {
        if let Some(turn) = turns.get_mut(u_idx) {
            turn.parts.push(ConversationPart::Skill { skill });
        }
    }

    turns.retain(|t| !t.parts.is_empty());
    Ok(turns)
}
