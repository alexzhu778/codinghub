//! Transcript asset lookups: tool outputs and inline/blob/prompt/tool images for the 9 supported engines.
//!
//! Mirrors `transcriptToolOutput`, `piToolOutput`, `outputInText`, `activeHistoryText`,
//! `transcriptImage`, `codexPromptImage`, `codexToolImage`, `piTranscriptImage`, and
//! `ompTranscriptImage` in `ovis/server/conversation.ts:2963-3952`.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ovis_agent_rules::claude_code_mode::{
    POLL_TOOL, REPL_TOOL, repl_deliveries, repl_dispatched, repl_output, virtual_call_output,
};
use ovis_agent_rules::skill_activity::skill_prompt_message;
use ovis_claude_transcript::claude_transcript::{
    claude_image_type, claude_result_text, entry_host_tool_results, is_host_handoff,
    is_valid_claude_image_ref,
};
use ovis_claude_transcript::transcript_records::{
    is_context_clear, is_valid_pi_image_ref, is_valid_pi_prompt_image_ref, pi_image_block,
    pi_message, pi_notice, pi_prompt_images, pi_results,
};
use ovis_codex_rollout_parser::{
    codex_history_segments, codex_output_text, default_codex_home, read_range,
};
use ovis_conv_normalize::{RevisionStat, RevisionTracker, StreamSource};
use ovis_conv_pagination::{TranscriptState, build_transcript_stream, read_stream};
use ovis_conversation_and_ledgers::codex_images::{
    DataUrlPictureScan, InlinePictureScan, MAX_IMAGE_BYTES, TranscriptSegment,
    codex_output_picture, codex_transcript_image, omp_blob_anchor, omp_blob_digest,
    omp_blob_picture, parse_codex_tool_image_ref,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    FileIdValue, FileIdentity, bind_file, open_bound, read_bound,
};
use ovis_grok_omp_acp_readers::grok::{grok_tool_output, parse_grok_image_ref};
use ovis_kimi_grok_stores::kimi::kimi_tool_output;
use ovis_pi_codex_readers::pi_tree::{BoundFiles, PiIndexCache};
use ovis_pi_omp_stores::omp::omp_blob_store;
use regex::Regex;
use serde_json::{Map, Value};

#[cfg(unix)]
use ovis_conv_normalize::authorized_file;

/// Maximum byte/character length returned by tool-output lookups before truncation.
pub const TOOL_OUTPUT_MAX: usize = 2_000_000;

/// Maximum base64 text length allowed for inline pictures.
pub const PICTURE_TEXT_BYTES: usize = ((MAX_IMAGE_BYTES + 3) * 4) / 3;

/// Resolved image payload returned by conversation/transcript image lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptPicture {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

fn tool_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^[A-Za-z0-9_:.-]{1,128}$").expect("static tool ref regex")
    })
}

fn claude_image_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?i)^([0-9a-f-]{8,64}):(\d{1,3})(?::(\d{1,3}))?$")
            .expect("static claude image ref regex")
    })
}

fn pi_image_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^pi:([A-Za-z0-9_:.|\-]{1,128}):(\d{1,3})$").expect("static pi image ref regex")
    })
}

fn pi_prompt_image_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^pi-prompt:([A-Za-z0-9_.\-]{1,128}):(\d{1,3})$")
            .expect("static pi prompt image ref regex")
    })
}

fn opencode_image_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^opencode:[A-Za-z0-9_.-]{1,128}:[A-Za-z0-9_.-]{1,128}$")
            .expect("static opencode image ref regex")
    })
}

fn agy_media_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^agy:[A-Za-z0-9_./:@-]{1,256}$").expect("static agy media ref regex")
    })
}

/// Validates a tool output reference string.
#[must_use]
pub fn is_valid_tool_ref(ref_id: &str) -> bool {
    tool_ref_re().is_match(ref_id)
}

