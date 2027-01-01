//! Typed `scripts/engines.json` `[engine.mail]` configuration loader.
//!
//! All channel orderings, timeouts, retry windows, fold markers, clear keys,
//! and per-channel options MUST be loaded from `scripts/engines.json` (never
//! hardcoded — `C1418` §3).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Per-channel raw param bag from `engines.<id>.mail.channel.<name>`.
pub type ChannelParamsMap = Map<String, Value>;

/// One engine's `[engine.mail]` configuration (`scripts/engines.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EngineMailConfig {
    /// Legacy adapter name (`"claude-socket"` | `"pty"` | ...).
    pub adapter: String,
    /// Clear key sequence (e.g. `["ctrl+u", ...]`).
    pub clear: Vec<String>,
    /// Character threshold above which pasted text folds.
    pub fold_chars: u64,
    /// Markers that indicate folded pasted content on screen.
    pub fold_markers: Vec<String>,
    /// Ordered delivery channel list (e.g. `["watch", "editor", "pty"]`).
    pub channels: Vec<String>,
    /// Delay between retry rounds (ms).
    pub retry_wait_ms: u64,
    /// Max failure rounds before escalating/holding.
    pub max_fail_rounds: u32,
    /// Threshold before unread alert notification (ms).
    pub unread_alert_ms: u64,
    /// Whether slash-probe is enabled before PTY input.
    pub slash_probe: bool,
    /// Per-channel settings map keyed by channel name.
    pub channel: BTreeMap<String, ChannelParamsMap>,
}

impl Default for EngineMailConfig {
    fn default() -> Self {
        Self {
            adapter: "pty".to_string(),
            clear: vec![
                "ctrl+u".to_string(),
                "ctrl+u".to_string(),
                "ctrl+u".to_string(),
                "ctrl+u".to_string(),
                "ctrl+u".to_string(),
            ],
            fold_chars: 2000,
            fold_markers: Vec::new(),
            channels: Vec::new(),
            retry_wait_ms: 3000,
            max_fail_rounds: 3,
            unread_alert_ms: 1_800_000,
            slash_probe: false,
            channel: BTreeMap::new(),
        }
    }
}

impl EngineMailConfig {
    /// Returns the param map for `channel_name`, if configured.
    pub fn channel_params(&self, channel_name: &str) -> Option<&ChannelParamsMap> {
        self.channel.get(channel_name)
    }

