use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use js_blank::js_trim;
use ovis_claude_transcript::claude_transcript::local_command_stdout;
use ovis_claude_transcript::transcript_records::{is_context_clear, pi_message};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, PaneContext};
use ovis_pane_state::start_screen::{CLAUDE_FAMILY, VERSION};
use ovis_pi_codex_readers::pi_models::{PiModelsCache, pi_agent_dir};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Claude's standard window; a request past it can only have run in the 1M one.
pub const CLAUDE_STANDARD_WINDOW: u64 = 200_000;
/// Claude's 1M context window.
pub const CLAUDE_LONG_WINDOW: u64 = 1_000_000;

fn as_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn label(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if !trimmed.is_empty() && !s.starts_with('<') {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn count(value: Option<&Value>) -> u64 {
    let Some(v) = value else {
        return 0;
    };
    if let Some(u) = v.as_u64() {
        return u;
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return f as u64;
    }
    0
}

/// Computes the updated context window state for a conversation turn.
///
/// Only Codex records its window; a Claude model is known to run in the 1M one once a request
/// went past 200k (and keeps it: a compaction shrinks the use, not the window). A pi model
/// states no window either, so it is looked up in the catalog pi reads its own providers from
/// (`pi_window`); unresolved, no ring is drawn rather than one drawn on a guess.
#[must_use]
pub fn context_of<F>(
    used: u64,
    model: Option<&str>,
    window: Option<u64>,
    before: Option<PaneContext>,
    pi_window: Option<&mut F>,
) -> Option<PaneContext>
where
    F: FnMut(&str) -> Option<u64>,
{
    if used == 0 {
        return before;
    }
    if let Some(win) = window {
        return Some(PaneContext {
            used,
            window: Some(win),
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

fn claude_model_name_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        let pattern = format!(
            r"(?i)^({CLAUDE_FAMILY}) ({VERSION})(?:\.(0|{VERSION}))?(?: \(1M context\))?(?: \(default\))?$"
        );
        Regex::new(&pattern).ok()
    })
    .as_ref()
}

fn claude_effort_set_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^Set effort level to (low|medium|high|xhigh|max)(?: |$)").ok())
        .as_ref()
}

fn claude_model_effort_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r" with `(low|medium|high|xhigh|max)` effort$").ok())
        .as_ref()
}

/// Extracts the model name argument from `Set model to ...` output.
fn extract_claude_model_set(said: &str) -> Option<&str> {
    let rest = said.strip_prefix("Set model to ")?;
    if let Some(after_tick) = rest.strip_prefix('`') {
        let end = after_tick.find('`')?;
        let inner = &after_tick[..end];
        if inner.is_empty() {
            return None;
        }
        return Some(inner);
    }
    let cut = [rest.find(" and saved "), rest.find(" for this session")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(rest.len());
    let bare = &rest[..cut];
    if bare.is_empty() { None } else { Some(bare) }
}

/// Model and effort parsed from a single Claude record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeSetting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// `Some(Some(e))` = effort set to `e`; `Some(None)` = effort explicitly cleared; `None` = not present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Option<String>>,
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
        as_object(entry.get("message")).and_then(|m| m.get("content"))
    };
    let Some(stdout) = local_command_stdout(content) else {
        return (None, None);
    };
    let said = stdout.split('\n').next().unwrap_or("");
    if said.is_empty() {
        return (None, None);
    }
    let command = as_object(entry.get("commandRun")).and_then(|c| label(c.get("command")));
    if let Some(raw_name) = extract_claude_model_set(said)
        && (command.is_none() || command.as_deref() == Some("model"))
    {
        let Some(caps) = claude_model_name_re().and_then(|re| re.captures(raw_name)) else {
            return (None, None);
        };
        let family = caps.get(1).map_or("", |m| m.as_str()).to_lowercase();
        let major = caps.get(2).map_or("", |m| m.as_str());
        let minor = caps.get(3).map(|m| m.as_str());
        let model = match minor {
            Some(m) => format!("claude-{family}-{major}-{m}"),
            None => format!("claude-{family}-{major}"),
        };
        let effort = claude_model_effort_re()
            .and_then(|re| re.captures(said))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string());
        return (Some(model), effort);
    }
    if let Some(caps) = claude_effort_set_re().and_then(|re| re.captures(said))
        && (command.is_none() || command.as_deref() == Some("effort"))
        && let Some(eff) = caps.get(1)
    {
        return (None, Some(eff.as_str().to_string()));
    }
    (None, None)
}