/// Validates whether `ref_id` matches any supported image reference format across the 9 engines.
#[must_use]
pub fn is_supported_image_ref(ref_id: &str) -> bool {
    is_valid_claude_image_ref(ref_id)
        || ovis_conversation_and_ledgers::codex_images::is_codex_image_ref(ref_id)
        || parse_codex_tool_image_ref(ref_id).is_some()
        || is_valid_pi_image_ref(ref_id)
        || is_valid_pi_prompt_image_ref(ref_id)
        || opencode_image_ref_re().is_match(ref_id)
        || parse_grok_image_ref(ref_id).is_some()
        || agy_media_ref_re().is_match(ref_id)
}

/// Helper matching `readAuthorized` in `ovis/server/conversation.ts:3658-3663`.
pub fn read_authorized<T>(path: &Path, read: impl FnOnce() -> Option<T>) -> Option<T> {
    #[cfg(unix)]
    {
        let auth = authorized_file(path, false)?;
        let identity = FileIdentity {
            dev: FileIdValue::Unsigned(auth.dev),
            ino: FileIdValue::Unsigned(auth.ino),
        };
        read_bound(&[(path.to_path_buf(), identity)], read)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        read()
    }
}

/// Trims a string to at most `TOOL_OUTPUT_MAX` bytes on a UTF-8 boundary
/// with the `\n… trimmed` suffix matching `conversation.ts`.
#[must_use]
pub fn trim_tool_output(output: String) -> String {
    if output.len() <= TOOL_OUTPUT_MAX {
        return output;
    }
    let mut end = TOOL_OUTPUT_MAX;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… trimmed", &output[..end])
}

/// Returns the portion of `text` after the last `/clear` or `context_clear` record.
///
/// Mirrors `activeHistoryText` in `ovis/server/conversation.ts:3942-3952`.
#[must_use]
pub fn active_history_text(text: &str, source: StreamSource) -> &str {
    if source == StreamSource::CodexTranscript {
        return text;
    }
    let source_str = source.as_str();
    let mut start = 0usize;
    let mut offset = 0usize;
    for line in text.split('\n') {
        if (line.contains("context_clear") || line.contains("/clear"))
            && let Ok(parsed) = serde_json::from_str::<Value>(line)
            && is_context_clear(&parsed, source_str)
        {
            start = (offset + line.len() + 1).min(text.len());
        }
        offset = (offset + line.len() + 1).min(text.len());
    }
    &text[start..]
}

