//! Conversation metadata extraction (`model`, `reasoning_effort`, `context`,
//! `provider`, `permission_mode`) ported 1:1 from `ovis/server/conversation-metadata.ts`
//! for the 9 supported engines.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use js_blank::{is_js_blank, js_trim};
use ovis_claude_transcript::claude_transcript::local_command_stdout;
use ovis_claude_transcript::transcript_records::{is_context_clear, pi_message};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_pi_codex_readers::pi_models::PiModelsCache;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::engine::ConversationSource;

/// Claude's standard context window (200k tokens).
pub const CLAUDE_STANDARD_WINDOW: u64 = 200_000;

/// Claude's extended context window (1M tokens).
pub const CLAUDE_LONG_WINDOW: u64 = 1_000_000;

/// Persistent fold state carried across sequential calls to [`parse_conversation_metadata`].
///
/// Matches `MetadataFold` in `ovis/server/conversation-metadata.ts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataFold {
    pub pi_provider: Option<String>,
}

/// Model and reasoning effort extracted from a single Claude transcript record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeSetting {
    pub model: Option<String>,
    /// `None` means the record did not specify an effort; `Some(None)` means it
    /// explicitly cleared effort (e.g., `"effort": null` or blank); `Some(Some(e))`
    /// sets effort to `e`.
    pub effort: Option<Option<String>>,
}

fn as_object(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

fn label(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    if is_js_blank(s) || s.starts_with('<') {
        return None;
    }
    Some(js_trim(s).to_string())
}

fn count(value: Option<&Value>) -> u64 {
    let Some(v) = value else { return 0 };
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return f as u64;
    }
    0
}

/// Computes updated [`PaneContext`] from token usage, model name, explicit window,
/// prior context, and optional Pi model catalog lookup.
///
/// Matches `contextOf` in `ovis/server/conversation-metadata.ts:25`.
pub fn context_of<F>(
    used: u64,
    model: Option<&str>,
    window: Option<u64>,
    before: Option<PaneContext>,
    pi_window: Option<F>,
) -> Option<PaneContext>
where
    F: FnOnce(&str) -> Option<u64>,
{
    if used == 0 {
        return before;
    }
    if let Some(w) = window {
        return Some(PaneContext {
            used,
            window: Some(w),
        });
    }
    if let Some(lookup) = pi_window {
        let resolved = model.and_then(lookup);
        return Some(PaneContext {
            used,
            window: resolved,
        });
    }
    let long = model.is_some_and(|m| m.starts_with("claude"))
        && (used > CLAUDE_STANDARD_WINDOW
            || before.as_ref().and_then(|b| b.window) == Some(CLAUDE_LONG_WINDOW));
    Some(PaneContext {
        used,
        window: if long { Some(CLAUDE_LONG_WINDOW) } else { None },
    })
}

fn claude_model_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(opus|sonnet|haiku|fable|mythos) ([1-9]\d?)(?:\.(0|[1-9]\d?))?(?: \(1M context\))?(?: \(default\))?$")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn claude_effort_set_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^Set effort level to (low|medium|high|xhigh|max)(?: |$)")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn claude_model_effort_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r" with `(low|medium|high|xhigh|max)` effort$")
            .unwrap_or_else(|_| unreachable!())
    })
}