    /// Reads whether `channel_name` is enabled (defaults to `true` when absent).
    pub fn is_channel_enabled(&self, channel_name: &str) -> bool {
        self.channel
            .get(channel_name)
            .and_then(|m| m.get("enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    /// Reads a numeric parameter for `channel_name`, falling back to `default`.
    pub fn param_u64(&self, channel_name: &str, key: &str, default: u64) -> u64 {
        self.channel
            .get(channel_name)
            .and_then(|m| m.get(key))
            .and_then(Value::as_u64)
            .unwrap_or(default)
    }

    /// Reads a string parameter for `channel_name`, falling back to `default`.
    pub fn param_str<'a>(&'a self, channel_name: &str, key: &str, default: &'a str) -> &'a str {
        self.channel
            .get(channel_name)
            .and_then(|m| m.get(key))
            .and_then(Value::as_str)
            .unwrap_or(default)
    }

    /// Reads a string array parameter for `channel_name`.
    pub fn param_string_list(&self, channel_name: &str, key: &str) -> Vec<String> {
        self.channel
            .get(channel_name)
            .and_then(|m| m.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn load_raw_engines_value(override_path: Option<&Path>) -> Result<Value, String> {
    let (raw, _source_path) = codinghub_engines::load_raw_engines_json(override_path, None, None)
        .map_err(|e| format!("failed to load engines.json: {e}"))?;
    Ok(raw)
}

fn engines_object(raw: &Value) -> Result<&Map<String, Value>, String> {
    raw.get("engines")
        .and_then(Value::as_object)
        .or_else(|| raw.as_object())
        .ok_or_else(|| "engines.json root must be a JSON object".to_string())
}

/// JS `Number(x)` for the tolerant numeric fields: numbers and numeric
/// strings convert; anything else is `None`.
fn js_number(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|x| x.is_finite()),
        _ => None,
    }
}

fn tolerant_u64(obj: &Map<String, Value>, key: &str, default: u64) -> u64 {
    match js_number(obj.get(key)) {
        Some(n) if n >= 0.0 => n.floor() as u64,
        _ => default,
    }
}

fn tolerant_string_list(obj: &Map<String, Value>, key: &str) -> Vec<String> {
    match obj.get(key) {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Tolerant per-field `[engine.mail]` parsing (JS `getMailSpec` defensive
/// normalization): a malformed field falls back to its default without
/// poisoning the valid fields of the same engine, and a non-object `mail`
/// value yields the whole PTY default. Never fails.
fn parse_engine_mail_config(mail_val: &Value) -> EngineMailConfig {
    let default = EngineMailConfig::default();
    let Some(obj) = mail_val.as_object() else {
        return default;
    };
    let adapter = match obj.get("adapter") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => default.adapter.clone(),
    };
    let clear = {
        let valid = match obj.get("clear") {
            Some(Value::Array(arr)) if !arr.is_empty() => arr
                .iter()
                .all(|v| matches!(v, Value::String(s) if !s.is_empty())),
            _ => false,
        };
        if valid {
            tolerant_string_list(obj, "clear")
        } else {
            default.clear.clone()
        }
    };
    let fold_chars = match js_number(obj.get("foldChars")) {
        Some(n) if n > 0.0 => n.floor() as u64,
        _ => default.fold_chars,
    };
    let channels = tolerant_string_list(obj, "channels");
    let channel = match obj.get("channel") {
        Some(Value::Object(params)) => params
            .iter()
            .filter_map(|(name, val)| {
                val.as_object()
                    .cloned()
                    .map(|params_obj| (name.clone(), params_obj))
            })
            .collect(),
        _ => default.channel.clone(),
    };
    EngineMailConfig {
        adapter,
        clear,
        fold_chars,
        fold_markers: tolerant_string_list(obj, "foldMarkers"),
        channels,
        retry_wait_ms: tolerant_u64(obj, "retryWaitMs", default.retry_wait_ms),
        max_fail_rounds: tolerant_u64(obj, "maxFailRounds", u64::from(default.max_fail_rounds))
            as u32,
        unread_alert_ms: tolerant_u64(obj, "unreadAlertMs", default.unread_alert_ms),
        slash_probe: match obj.get("slashProbe") {
            Some(Value::Bool(b)) => *b,
            _ => default.slash_probe,
        },
        channel,
    }
}

/// Loads all engines' `mail` configs from `scripts/engines.json` (or an explicit path).
///
/// Tolerant per engine (JS `getMailSpec`): one engine's malformed `mail`
/// section falls back field-by-field to [`EngineMailConfig::default()`] and
/// never fails the whole map; every other valid engine stays intact.
/// Engines without a `mail` section are skipped here (see
/// [`load_engine_mail_config`] for their PTY-default behaviour).
pub fn load_raw_engines_mail_map(
    override_path: Option<&Path>,
) -> Result<BTreeMap<String, EngineMailConfig>, String> {
    let raw = load_raw_engines_value(override_path)?;
    let engines = engines_object(&raw)?;
    let mut out = BTreeMap::new();
    for (name, val) in engines {
        if let Some(mail_val) = val.get("mail") {
            out.insert(name.clone(), parse_engine_mail_config(mail_val));
        }
    }
    Ok(out)
}

/// Loads one engine's `mail` config from `scripts/engines.json`.
///
/// An engine that exists without a `mail` section returns the PTY default
/// (`adapter: "pty"`, `clear: ["ctrl+u"; 5]`, `fold_chars: 2000`, ...),
/// matching JS `getMailSpec` (missing `mail` object uses PTY defaults).
/// A malformed `mail` section falls back per-field instead of erroring.
/// Only an engine absent from `engines.json` entirely is an `Err`.
pub fn load_engine_mail_config(
    engine: &str,
    override_path: Option<&Path>,
) -> Result<EngineMailConfig, String> {
    let raw = load_raw_engines_value(override_path)?;
    let engines = engines_object(&raw)?;
    let engine_val = engines
        .get(engine)
        .ok_or_else(|| format!("engine \"{engine}\" not found in engines.json"))?;
    match engine_val.get("mail") {
        Some(mail_val) => Ok(parse_engine_mail_config(mail_val)),
        None => Ok(EngineMailConfig::default()),
    }
}