/// Extracts the full tool output for `ref_id` from raw transcript text.
///
/// Mirrors `outputInText` in `ovis/server/conversation.ts:3874-3939`.
#[must_use]
pub fn output_in_text(source: StreamSource, text: &str, ref_id: &str) -> Option<String> {
    let active = active_history_text(text, source);
    let needle = serde_json::to_string(ref_id).ok()?;
    let host_needle = format!("id={ref_id}):");
    let mut native: Option<String> = None;
    let mut script_eval: Option<(u64, Vec<String>, HashSet<String>)> = None;
    let mut tool_name: Option<String> = None;

    for line in active.split('\n') {
        if let Some((eval_id, ref mut parts, ref mut seen)) = script_eval
            && line.contains("repl-eval")
        {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let entry_type = entry.get("type").and_then(Value::as_str);
            let mut delivered = Vec::new();
            if entry_type == Some("attachment")
                && entry
                    .get("attachment")
                    .and_then(|a| a.get("type"))
                    .and_then(Value::as_str)
                    == Some("poll_events")
            {
                if let Some(envelopes) = entry
                    .get("attachment")
                    .and_then(|a| a.get("envelopes"))
                    .and_then(Value::as_array)
                {
                    for env in envelopes {
                        if let Some(s) = env.as_str() {
                            delivered.extend(repl_deliveries(s, true).outputs);
                        }
                    }
                }
            } else if entry_type == Some("user")
                && let Some(content) = entry
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
            {
                for block in content {
                    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
                        let text = claude_result_text(block.get("content"));
                        delivered.extend(repl_deliveries(&text, false).outputs);
                    }
                }
            }
            for out in delivered {
                let key = out.at.unwrap_or_else(|| seen.len().to_string());
                if out.eval != eval_id || seen.contains(&key) {
                    continue;
                }
                seen.insert(key);
                if !out.output.is_empty() {
                    parts.push(out.output);
                }
            }
            continue;
        }

        if !(line.contains(&needle)
            || (source == StreamSource::ClaudeTranscript && line.contains(&host_needle)))
        {
            continue;
        }

        let Ok(entry_val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(entry) = entry_val.as_object() else {
            continue;
        };

        let mut output: Option<String> = None;

        if source == StreamSource::ClaudeTranscript {
            let content = entry.get("message").and_then(|m| m.get("content"));
            let host_results = entry_host_tool_results(entry, content);
            let host = host_results.into_iter().rfind(|r| r.id == ref_id);
            let content_arr = content.and_then(Value::as_array);

            if entry.get("type").and_then(Value::as_str) == Some("assistant")
                && let Some(arr) = content_arr
                && let Some(use_block) = arr.iter().find(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && b.get("id").and_then(Value::as_str) == Some(ref_id)
                })
            {
                tool_name = use_block
                    .get("name")
                    .and_then(Value::as_str)
                    .map(String::from);
            }

            if let Some(h) = host {
                if let Some(arr) = content_arr {
                    let slice = arr
                        .get(h.header.saturating_add(1)..h.end.min(arr.len()))
                        .unwrap_or(&[]);
                    output = Some(claude_result_text(Some(&Value::Array(slice.to_vec()))));
                }
            } else if native.is_none()
                && let Some(arr) = content_arr
                && let Some(res_block) = arr.iter().find(|b| {
                    b.get("type").and_then(Value::as_str) == Some("tool_result")
                        && b.get("tool_use_id").and_then(Value::as_str) == Some(ref_id)
                })
                && let Some(res_obj) = res_block.as_object()
                && !is_host_handoff(res_obj)
            {
                let mut text_out = claude_result_text(res_obj.get("content"));
                let is_error = res_obj.get("is_error").and_then(Value::as_bool) == Some(true);
                let is_repl = tool_name.as_deref() == Some(REPL_TOOL) && !is_error;
                let dispatched = if is_repl {
                    repl_dispatched(&text_out)
                } else {
                    None
                };
                let own = if is_repl && dispatched.is_none() {
                    repl_output(&text_out)
                } else {
                    None
                };
                let other = if tool_name.as_deref() == Some(POLL_TOOL) {
                    repl_deliveries(&text_out, false).other
                } else {
                    Vec::new()
                };

                if let Some(eval_id) = dispatched {
                    script_eval = Some((eval_id, Vec::new(), HashSet::new()));
                } else if let Some(own_res) = own {
                    text_out = own_res.output.clone();
                    if let Some(eval_id) = own_res.eval {
                        let initial = if own_res.output.is_empty() {
                            Vec::new()
                        } else {
                            vec![own_res.output]
                        };
                        script_eval = Some((eval_id, initial, HashSet::new()));
                    }
                } else if !other.is_empty() {
                    text_out = other.join("\n\n");
                } else if text_out.is_empty()
                    && let Some(virt) = virtual_call_output(&entry_val)
                {
                    text_out = virt;
                }
                native = Some(text_out);
            }
        } else if source == StreamSource::CodexTranscript {
            if let Some(payload) = entry.get("payload").and_then(Value::as_object) {
                let ptype = payload.get("type").and_then(Value::as_str);
                if matches!(
                    ptype,
                    Some("function_call_output" | "custom_tool_call_output")
                ) && payload.get("call_id").and_then(Value::as_str) == Some(ref_id)
                {
                    output = payload.get("output").map(codex_output_text);
                }
            }
        } else if let Some(message) = pi_message(&entry_val) {
            output = pi_results(&message, None)
                .into_iter()
                .find(|r| r.id == ref_id)
                .map(|r| r.text);
        }

        if let Some(found) = output {
            return Some(trim_tool_output(found));
        }
    }

    if let Some((_, parts, _)) = script_eval
        && !parts.is_empty()
    {
        native = Some(parts.join("\n"));
    }
    native.map(trim_tool_output)
}