/// The model and effort one Claude record sets, as `parse_conversation_metadata` reads it.
#[must_use]
pub fn claude_setting(value: &Value) -> ClaudeSetting {
    let Some(entry) = value.as_object() else {
        return ClaudeSetting::default();
    };
    let mut set = ClaudeSetting::default();
    let is_assistant = entry.get("type").and_then(Value::as_str) == Some("assistant");
    if is_assistant
        && let Some(model) = as_object(entry.get("message")).and_then(|m| label(m.get("model")))
    {
        set.model = Some(model);
    }
    if is_assistant && entry.contains_key("effort") {
        set.effort = Some(label(entry.get("effort")));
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

/// Carried fold state across incremental metadata parses (e.g. last pi/omp provider).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataFold {
    pub pi_provider: Option<String>,
}

/// Controls how `pi` model context windows are resolved during metadata parsing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PiAgentDir<'a> {
    /// Resolve from `PI_CODING_AGENT_DIR` or `~/.pi/agent`.
    #[default]
    Default,
    /// Disable `pi` catalog lookup (`null` in TypeScript).
    Disabled,
    /// Look up `pi` catalogs in the given agent directory.
    Custom(&'a Path),
}

fn default_pi_agent_dir() -> Option<PathBuf> {
    let env_dir = std::env::var("PI_CODING_AGENT_DIR").ok();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(pi_agent_dir(env_dir.as_deref(), &home))
}

/// Parses conversation metadata (model, reasoning effort, context window, provider, permission mode)
/// for the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).
#[must_use]
pub fn parse_conversation_metadata(
    text: &str,
    source: &str,
    before: Option<&ConversationMetadata>,
    pi_dir: PiAgentDir<'_>,
    fold: Option<&mut MetadataFold>,
) -> ConversationMetadata {
    let mut cache = PiModelsCache::new();
    parse_conversation_metadata_with_cache(text, source, before, pi_dir, fold, &mut cache)
}

/// Same as [`parse_conversation_metadata`], reusing an externally owned [`PiModelsCache`].
#[must_use]
pub fn parse_conversation_metadata_with_cache(
    text: &str,
    source: &str,
    before: Option<&ConversationMetadata>,
    pi_dir: PiAgentDir<'_>,
    fold: Option<&mut MetadataFold>,
    pi_cache: &mut PiModelsCache,
) -> ConversationMetadata {
    let mut metadata = before.cloned().unwrap_or(ConversationMetadata {
        model: None,
        reasoning_effort: None,
        context: None,
        provider: None,
        permission_mode: None,
    });

    // Agy's exported rows do not attest the selected model or reasoning effort.
    if source == "agy-transcript" {
        return metadata;
    }

    // Kimi's loop names the model and thinking effort on every request.
    if source == "kimi-transcript" {
        for line in text.split('\n') {
            if !line.contains("\"llm.request\"") {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("llm.request")
                || obj.get("kind").and_then(Value::as_str) == Some("compaction")
            {
                continue;
            }
            if let Some(m) = obj.get("model").and_then(Value::as_str) {
                metadata.model = Some(m.to_string());
            }
            if let Some(e) = obj.get("thinkingEffort").and_then(Value::as_str) {
                metadata.reasoning_effort = Some(e.to_string());
            }
        }
        return metadata;
    }

    let mut pi_provider: Option<String> = fold.as_ref().and_then(|f| f.pi_provider.clone());
    let resolved_pi_dir: Option<PathBuf> = match pi_dir {
        PiAgentDir::Disabled => None,
        PiAgentDir::Custom(p) => Some(p.to_path_buf()),
        PiAgentDir::Default => default_pi_agent_dir(),
    };
    let mut pi_windows: HashMap<(Option<String>, String), Option<u64>> = HashMap::new();

    for line in text.split('\n') {
        let Ok(raw_value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry = match raw_value.as_object() {
            Some(obj) => obj,
            None => continue,
        };
        if is_context_clear(&raw_value, source) {
            metadata.model = None;
            metadata.reasoning_effort = None;
            pi_provider = None;
            metadata.context = None;
            metadata.provider = None;
            continue;
        }
        if source == "grok-transcript" {
            let update = as_object(entry.get("params")).and_then(|p| as_object(p.get("update")));
            if entry.get("method").and_then(Value::as_str) == Some("session/update")
                && let Some(upd) = update
                && upd.get("sessionUpdate").and_then(Value::as_str) == Some("user_message_chunk")
                && let Some(model) =
                    as_object(upd.get("_meta")).and_then(|m| label(m.get("modelId")))
            {
                metadata.model = Some(model);
            }
        } else if source == "codex-transcript" {
            let entry_type = entry.get("type").and_then(Value::as_str);
            let payload = as_object(entry.get("payload"));
            if entry_type == Some("event_msg")
                && payload.and_then(|p| p.get("type")).and_then(Value::as_str)
                    == Some("token_count")
            {
                let info = payload.and_then(|p| as_object(p.get("info")));
                let win = count(info.and_then(|i| i.get("model_context_window")));
                let used = count(
                    info.and_then(|i| as_object(i.get("last_token_usage")))
                        .and_then(|u| u.get("total_tokens")),
                );
                let no_pi: Option<&mut fn(&str) -> Option<u64>> = None;
                metadata.context = context_of(
                    used,
                    metadata.model.as_deref(),
                    if win > 0 { Some(win) } else { None },
                    metadata.context,
                    no_pi,
                );
                continue;
            }
            if entry_type != Some("turn_context") && entry_type != Some("session_meta") {
                continue;
            }
            let Some(payload) = payload else {
                continue;
            };
            let settings = as_object(payload.get("collaboration_mode"))
                .and_then(|cm| as_object(cm.get("settings")));
            let model = label(payload.get("model"))
                .or_else(|| settings.and_then(|s| label(s.get("model"))));
            let effort_val = if payload.contains_key("effort") {
                payload.get("effort")
            } else if payload.contains_key("reasoning_effort") {
                payload.get("reasoning_effort")
            } else {
                settings.and_then(|s| s.get("reasoning_effort"))
            };
            if let Some(m) = &model {
                metadata.model = Some(m.clone());
            }
            if model.is_some() || effort_val.is_some() {
                metadata.reasoning_effort = label(effort_val);
            }
        } else if source == "omp-transcript" || source == "pi-transcript" {
            let entry_type = entry.get("type").and_then(Value::as_str);
            if entry_type == Some("model_change") {
                let named = label(entry.get("model"));
                let slash = named.as_deref().and_then(|s| s.find('/'));
                metadata.model = label(entry.get("modelId")).or_else(|| {
                    named.as_ref().map(|n| match slash {
                        Some(idx) if idx > 0 => n[idx + 1..].to_string(),
                        _ => n.clone(),
                    })
                });
                pi_provider = label(entry.get("provider")).or_else(|| {
                    named.as_ref().and_then(|n| match slash {
                        Some(idx) if idx > 0 => Some(n[..idx].to_string()),
                        _ => None,
                    })
                });
                metadata.provider = pi_provider.clone();
            }
            if entry_type == Some("thinking_level_change") {
                metadata.reasoning_effort = label(entry.get("thinkingLevel"));
            }
            let msg = pi_message(&raw_value);
            if entry_type == Some("message")
                && let Some(ref message) = msg
                && message.get("role").and_then(Value::as_str) == Some("assistant")
            {
                if let Some(m) = label(message.get("model")) {
                    metadata.model = Some(m);
                    if let Some(prov) = label(message.get("provider")) {
                        pi_provider = Some(prov.clone());
                        metadata.provider = Some(prov);
                    } else {
                        metadata.provider = None;
                    }
                }
                let usage = as_object(message.get("usage"));
                if source != "pi-transcript" {
                    let used = count(usage.and_then(|u| u.get("input")))
                        + count(usage.and_then(|u| u.get("cacheRead")))
                        + count(usage.and_then(|u| u.get("cacheWrite")));
                    let no_pi: Option<&mut fn(&str) -> Option<u64>> = None;
                    metadata.context = context_of(
                        used,
                        metadata.model.as_deref(),
                        None,
                        metadata.context,
                        no_pi,
                    );
                    continue;
                } else {
                    let stop = message.get("stopReason").and_then(Value::as_str);
                    let filled = if stop == Some("error") || stop == Some("aborted") {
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
                    let mut lookup = |model: &str| -> Option<u64> {
                        let dir = resolved_pi_dir.as_deref()?;
                        let key = (pi_provider.clone(), model.to_string());
                        if let Some(cached) = pi_windows.get(&key) {
                            return *cached;
                        }
                        let found = pi_cache
                            .context_window(model, pi_provider.as_deref(), dir)
                            .filter(|v| v.is_finite() && *v > 0.0)
                            .map(|v| v as u64);
                        pi_windows.insert(key, found);
                        found
                    };
                    metadata.context = context_of(
                        filled,
                        metadata.model.as_deref(),
                        None,
                        metadata.context,
                        Some(&mut lookup),
                    );
                }
            }
        } else if source == "claude-transcript" {
            let set = claude_setting(&raw_value);
            if let Some(m) = set.model {
                metadata.model = Some(m);
            }
            if let Some(e) = set.effort {
                metadata.reasoning_effort = e;
            }
            let entry_type = entry.get("type").and_then(Value::as_str);
            let is_sidechain = entry.get("isSidechain").and_then(Value::as_bool) == Some(true);
            if !is_sidechain
                && (entry_type == Some("user") || entry_type == Some("permission-mode"))
                && let Some(mode) = label(entry.get("permissionMode"))
            {
                metadata.permission_mode = Some(mode);
            }
            if entry_type == Some("assistant")
                && !is_sidechain
                && let Some(message) = as_object(entry.get("message"))
                && label(message.get("model")).is_some()
            {
                let usage = as_object(message.get("usage"));
                let used = count(usage.and_then(|u| u.get("input_tokens")))
                    + count(usage.and_then(|u| u.get("cache_creation_input_tokens")))
                    + count(usage.and_then(|u| u.get("cache_read_input_tokens")));
                let no_pi: Option<&mut fn(&str) -> Option<u64>> = None;
                metadata.context = context_of(
                    used,
                    metadata.model.as_deref(),
                    None,
                    metadata.context,
                    no_pi,
                );
            }
        }
    }

    if let Some(fold) = fold {
        fold.pi_provider = pi_provider;
    }
    metadata
}