fn parse_set_model_phrase(said: &str) -> Option<&str> {
    let rest = said.strip_prefix("Set model to ")?;
    if let Some(after_tick) = rest.strip_prefix('`') {
        let end = after_tick.find('`')?;
        if end == 0 {
            return None;
        }
        return Some(&after_tick[..end]);
    }
    let cut = [rest.find(" and saved "), rest.find(" for this session")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    let candidate = &rest[..cut];
    if candidate.is_empty() {
        None
    } else {
        Some(candidate)
    }
}

fn claude_command_setting(entry: &Map<String, Value>) -> (Option<String>, Option<String>) {
    if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return (None, None);
    }
    let entry_type = entry.get("type").and_then(Value::as_str);
    let local = entry_type == Some("system")
        && entry.get("subtype").and_then(Value::as_str) == Some("local_command");
    let answer = entry_type == Some("user")
        && entry.get("isMeta").and_then(Value::as_bool) != Some(true)
        && !entry.contains_key("origin")
        && !entry.contains_key("permissionMode");
    if !local && !answer {
        return (None, None);
    }
    let content = if local {
        entry.get("content")
    } else {
        entry
            .get("message")
            .and_then(as_object)
            .and_then(|m| m.get("content"))
    };
    let Some(stdout) = local_command_stdout(content) else {
        return (None, None);
    };
    let said = stdout.split('\n').next().unwrap_or("");
    if said.is_empty() {
        return (None, None);
    }
    let command = entry
        .get("commandRun")
        .and_then(as_object)
        .and_then(|c| label(c.get("command")));

    if let Some(raw_model) = parse_set_model_phrase(said)
        && (command.is_none() || command.as_deref() == Some("model"))
    {
        if let Some(caps) = claude_model_name_re().captures(raw_model) {
            let family = caps
                .get(1)
                .map(|m| m.as_str().to_ascii_lowercase())
                .unwrap_or_default();
            let major = caps.get(2).map(|m| m.as_str()).unwrap_or_default();
            let minor = caps.get(3).map(|m| m.as_str());
            let model = match minor {
                Some(m) => format!("claude-{family}-{major}-{m}"),
                None => format!("claude-{family}-{major}"),
            };
            let effort = claude_model_effort_re()
                .captures(said)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string());
            return (Some(model), effort);
        }
        return (None, None);
    }

    if let Some(caps) = claude_effort_set_re().captures(said)
        && (command.is_none() || command.as_deref() == Some("effort"))
    {
        let effort = caps.get(1).map(|m| m.as_str().to_string());
        return (None, effort);
    }

    (None, None)
}

/// Extracts the model and effort that a single Claude transcript record sets.
///
/// Matches `claudeSetting` in `ovis/server/conversation-metadata.ts:76`.
#[must_use]
pub fn claude_setting(value: &Value) -> ClaudeSetting {
    let Some(entry) = as_object(value) else {
        return ClaudeSetting::default();
    };
    let mut set = ClaudeSetting::default();
    if entry.get("type").and_then(Value::as_str) == Some("assistant") {
        if let Some(model) = entry
            .get("message")
            .and_then(as_object)
            .and_then(|m| label(m.get("model")))
        {
            set.model = Some(model);
        }
        if entry.contains_key("effort") {
            set.effort = Some(label(entry.get("effort")));
        }
    }
    let (cmd_model, cmd_effort) = claude_command_setting(entry);
    if let Some(model) = cmd_model {
        set.model = Some(model);
    }
    if let Some(effort) = cmd_effort {
        set.effort = Some(Some(effort));
    }
    set
}