/// Looks up a Pi tool output strictly on the active branch (ignoring abandoned `/tree` branches).
///
/// Mirrors `piToolOutput` in `ovis/server/conversation.ts:3670-3686`.
#[must_use]
pub fn pi_tool_output(path: &Path, ref_id: &str) -> Option<String> {
    let size = fs::metadata(path).ok()?.len();
    let mut cache = PiIndexCache::new();
    let bound: Option<&BoundFiles> = None;
    let segments = cache.branch_segments(path, size, bound).ok()??;
    if segments.is_empty() {
        return None;
    }
    let needle = serde_json::to_string(ref_id).ok()?;
    let lines = cache.branch_records(path, size, bound).ok()?;
    let mut output: Option<String> = None;
    for line in lines {
        if line.contains("context_clear")
            && let Ok(parsed) = serde_json::from_str::<Value>(&line)
            && is_context_clear(&parsed, "pi-transcript")
        {
            output = None;
            continue;
        }
        if output.is_none() && line.contains(&needle) {
            output = output_in_text(StreamSource::PiTranscript, &line, ref_id);
        }
    }
    output
}

/// Reads the full tool output for `ref_id` from a supported file-based [`StreamSource`].
///
/// Mirrors `transcriptToolOutput` in `ovis/server/conversation.ts:3567-3652`.
#[must_use]
pub fn transcript_tool_output(
    source: StreamSource,
    path: &Path,
    ref_id: &str,
    codex_home: Option<&Path>,
) -> Option<String> {
    if !is_valid_tool_ref(ref_id) {
        return None;
    }
    if source == StreamSource::AgyTranscript {
        return None;
    }
    if source == StreamSource::CodexTranscript {
        let home = codex_home
            .map(Path::to_path_buf)
            .unwrap_or_else(default_codex_home);
        let segments = codex_history_segments(path, Some(&home)).ok()?;
        for segment in segments {
            if let Some(identity) = segment.identity {
                bind_file(&segment.path, identity);
            }
            let Ok(text) = read_range(&segment.path, 0, segment.end) else {
                continue;
            };
            if let Some(found) = output_in_text(source, &text, ref_id) {
                return Some(found);
            }
        }
        return None;
    }
    if source == StreamSource::GrokTranscript {
        return read_authorized(path, || grok_tool_output(path, ref_id));
    }
    if source == StreamSource::PiTranscript {
        return pi_tool_output(path, ref_id);
    }
    if source == StreamSource::KimiTranscript {
        return read_authorized(path, || {
            kimi_tool_output(path, ref_id, TOOL_OUTPUT_MAX)
                .ok()
                .flatten()
        });
    }
    read_authorized(path, || {
        let mut file = open_bound(path).ok()?;
        let mut text = String::new();
        file.read_to_string(&mut text).ok()?;
        output_in_text(source, &text, ref_id)
    })
}

/// Reads an image referenced by a Codex prompt across the rollout's history chain.
///
/// Mirrors `codexPromptImage` in `ovis/server/conversation.ts:2968-2974`.
#[must_use]
pub fn codex_prompt_image(
    path: &Path,
    ref_id: &str,
    cwd: &Path,
    codex_home: Option<&Path>,
) -> Option<TranscriptPicture> {
    #[cfg(unix)]
    let auth = authorized_file(path, false)?;
    #[cfg(unix)]
    let auth_id = FileIdentity {
        dev: FileIdValue::Unsigned(auth.dev),
        ino: FileIdValue::Unsigned(auth.ino),
    };

    let home = codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(default_codex_home);

    #[cfg(unix)]
    let segments = read_bound(&[(path.to_path_buf(), auth_id)], || {
        codex_history_segments(path, Some(&home)).ok()
    })?;
    #[cfg(not(unix))]
    let segments = codex_history_segments(path, Some(&home)).ok()?;

    let mapped: Vec<TranscriptSegment> = segments
        .into_iter()
        .map(|seg| {
            #[cfg(unix)]
            let identity = if seg.path == path {
                Some(auth_id)
            } else {
                seg.identity
            };
            #[cfg(not(unix))]
            let identity = seg.identity;
            TranscriptSegment {
                path: seg.path,
                end: seg.end,
                identity,
            }
        })
        .collect();

    let resolved = codex_transcript_image(&mapped, ref_id, cwd)?;
    Some(TranscriptPicture {
        media_type: resolved.media_type,
        bytes: resolved.bytes,
    })
}