/// Parses conversation metadata from transcript JSONL text for any supported source.
///
/// Matches `parseConversationMetadata` in `ovis/server/conversation-metadata.ts:96`,
/// scoped strictly to the 9 supported engines.
#[must_use]
pub fn parse_conversation_metadata(
    text: &str,
    source: ConversationSource,
    before: Option<&ConversationMetadata>,
    pi_agent_dir: Option<&Path>,
    fold: Option<&mut MetadataFold>,
) -> ConversationMetadata {
    let mut metadata = before.cloned().unwrap_or_default();

    // Agy exported rows do not attest selected model or reasoning effort.
    if source == ConversationSource::AgyTranscript {
        return metadata;
    }

    if source == ConversationSource::KimiTranscript {
        for line in text.split('\n') {
            if !line.contains("\"llm.request\"") {
                continue;
            }
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("llm.request")
                || obj.get("kind").and_then(Value::as_str) == Some("compaction")
            {
                continue;
            }
            if let Some(model) = obj.get("model").and_then(Value::as_str) {
                metadata.model = Some(model.to_string());
            }
            if let Some(effort) = obj.get("thinkingEffort").and_then(Value::as_str) {
                metadata.reasoning_effort = Some(effort.to_string());
            }
        }
        return metadata;
    }

    let mut pi_provider: Option<String> = fold.as_ref().and_then(|f| f.pi_provider.clone());
    let mut pi_cache = PiModelsCache::new();
    let mut pi_windows: HashMap<(Option<String>, String), Option<u64>> = HashMap::new();
    let source_str = source.as_str();

    for line in text.split('\n') {
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(entry) = parsed.as_object() else {
            continue;
        };
        if is_context_clear(&parsed, source_str) {
            metadata.model = None;
            metadata.reasoning_effort = None;
            metadata.context = None;
            metadata.provider = None;
            pi_provider = None;
            continue;
        }

        match source {
            ConversationSource::GrokTranscript => {
                if entry.get("method").and_then(Value::as_str) == Some("session/update")
                    && let Some(update) = entry
                        .get("params")
                        .and_then(as_object)
                        .and_then(|p| p.get("update"))
                        .and_then(as_object)
                    && update.get("sessionUpdate").and_then(Value::as_str)
                        == Some("user_message_chunk")
                    && let Some(model) = update
                        .get("_meta")
                        .and_then(as_object)
                        .and_then(|m| label(m.get("modelId")))
                {
                    metadata.model = Some(model);
                }
            }
            ConversationSource::CodexTranscript => {
                let entry_type = entry.get("type").and_then(Value::as_str);
                let payload = entry.get("payload").and_then(as_object);
                if entry_type == Some("event_msg")
                    && payload.and_then(|p| p.get("type")).and_then(Value::as_str)
                        == Some("token_count")
                {
                    let info = payload.and_then(|p| p.get("info")).and_then(as_object);
                    let window = count(info.and_then(|i| i.get("model_context_window")));
                    let used = count(
                        info.and_then(|i| i.get("last_token_usage"))
                            .and_then(as_object)
                            .and_then(|u| u.get("total_tokens")),
                    );
                    metadata.context = context_of::<fn(&str) -> Option<u64>>(
                        used,
                        metadata.model.as_deref(),
                        if window > 0 { Some(window) } else { None },
                        metadata.context.take(),
                        None,
                    );
                    continue;
                }
                if entry_type != Some("turn_context") && entry_type != Some("session_meta") {
                    continue;
                }
                let Some(payload) = payload else {
                    continue;
                };
                let settings = payload
                    .get("collaboration_mode")
                    .and_then(as_object)
                    .and_then(|c| c.get("settings"))
                    .and_then(as_object);
                let model = label(payload.get("model"))
                    .or_else(|| settings.and_then(|s| label(s.get("model"))));
                let effort_val = if payload.contains_key("effort") {
                    payload.get("effort")
                } else if payload.contains_key("reasoning_effort") {
                    payload.get("reasoning_effort")
                } else {
                    settings.and_then(|s| s.get("reasoning_effort"))
                };
                let has_model = model.is_some();
                if let Some(m) = model {
                    metadata.model = Some(m);
                }
                if has_model || effort_val.is_some() {
                    metadata.reasoning_effort = label(effort_val);
                }
            }
            ConversationSource::OmpTranscript | ConversationSource::PiTranscript => {
                let entry_type = entry.get("type").and_then(Value::as_str);
                if entry_type == Some("model_change") {
                    let named = label(entry.get("model"));
                    let slash = named.as_deref().and_then(|s| s.find('/'));
                    let derived_model = match (&named, slash) {
                        (Some(n), Some(idx)) if idx > 0 => Some(n[idx + 1..].to_string()),
                        (Some(n), _) => Some(n.clone()),
                        _ => None,
                    };
                    let derived_provider = match (&named, slash) {
                        (Some(n), Some(idx)) if idx > 0 => Some(n[..idx].to_string()),
                        _ => None,
                    };
                    metadata.model = label(entry.get("modelId")).or(derived_model);
                    pi_provider = label(entry.get("provider")).or(derived_provider);
                    metadata.provider.clone_from(&pi_provider);
                }
                if entry_type == Some("thinking_level_change") {
                    metadata.reasoning_effort = label(entry.get("thinkingLevel"));
                }
                if entry_type == Some("message")
                    && let Some(message) = pi_message(&parsed)
                    && message.get("role").and_then(Value::as_str) == Some("assistant")
                {
                    if let Some(m) = label(message.get("model")) {
                        metadata.model = Some(m);
                        if let Some(p) = label(message.get("provider")) {
                            pi_provider = Some(p.clone());
                            metadata.provider = Some(p);
                        } else {
                            metadata.provider = None;
                        }
                    }
                    let usage = message.get("usage").and_then(as_object);
                    if source == ConversationSource::OmpTranscript {
                        let used = count(usage.and_then(|u| u.get("input")))
                            + count(usage.and_then(|u| u.get("cacheRead")))
                            + count(usage.and_then(|u| u.get("cacheWrite")));
                        metadata.context = context_of::<fn(&str) -> Option<u64>>(
                            used,
                            metadata.model.as_deref(),
                            None,
                            metadata.context.take(),
                            None,
                        );
                    } else {
                        // Pi: counts the answer too; failed or aborted request fills nothing.
                        let stop = message.get("stopReason").and_then(Value::as_str);
                        let filled = if matches!(stop, Some("error" | "aborted")) {
                            0
                        } else {
                            let total = count(usage.and_then(|u| u.get("totalTokens")));
                            if total > 0 {
                                total
                            } else {
                                count(usage.and_then(|u| u.get("input")))
                                    + count(usage.and_then(|u| u.get("output")))
                                    + count(usage.and_then(|u| u.get("cacheRead")))
                                    + count(usage.and_then(|u| u.get("cacheWrite")))
                            }
                        };
                        let lookup = |m: &str| -> Option<u64> {
                            let dir = pi_agent_dir?;
                            let key = (pi_provider.clone(), m.to_string());
                            if let Some(cached) = pi_windows.get(&key) {
                                return *cached;
                            }
                            let resolved = pi_cache
                                .context_window(m, pi_provider.as_deref(), dir)
                                .filter(|w| w.is_finite() && *w > 0.0)
                                .map(|w| w as u64);
                            pi_windows.insert(key, resolved);
                            resolved
                        };
                        metadata.context = context_of(
                            filled,
                            metadata.model.as_deref(),
                            None,
                            metadata.context.take(),
                            Some(lookup),
                        );
                    }
                }
            }
            ConversationSource::ClaudeTranscript => {
                let set = claude_setting(&parsed);
                if let Some(model) = set.model {
                    metadata.model = Some(model);
                }
                if let Some(effort) = set.effort {
                    metadata.reasoning_effort = effort;
                }
                let is_sidechain = entry.get("isSidechain").and_then(Value::as_bool) == Some(true);
                let entry_type = entry.get("type").and_then(Value::as_str);
                if !is_sidechain
                    && matches!(entry_type, Some("user" | "permission-mode"))
                    && let Some(mode) = label(entry.get("permissionMode"))
                {
                    metadata.permission_mode = Some(mode);
                }
                if !is_sidechain
                    && entry_type == Some("assistant")
                    && let Some(message) = entry.get("message").and_then(as_object)
                    && label(message.get("model")).is_some()
                {
                    let usage = message.get("usage").and_then(as_object);
                    let used = count(usage.and_then(|u| u.get("input_tokens")))
                        + count(usage.and_then(|u| u.get("cache_creation_input_tokens")))
                        + count(usage.and_then(|u| u.get("cache_read_input_tokens")));
                    metadata.context = context_of::<fn(&str) -> Option<u64>>(
                        used,
                        metadata.model.as_deref(),
                        None,
                        metadata.context.take(),
                        None,
                    );
                }
            }
            ConversationSource::Acp
            | ConversationSource::CmdTranscript
            | ConversationSource::CopilotTranscript
            | ConversationSource::DevinTranscript
            | ConversationSource::MuseTranscript
            | ConversationSource::OpencodeTranscript
            | ConversationSource::AgyTranscript
            | ConversationSource::KimiTranscript => {}
        }
    }

    if let Some(f) = fold {
        f.pi_provider = pi_provider;
    }
    metadata
}