/// Reads an image from a Codex tool output (`codex-tool:<call_id>:<nth>`).
///
/// Mirrors `codexToolImage` in `ovis/server/conversation.ts:3831-3872`.
#[must_use]
pub fn codex_tool_image(
    path: &Path,
    ref_id: &str,
    codex_home: Option<&Path>,
) -> Option<TranscriptPicture> {
    let (call_id, nth) = parse_codex_tool_image_ref(ref_id)?;
    read_authorized(path, || {
        let stat = RevisionStat::from_path(path).ok()?;
        let mut revisions = RevisionTracker::new();
        let mut pi_cache = PiIndexCache::new();
        let stream = build_transcript_stream(
            StreamSource::CodexTranscript,
            path,
            stat,
            codex_home,
            None,
            &mut revisions,
            &mut pi_cache,
        )
        .ok()?;
        let raw = read_stream(&stream, stream.floor, stream.length).ok()?;
        let text = String::from_utf8_lossy(&raw);
        let mut open = false;
        for line in text.split('\n') {
            if !line.contains(call_id) {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if entry.get("type").and_then(Value::as_str) != Some("response_item") {
                continue;
            }
            let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
                continue;
            };
            if payload.get("call_id").and_then(Value::as_str) != Some(call_id) {
                continue;
            }
            match payload.get("type").and_then(Value::as_str) {
                Some("function_call" | "custom_tool_call") => {
                    open = true;
                }
                Some("function_call_output" | "custom_tool_call_output") if open => {
                    open = false;
                    let mut place = 0usize;
                    if let Some(arr) = payload.get("output").and_then(Value::as_array) {
                        for item in arr {
                            if item.get("type").and_then(Value::as_str) != Some("input_image") {
                                continue;
                            }
                            let Some(url) = item.get("image_url").and_then(Value::as_str) else {
                                continue;
                            };
                            if url.len() > PICTURE_TEXT_BYTES + 64 {
                                continue;
                            }
                            let mut scan = DataUrlPictureScan::new();
                            scan.push(url);
                            if scan.media_type().is_none() {
                                continue;
                            }
                            if place == nth {
                                let pic = codex_output_picture(item)?;
                                let bytes = BASE64_STANDARD.decode(&pic.data).ok()?;
                                return Some(TranscriptPicture {
                                    media_type: pic.media_type.to_string(),
                                    bytes,
                                });
                            }
                            place += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        None
    })
}

/// Reads an image from a Claude transcript (`claude:<uuid>:<index>[:<nested>]`),
/// respecting `/clear` boundaries, rewind branches, and drawn tool-call rules.
///
/// Mirrors `transcriptImage` in `ovis/server/conversation.ts:3258-3476`.
#[must_use]
pub fn transcript_image(path: &Path, ref_id: &str) -> Option<TranscriptPicture> {
    let caps = claude_image_ref_re().captures(ref_id)?;
    let uuid = caps.get(1)?.as_str();
    let index: usize = caps.get(2)?.as_str().parse().ok()?;
    let nested: Option<usize> = caps.get(3).and_then(|m| m.as_str().parse().ok());

    read_authorized(path, || {
        let stat = RevisionStat::from_path(path).ok()?;
        let mut revisions = RevisionTracker::new();
        let mut pi_cache = PiIndexCache::new();
        let mut stream = build_transcript_stream(
            StreamSource::ClaudeTranscript,
            path,
            stat,
            None,
            None,
            &mut revisions,
            &mut pi_cache,
        )
        .ok()?;
        let mut state = TranscriptState::new();
        let path_str = path.to_string_lossy();
        state
            .apply_history_boundary(&path_str, &mut stream, StreamSource::ClaudeTranscript)
            .ok()?;

        let raw = read_stream(&stream, stream.floor, stream.length).ok()?;
        let text = String::from_utf8_lossy(&raw);
        let lines: Vec<&str> = text.split('\n').collect();

        for (line_idx, line) in lines.iter().enumerate() {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(obj) = entry.as_object() else {
                continue;
            };
            if obj.get("uuid").and_then(Value::as_str) != Some(uuid)
                || obj.get("type").and_then(Value::as_str) != Some("user")
                || obj.get("isMeta").and_then(Value::as_bool) == Some(true)
                || obj.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let Some(content) = obj
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            let block = content.get(index)?;
            let image_val = if let Some(nested_idx) = nested {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    return None;
                }
                let call_id = block.get("tool_use_id").and_then(Value::as_str)?;
                for prev in content.iter().take(index) {
                    if prev.get("type").and_then(Value::as_str) == Some("tool_result")
                        && prev.get("tool_use_id").and_then(Value::as_str) == Some(call_id)
                    {
                        return None;
                    }
                }
                if !answers_drawn_call(&lines[..line_idx], call_id) {
                    return None;
                }
                block
                    .get("content")
                    .and_then(Value::as_array)?
                    .get(nested_idx)?
            } else {
                block
            };

            let data = image_val
                .get("source")
                .and_then(|s| s.get("data"))
                .and_then(Value::as_str)?;
            if data.len() > PICTURE_TEXT_BYTES {
                return None;
            }
            let media_type = claude_image_type(image_val)?;
            let bytes = BASE64_STANDARD.decode(data).ok()?;
            return Some(TranscriptPicture {
                media_type: media_type.to_string(),
                bytes,
            });
        }
        None
    })
}

fn answers_drawn_call(preceding_lines: &[&str], call_id: &str) -> bool {
    let mut open = false;
    for line in preceding_lines {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("isMeta").and_then(Value::as_bool) == Some(true)
            || obj.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let entry_type = obj.get("type").and_then(Value::as_str);
        let Some(content) = obj
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            let btype = block.get("type").and_then(Value::as_str);
            if entry_type == Some("assistant")
                && btype == Some("tool_use")
                && block.get("name").and_then(Value::as_str).is_some()
            {
                let id_str = match block.get("id") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                if id_str == call_id {
                    open = true;
                }
            } else if entry_type == Some("user")
                && btype == Some("tool_result")
                && block.get("tool_use_id").and_then(Value::as_str) == Some(call_id)
            {
                open = false;
            }
        }
    }
    open
}

/// Reads an image from a Pi transcript (`pi:<call_id>:<nth>` or `pi-prompt:<entry_id>:<nth>`)
/// strictly on the active branch after the last `context_clear`.
///
/// Mirrors `piTranscriptImage` in `ovis/server/conversation.ts:3694-3728`.
#[must_use]
pub fn pi_transcript_image(path: &Path, ref_id: &str) -> Option<TranscriptPicture> {
    let (is_tool, id, nth) = if let Some(caps) = pi_image_ref_re().captures(ref_id) {
        (
            true,
            caps.get(1)?.as_str().to_string(),
            caps.get(2)?.as_str().parse::<usize>().ok()?,
        )
    } else if let Some(caps) = pi_prompt_image_ref_re().captures(ref_id) {
        (
            false,
            caps.get(1)?.as_str().to_string(),
            caps.get(2)?.as_str().parse::<usize>().ok()?,
        )
    } else {
        return None;
    };

    let size = fs::metadata(path).ok()?.len();
    let mut cache = PiIndexCache::new();
    let bound: Option<&BoundFiles> = None;
    let segments = cache.branch_segments(path, size, bound).ok()??;
    if segments.is_empty() {
        return None;
    }

    let lines = cache.branch_records(path, size, bound).ok()?;
    let mut open = false;
    let mut found: Option<(String, String)> = None;

    for line in lines {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if is_context_clear(&entry, "pi-transcript") {
            open = false;
            found = None;
            continue;
        }
        if found.is_some() {
            continue;
        }
        if skill_prompt_message(&entry).is_some()
            || pi_notice(&entry).is_some()
            || entry.get("type").and_then(Value::as_str) == Some("compaction")
        {
            continue;
        }
        let Some(message) = pi_message(&entry) else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str);
        if is_tool {
            if role == Some("assistant")
                && message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|b| {
                            b.get("type").and_then(Value::as_str) == Some("toolCall")
                                && b.get("name").and_then(Value::as_str).is_some()
                                && b.get("id").and_then(Value::as_str) == Some(id.as_str())
                        })
                    })
            {
                open = true;
            }
            if open && pi_results(&message, None).iter().any(|r| r.id == id) {
                open = false;
                if let Some(img) = pi_image_block(&message, &id, nth) {
                    found = Some((img.media_type, img.data));
                }
            }
        } else if role == Some("user")
            && entry.get("id").and_then(Value::as_str) == Some(id.as_str())
        {
            for pic in pi_prompt_images(&entry, &message, None) {
                if pic.ref_id == ref_id {
                    found = Some((pic.media_type, pic.data));
                    break;
                }
            }
        }
    }

    let (media_type, data) = found?;
    let bytes = BASE64_STANDARD.decode(&data).ok()?;
    Some(TranscriptPicture { media_type, bytes })
}

/// Reads an image from an OMP transcript (`pi:<call_id>:<nth>` or `pi-prompt:<entry_id>:<nth>`),
/// supporting both inline base64 images and descriptor-anchored OMP blob store references.
///
/// Mirrors `ompTranscriptImage` in `ovis/server/conversation.ts:3738-3823` (for `omp-transcript` only).
#[must_use]
pub fn omp_transcript_image(
    path: &Path,
    ref_id: &str,
    given_anchor: Option<Option<&str>>,
) -> Option<TranscriptPicture> {
    let (is_tool, id, nth) = if let Some(caps) = pi_image_ref_re().captures(ref_id) {
        (
            true,
            caps.get(1)?.as_str().to_string(),
            caps.get(2)?.as_str().parse::<usize>().ok()?,
        )
    } else if let Some(caps) = pi_prompt_image_ref_re().captures(ref_id) {
        (
            false,
            caps.get(1)?.as_str().to_string(),
            caps.get(2)?.as_str().parse::<usize>().ok()?,
        )
    } else {
        return None;
    };

    read_authorized(path, || {
        let blobs_str = omp_blob_store(&path.to_string_lossy());
        let blobs_path = blobs_str.as_deref().map(Path::new);
        let anchor: Option<String> = match (blobs_path, given_anchor) {
            (None, _) => None,
            (Some(b), None) => omp_blob_anchor(Some(b)).map(|a| a.identity),
            (Some(_), Some(a)) => a.map(String::from),
        };

        let stat = RevisionStat::from_path(path).ok()?;
        let mut revisions = RevisionTracker::new();
        let mut pi_cache = PiIndexCache::new();
        let mut stream = build_transcript_stream(
            StreamSource::OmpTranscript,
            path,
            stat,
            None,
            None,
            &mut revisions,
            &mut pi_cache,
        )
        .ok()?;
        let mut state = TranscriptState::new();
        let path_str = path.to_string_lossy();
        state
            .apply_history_boundary(&path_str, &mut stream, StreamSource::OmpTranscript)
            .ok()?;

        let raw = read_stream(&stream, stream.floor, stream.length).ok()?;
        let text = String::from_utf8_lossy(&raw);

        let mut open = false;
        let mut found: Option<TranscriptPicture> = None;

        for line in text.split('\n') {
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if !entry.is_object() {
                continue;
            }
            if is_context_clear(&entry, "omp-transcript") {
                open = false;
                found = None;
                continue;
            }
            if found.is_some() {
                continue;
            }
            if skill_prompt_message(&entry).is_some()
                || pi_notice(&entry).is_some()
                || entry.get("type").and_then(Value::as_str) == Some("compaction")
            {
                continue;
            }
            let Some(message) = pi_message(&entry) else {
                continue;
            };
            let role = message.get("role").and_then(Value::as_str);

            let content: Option<&Value> = if is_tool {
                if role == Some("assistant")
                    && message
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|arr| {
                            arr.iter().any(|b| {
                                b.get("type").and_then(Value::as_str) == Some("toolCall")
                                    && b.get("name").and_then(Value::as_str).is_some()
                                    && b.get("id").and_then(Value::as_str) == Some(id.as_str())
                            })
                        })
                {
                    open = true;
                }
                if !open {
                    continue;
                }
                find_omp_tool_result_content(&message, &id).inspect(|_| {
                    open = false;
                })
            } else if role == Some("user")
                && entry.get("id").and_then(Value::as_str) == Some(id.as_str())
            {
                message.get("content")
            } else {
                None
            };

            if let Some(c) = content {
                found = extract_omp_picture(c, blobs_path, anchor.as_deref(), nth);
            }
        }

        found
    })
}

fn find_omp_tool_result_content<'a>(
    message: &'a Map<String, Value>,
    call_id: &str,
) -> Option<&'a Value> {
    if message.get("role").and_then(Value::as_str) == Some("toolResult") {
        if message.get("toolCallId").and_then(Value::as_str) == Some(call_id) {
            return message.get("content");
        }
        return None;
    }
    let arr = message.get("content").and_then(Value::as_array)?;
    for block in arr {
        if block.get("type").and_then(Value::as_str) == Some("toolResult")
            && block.get("toolCallId").and_then(Value::as_str) == Some(call_id)
        {
            return block.get("content");
        }
    }
    None
}

fn extract_omp_picture(
    content: &Value,
    blobs: Option<&Path>,
    anchor: Option<&str>,
    nth: usize,
) -> Option<TranscriptPicture> {
    let arr = content.as_array()?;
    let mut place = 0usize;
    for value in arr {
        if value.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(data) = value.get("data").and_then(Value::as_str) else {
            continue;
        };
        let declared = value
            .get("mimeType")
            .and_then(Value::as_str)
            .or_else(|| value.get("media_type").and_then(Value::as_str));

        if let Some(blobs_dir) = blobs
            && data.starts_with("blob:")
        {
            if omp_blob_digest(declared, Some(data)).is_none() {
                continue;
            }
            if place == nth {
                let anchor_str = anchor?;
                let resolved = omp_blob_picture(blobs_dir, declared, Some(data), Some(anchor_str))?;
                return Some(TranscriptPicture {
                    media_type: resolved.media_type,
                    bytes: resolved.bytes,
                });
            }
            place += 1;
            continue;
        }

        if data.len() > PICTURE_TEXT_BYTES {
            continue;
        }
        let mut scan = InlinePictureScan::new();
        scan.push(data);
        let Some(media_type) = scan.media_type(declared) else {
            continue;
        };
        if place == nth {
            let bytes = BASE64_STANDARD.decode(data).ok()?;
            return Some(TranscriptPicture {
                media_type: media_type.to_string(),
                bytes,
            });
        }
        place += 1;
    }
    None
}
