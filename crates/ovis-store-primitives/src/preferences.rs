use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use indexmap::IndexMap;
use js_blank::is_js_blank;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::StorePrimitivesError;
use crate::private_state::random_hex_6_bytes;
use crate::state_document::{
    DefaultStateDocumentOps, StateDocument, StateDocumentOps, read_state_document_with_ops,
    write_state_document_with_ops,
};

/// File storing the state folder's 32-hex-char identifier.
pub const STATE_ID_FILE: &str = "preferences-id.json";

/// Maximum number of pinned sidebar entries.
pub const MAX_PINS: usize = 500;
const MAX_PIN_LENGTH: usize = 300;
/// Maximum number of muted pane entries.
pub const MAX_MUTED_PANES: usize = 500;
const MAX_MUTED_PANE_LENGTH: usize = 300;
/// Maximum number of stored tab labels.
pub const MAX_TAB_LABELS: usize = 64;
/// Maximum UTF-16 length of a single tab label.
pub const MAX_TAB_LABEL_LENGTH: usize = 64;
/// Maximum UTF-8 byte length of a serialized shared preferences document (64 KiB).
pub const MAX_PREFERENCES_BYTES: usize = 64 * 1024;

/// Allowed shared setting keys, matching `SHARED_SETTING_KEYS` in `shared/preferences.ts`.
pub const SHARED_SETTING_KEYS: &[&str] = &[
    "theme",
    "palette",
    "darkTheme",
    "lightTheme",
    "customThemes",
    "markdownStyle",
    "language",
    "sidebarRows",
    "agentOrder",
    "agentMarks",
    "agentLocks",
    "lockedAgents",
    "opencodeParentEnds",
    "ompHeldFiles",
    "restoreReplacedServer",
    "agentNamedGroups",
    "agentGroupNames",
    "agentGroupOf",
    "autoSendQueued",
    "autoTabNames",
    "showThinking",
    "quickReplies",
    "showQuickReplies",
    "showUsage",
    "usageCount",
    "usageGlance",
    "usageOrder",
    "usageHidden",
    "claudeLaunchMode",
    "codexLaunchMode",
    "claudeLaunchModel",
    "claudeLaunchEffort",
    "codexLaunchModel",
    "codexLaunchEffort",
    "agentBrowserTools",
    "builtInBrowser",
    "browserBlockedSites",
    "agentBrowser",
    "agentHarnessTool",
    "piApprovals",
    "agentPermissions",
    "agentModels",
    "restoreLostScreen",
];

fn state_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-f]{32}$").ok())
        .as_ref()
}

fn tab_label_key_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9:%._~-]{1,200}\|[A-Za-z0-9:._-]{1,64}$").ok())
        .as_ref()
}

fn harness_id_regex() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z][a-z0-9-]*$").ok())
        .as_ref()
}

fn is_valid_state_id(s: &str) -> bool {
    state_id_regex().is_some_and(|re| re.is_match(s))
}

fn is_valid_tab_label_key(s: &str) -> bool {
    tab_label_key_regex().is_some_and(|re| re.is_match(s))
}

fn is_valid_harness_id(s: &str) -> bool {
    harness_id_regex().is_some_and(|re| re.is_match(s))
}

fn generate_32_hex_id(salt: &str) -> String {
    let mut out = String::with_capacity(32);
    // 3 * 12 = 36 hex chars -> take first 32
    out.push_str(&random_hex_6_bytes(&format!("{salt}:0")));
    out.push_str(&random_hex_6_bytes(&format!("{salt}:1")));
    out.push_str(&random_hex_6_bytes(&format!("{salt}:2")));
    out.truncate(32);
    out
}

/// Level of agent harness tool capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HarnessToolLevel {
    Off,
    View,
    Start,
}

/// Agent harness tool policy stored alongside preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessToolSetting {
    pub level: HarnessToolLevel,
    pub depth: u8,
    pub harnesses: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lead: Option<bool>,
}

/// Default harness tool policy matching `HARNESS_TOOL_DEFAULT` in `shared/harness-tool.ts`.
pub fn harness_tool_default() -> HarnessToolSetting {
    HarnessToolSetting {
        level: HarnessToolLevel::Start,
        depth: 1,
        harnesses: vec![
            "claude".to_string(),
            "codex".to_string(),
            "copilot".to_string(),
            "opencode".to_string(),
            "agy".to_string(),
            "gemini".to_string(),
            "kimi".to_string(),
            "omp".to_string(),
        ],
        lead: None,
    }
}

/// Disabled harness tool policy matching `HARNESS_TOOL_OFF`.
pub fn harness_tool_off() -> HarnessToolSetting {
    HarnessToolSetting {
        level: HarnessToolLevel::Off,
        depth: 1,
        harnesses: Vec::new(),
        lead: None,
    }
}

/// Parses and validates a raw JSON value into a [`HarnessToolSetting`].
pub fn parse_harness_setting(stored: &Value) -> Option<HarnessToolSetting> {
    let obj = stored.as_object()?;
    if !obj
        .keys()
        .all(|k| matches!(k.as_str(), "level" | "depth" | "harnesses" | "lead"))
    {
        return None;
    }

    let lead = match obj.get("lead") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return None,
    };

    let level_str = obj.get("level").and_then(Value::as_str);
    if level_str == Some("off") && !obj.contains_key("depth") && !obj.contains_key("harnesses") {
        return Some(harness_tool_off());
    }

    let level = match level_str {
        Some("off") => HarnessToolLevel::Off,
        Some("view") => HarnessToolLevel::View,
        Some("start") => HarnessToolLevel::Start,
        _ => return None,
    };

    let depth_val = obj.get("depth")?;
    let depth = if let Some(u) = depth_val.as_u64() {
        if u == 1 || u == 2 || u == 3 {
            u as u8
        } else {
            return None;
        }
    } else if let Some(f) = depth_val.as_f64() {
        if f == 1.0 || f == 2.0 || f == 3.0 {
            f as u8
        } else {
            return None;
        }
    } else {
        return None;
    };

    let harnesses_arr = obj.get("harnesses")?.as_array()?;
    let mut seen = HashSet::new();
    let mut harnesses = Vec::with_capacity(harnesses_arr.len());
    for item in harnesses_arr {
        let id = item.as_str()?;
        if !is_valid_harness_id(id) {
            return None;
        }
        if seen.insert(id.to_string()) {
            harnesses.push(id.to_string());
        }
    }

    Some(HarnessToolSetting {
        level,
        depth,
        harnesses,
        lead: if lead == Some(true) { Some(true) } else { None },
    })
}

/// Resolves an optional stored policy value into the effective [`HarnessToolSetting`].
pub fn harness_tool_setting(stored: Option<&Value>) -> HarnessToolSetting {
    match stored {
        None => harness_tool_default(),
        Some(val) => parse_harness_setting(val).unwrap_or_else(harness_tool_off),
    }
}

/// Policy file `agent-harness-policy.json` managed alongside preferences.
pub struct AgentToolPolicyFile {
    path: PathBuf,
    epoch: Option<String>,
    ops: Arc<dyn StateDocumentOps>,
}

impl AgentToolPolicyFile {
    pub fn new(dir: &Path) -> Self {
        Self::with_ops(dir, Arc::new(DefaultStateDocumentOps))
    }

    pub fn with_ops(dir: &Path, ops: Arc<dyn StateDocumentOps>) -> Self {
        Self {
            path: dir.join("agent-harness-policy.json"),
            epoch: None,
            ops,
        }
    }

    pub fn pane_run_epoch(&self) -> Option<&str> {
        self.epoch.as_deref()
    }

    pub fn read(&mut self, fallback: Option<&Value>) -> Option<HarnessToolSetting> {
        match read_state_document_with_ops(&self.path, self.ops.as_ref()) {
            Ok(StateDocument::Missing) => {
                let fb = fallback?;
                let policy = harness_tool_setting(Some(fb));
                let _ = self.save(&policy, policy.level);
                Some(policy)
            }
            Ok(StateDocument::Json {
                value: Value::Object(mut map),
            }) => {
                if let Some(epoch_val) = map.remove("pane_run_epoch") {
                    let Some(epoch_str) = epoch_val.as_str() else {
                        return Some(harness_tool_off());
                    };
                    if !is_valid_state_id(epoch_str) {
                        return Some(harness_tool_off());
                    }
                    self.epoch = Some(epoch_str.to_string());
                }
                let remaining = Value::Object(map);
                Some(parse_harness_setting(&remaining).unwrap_or_else(harness_tool_off))
            }
            Ok(_) => Some(harness_tool_off()),
            Err(StorePrimitivesError::Io(err)) => {
                let is_enotdir =
                    err.kind() == ErrorKind::NotADirectory || err.raw_os_error() == Some(20);
                if is_enotdir {
                    None
                } else {
                    Some(harness_tool_off())
                }
            }
            Err(_) => Some(harness_tool_off()),
        }
    }

    pub fn save(
        &mut self,
        policy: &HarnessToolSetting,
        previous: HarnessToolLevel,
    ) -> Result<(), StorePrimitivesError> {
        let next_epoch =
            if (previous == HarnessToolLevel::Start) != (policy.level == HarnessToolLevel::Start) {
                Some(generate_32_hex_id("pane_run_epoch"))
            } else {
                self.epoch.clone()
            };

        let mut payload = serde_json::to_value(policy)
            .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
        if let Some(ref epoch) = next_epoch
            && let Some(obj) = payload.as_object_mut()
        {
            obj.insert("pane_run_epoch".to_string(), Value::String(epoch.clone()));
        }
        let text = serde_json::to_string(&payload)
            .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
        write_state_document_with_ops(&self.path, &text, false, self.ops.as_ref())?;
        self.epoch = next_epoch;
        Ok(())
    }
}

/// Tri-state result of reading `preferences-id.json` (`undefined` / `null` / valid 32-hex string).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateIdRead {
    Missing,
    Damaged,
    Valid(String),
}

/// Reads the state folder ID from `preferences-id.json`.
pub fn read_state_id(dir: &Path) -> Result<StateIdRead, StorePrimitivesError> {
    read_state_id_with_ops(dir, &DefaultStateDocumentOps)
}

/// Reads the state folder ID using custom [`StateDocumentOps`].
pub fn read_state_id_with_ops(
    dir: &Path,
    ops: &dyn StateDocumentOps,
) -> Result<StateIdRead, StorePrimitivesError> {
    let read = read_state_document_with_ops(&dir.join(STATE_ID_FILE), ops)?;
    match read {
        StateDocument::Missing => Ok(StateIdRead::Missing),
        StateDocument::Json {
            value: Value::Object(map),
        } => match map.get("state_id").and_then(Value::as_str) {
            Some(id) if is_valid_state_id(id) => Ok(StateIdRead::Valid(id.to_string())),
            _ => Ok(StateIdRead::Damaged),
        },
        _ => Ok(StateIdRead::Damaged),
    }
}

/// Writes `state_id` to `preferences-id.json`.
pub fn write_state_id(dir: &Path, id: &str) -> Result<(), StorePrimitivesError> {
    write_state_id_with_ops(dir, id, &DefaultStateDocumentOps)
}

/// Writes `state_id` using custom [`StateDocumentOps`].
pub fn write_state_id_with_ops(
    dir: &Path,
    id: &str,
    ops: &dyn StateDocumentOps,
) -> Result<(), StorePrimitivesError> {
    if !is_valid_state_id(id) {
        return Err(StorePrimitivesError::InvalidArgument(format!(
            "invalid state_id '{id}': expected 32 lowercase hex characters"
        )));
    }
    let body = serde_json::to_string_pretty(&json!({ "state_id": id }))
        .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
    write_state_document_with_ops(&dir.join(STATE_ID_FILE), &format!("{body}\n"), false, ops)
}

/// Shared preferences document served to clients and persisted across state files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SharedPreferences {
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_id: Option<String>,
    pub settings: IndexMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_panes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_labels: Option<IndexMap<String, String>>,
}

/// Incremental change submitted by a client.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PreferencesChange {
    pub settings: IndexMap<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pins: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted_panes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_labels: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_labels_removed: Option<Vec<String>>,
}

/// PUT request body for `/api/preferences`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferencesPut {
    #[serde(flatten)]
    pub change: PreferencesChange,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Error payload inside a 409 revision conflict response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreferencesConflictError {
    pub code: String,
    pub message: String,
}

/// 409 conflict payload returned when `expected_revision` does not match the current revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreferencesConflict {
    pub error: PreferencesConflictError,
    pub current: SharedPreferences,
}

/// Builds a [`PreferencesConflict`] payload.
pub fn preferences_conflict(current: SharedPreferences) -> PreferencesConflict {
    PreferencesConflict {
        error: PreferencesConflictError {
            code: "revision_conflict".to_string(),
            message: "Shared preferences changed since they were read".to_string(),
        },
        current,
    }
}

fn key_list(
    value: Option<&Value>,
    limit: usize,
    max_len: usize,
) -> Result<Option<Vec<String>>, ()> {
    let Some(val) = value else {
        return Ok(None);
    };
    let Some(arr) = val.as_array() else {
        return Err(());
    };
    if arr.len() > limit {
        return Err(());
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err(());
        };
        let utf16_len = s.encode_utf16().count();
        if utf16_len == 0 || utf16_len > max_len {
            return Err(());
        }
        if seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
    Ok(Some(out))
}

fn has_line_terminator(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
}

fn label_map(value: Option<&Value>) -> Result<Option<IndexMap<String, String>>, ()> {
    let Some(val) = value else {
        return Ok(None);
    };
    let Some(obj) = val.as_object() else {
        return Err(());
    };
    if obj.len() > MAX_TAB_LABELS {
        return Err(());
    }
    let mut out = IndexMap::with_capacity(obj.len());
    for (k, v) in obj {
        if !is_valid_tab_label_key(k) {
            return Err(());
        }
        let Some(line) = v.as_str() else {
            return Err(());
        };
        if is_js_blank(line)
            || line.encode_utf16().count() > MAX_TAB_LABEL_LENGTH
            || has_line_terminator(line)
        {
            return Err(());
        }
        out.insert(k.clone(), line.to_string());
    }
    Ok(Some(out))
}

/// Retains at most [`MAX_TAB_LABELS`] newest entries (evicting oldest first).
pub fn cap_tab_labels(labels: IndexMap<String, String>) -> IndexMap<String, String> {
    if labels.len() <= MAX_TAB_LABELS {
        return labels;
    }
    let skip = labels.len() - MAX_TAB_LABELS;
    labels.into_iter().skip(skip).collect()
}

/// Computes the next `tab_labels` map given held labels, a change, and merged settings.
pub fn next_tab_labels(
    held: Option<&IndexMap<String, String>>,
    change: &PreferencesChange,
    settings: &IndexMap<String, Value>,
) -> Option<IndexMap<String, String>> {
    if settings.get("autoTabNames") == Some(&Value::Bool(false)) {
        return held.map(|_| IndexMap::new());
    }
    if change.tab_labels.is_none() && change.tab_labels_removed.is_none() {
        return held.cloned();
    }
    let mut next = held.cloned().unwrap_or_default();
    if let Some(ref removed) = change.tab_labels_removed {
        for key in removed {
            next.shift_remove(key);
        }
    }
    if let Some(ref added) = change.tab_labels {
        for (key, label) in added {
            if !next.contains_key(key) {
                next.insert(key.clone(), label.clone());
            }
        }
    }
    Some(cap_tab_labels(next))
}

/// Mirrors `mirrorPalette(theme, darkTheme, lightTheme)`.
pub fn mirror_palette<T>(theme: Option<&Value>, dark_theme: T, light_theme: T) -> T {
    if theme.and_then(Value::as_str) == Some("light") {
        light_theme
    } else {
        dark_theme
    }
}

/// Normalizes legacy `palette` / `darkTheme` / `lightTheme` fields on write.
pub fn normalize_theme_change(
    stored: &IndexMap<String, Value>,
    change: &PreferencesChange,
) -> PreferencesChange {
    let mut settings = change.settings.clone();
    if !settings.contains_key("darkTheme")
        && !settings.contains_key("lightTheme")
        && let Some(palette) = settings.get("palette").cloned()
    {
        let mode = settings
            .get("theme")
            .or_else(|| stored.get("theme"))
            .and_then(Value::as_str);
        if mode == Some("dark") {
            settings.insert("darkTheme".to_string(), palette);
        } else if mode == Some("light") {
            settings.insert("lightTheme".to_string(), palette);
        }
    }

    let legacy_stored = !stored.contains_key("darkTheme")
        && !stored.contains_key("lightTheme")
        && stored.contains_key("palette");
    if legacy_stored && (settings.contains_key("darkTheme") || settings.contains_key("lightTheme"))
    {
        let side = if stored.get("theme").and_then(Value::as_str) == Some("light") {
            "lightTheme"
        } else {
            "darkTheme"
        };
        if !settings.contains_key(side)
            && let Some(palette) = stored.get("palette").cloned()
        {
            settings.insert(side.to_string(), palette);
        }
    }

    let mut merged = stored.clone();
    for (k, v) in &settings {
        merged.insert(k.clone(), v.clone());
    }
    if merged.contains_key("darkTheme") || merged.contains_key("lightTheme") {
        let dark = merged
            .get("darkTheme")
            .cloned()
            .unwrap_or_else(|| Value::String("amber".to_string()));
        let light = merged
            .get("lightTheme")
            .cloned()
            .unwrap_or_else(|| Value::String("amber".to_string()));
        let mirrored = mirror_palette(merged.get("theme"), dark, light);
        settings.insert("palette".to_string(), mirrored);
    }

    PreferencesChange {
        settings,
        pins: change.pins.clone(),
        muted_panes: change.muted_panes.clone(),
        tab_labels: change.tab_labels.clone(),
        tab_labels_removed: change.tab_labels_removed.clone(),
    }
}

/// Parses and validates a raw JSON value into a [`PreferencesChange`].
pub fn shared_preferences_body(raw: &Value) -> Option<PreferencesChange> {
    let obj = raw.as_object()?;
    let given = obj.get("settings")?.as_object()?;

    let pins = key_list(obj.get("pins"), MAX_PINS, MAX_PIN_LENGTH).ok()?;
    let muted_panes = key_list(
        obj.get("muted_panes"),
        MAX_MUTED_PANES,
        MAX_MUTED_PANE_LENGTH,
    )
    .ok()?;
    let tab_labels = label_map(obj.get("tab_labels")).ok()?;
    let tab_labels_removed =
        key_list(obj.get("tab_labels_removed"), MAX_TAB_LABELS * 2, 300).ok()?;
    if let Some(ref removed) = tab_labels_removed
        && removed.iter().any(|k| !is_valid_tab_label_key(k))
    {
        return None;
    }

    let mut settings = IndexMap::new();
    for &key in SHARED_SETTING_KEYS {
        if let Some(val) = given.get(key) {
            settings.insert(key.to_string(), val.clone());
        }
    }

    Some(PreferencesChange {
        settings,
        pins,
        muted_panes,
        tab_labels,
        tab_labels_removed,
    })
}

fn parse_safe_non_negative_int(val: &Value) -> Option<u64> {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    if let Some(u) = val.as_u64() {
        return (u <= MAX_SAFE_INTEGER).then_some(u);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f.fract() == 0.0
        && f <= MAX_SAFE_INTEGER as f64
    {
        return Some(f as u64);
    }
    None
}

/// Parses and validates a PUT body into a [`PreferencesPut`].
pub fn preferences_put_body(raw: &Value) -> Option<PreferencesPut> {
    let obj = raw.as_object()?;
    let expected_revision = match obj.get("expected_revision") {
        None => None,
        Some(v) => Some(parse_safe_non_negative_int(v)?),
    };
    let change = shared_preferences_body(raw)?;
    Some(PreferencesPut {
        change,
        expected_revision,
    })
}

/// Parses a 409 conflict JSON payload into a [`PreferencesConflict`].
pub fn parse_preferences_conflict(raw: &Value) -> Option<PreferencesConflict> {
    let obj = raw.as_object()?;
    let error = obj.get("error")?.as_object()?;
    let current = obj.get("current")?.as_object()?;
    if error.get("code").and_then(Value::as_str) != Some("revision_conflict") {
        return None;
    }
    let message = error.get("message")?.as_str()?.to_string();
    let revision = parse_safe_non_negative_int(current.get("revision")?)?;
    let state_id = match current.get("state_id") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };
    let body = shared_preferences_body(&Value::Object(current.clone()))?;
    Some(PreferencesConflict {
        error: PreferencesConflictError {
            code: "revision_conflict".to_string(),
            message,
        },
        current: SharedPreferences {
            revision,
            state_id,
            settings: body.settings,
            pins: body.pins,
            muted_panes: body.muted_panes,
            tab_labels: body.tab_labels,
        },
    })
}

/// Attaches the effective `agentHarnessTool` policy for clients without mutating stored preferences.
pub fn preferences_for_client(doc: &SharedPreferences) -> SharedPreferences {
    let mut out = doc.clone();
    let effective = harness_tool_setting(out.settings.get("agentHarnessTool"));
    if let Ok(val) = serde_json::to_value(effective) {
        out.settings.insert("agentHarnessTool".to_string(), val);
    }
    out
}

/// Subscriber callback type for [`PreferenceStore`].
pub type PreferenceListener =
    Box<dyn FnMut(&SharedPreferences) -> Result<(), StorePrimitivesError>>;

/// Persistent shared preferences store backed by `preferences.json`, `muted-panes.json`,
/// `tab-labels.json`, `preferences-id.json`, and `agent-harness-policy.json`.
pub struct PreferenceStore {
    current: SharedPreferences,
    path: PathBuf,
    mutes_path: PathBuf,
    labels_path: PathBuf,
    state_dir: PathBuf,
    state_id: StateIdRead,
    agent_policy: AgentToolPolicyFile,
    listeners: Vec<(u64, PreferenceListener)>,
    next_listener_id: u64,
    unsettled: bool,
    mutes_unsettled: bool,
    labels_unsettled: bool,
    ops: Arc<dyn StateDocumentOps>,
}

enum DiskRead<T> {
    Missing,
    Damaged,
    Valid(T),
}

impl PreferenceStore {
    /// Opens or initializes a [`PreferenceStore`] in `state_dir`.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self::with_ops(state_dir, Arc::new(DefaultStateDocumentOps))
    }

    /// Opens or initializes a [`PreferenceStore`] with injectable [`StateDocumentOps`].
    pub fn with_ops(state_dir: impl AsRef<Path>, ops: Arc<dyn StateDocumentOps>) -> Self {
        let dir = state_dir.as_ref().to_path_buf();
        let path = dir.join("preferences.json");
        let mutes_path = dir.join("muted-panes.json");
        let labels_path = dir.join("tab-labels.json");
        let agent_policy = AgentToolPolicyFile::with_ops(&dir, Arc::clone(&ops));

        let mut store = Self {
            current: SharedPreferences {
                revision: 0,
                state_id: None,
                settings: IndexMap::new(),
                pins: None,
                muted_panes: Some(Vec::new()),
                tab_labels: None,
            },
            path,
            mutes_path,
            labels_path,
            state_dir: dir,
            state_id: StateIdRead::Missing,
            agent_policy,
            listeners: Vec::new(),
            next_listener_id: 1,
            unsettled: true,
            mutes_unsettled: true,
            labels_unsettled: true,
            ops,
        };

        store.state_id = match read_state_id_with_ops(&store.state_dir, store.ops.as_ref()) {
            Ok(id) => id,
            Err(_) => StateIdRead::Damaged,
        };

        if let Ok(DiskRead::Valid(held)) = store.read_disk() {
            store.current = held;
        }
        if let StateIdRead::Valid(ref id) = store.state_id {
            store.current.state_id = Some(id.clone());
        }

        let existing_policy = store.current.settings.get("agentHarnessTool").cloned();
        if let Some(policy) = store.agent_policy.read(existing_policy.as_ref())
            && let Ok(val) = serde_json::to_value(policy)
        {
            store
                .current
                .settings
                .insert("agentHarnessTool".to_string(), val);
        }

        if let Ok(mutes) = store.read_mutes() {
            store.current.muted_panes = Some(match mutes {
                DiskRead::Valid(list) => list,
                DiskRead::Missing | DiskRead::Damaged => Vec::new(),
            });
        }

        let auto_tab_off = store.current.settings.get("autoTabNames") == Some(&Value::Bool(false));
        if !auto_tab_off
            && let Ok(DiskRead::Valid(labels)) = store.read_labels()
            && !labels.is_empty()
        {
            store.current.tab_labels = Some(labels);
        }

        store
    }

    fn read_labels(&self) -> Result<DiskRead<IndexMap<String, String>>, StorePrimitivesError> {
        let read = read_state_document_with_ops(&self.labels_path, self.ops.as_ref())?;
        match read {
            StateDocument::Missing => Ok(DiskRead::Valid(IndexMap::new())),
            StateDocument::Json {
                value: Value::Object(map),
            } => {
                let raw_labels = map
                    .get("tab_labels")
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let probe = json!({ "settings": {}, "tab_labels": raw_labels });
                match shared_preferences_body(&probe).and_then(|b| b.tab_labels) {
                    Some(labels) => Ok(DiskRead::Valid(labels)),
                    None => Ok(DiskRead::Damaged),
                }
            }
            _ => Ok(DiskRead::Damaged),
        }
    }

    fn read_mutes(&self) -> Result<DiskRead<Vec<String>>, StorePrimitivesError> {
        let read = read_state_document_with_ops(&self.mutes_path, self.ops.as_ref())?;
        match read {
            StateDocument::Missing => Ok(DiskRead::Valid(Vec::new())),
            StateDocument::Json {
                value: Value::Object(map),
            } => {
                let Some(raw_mutes) = map.get("muted_panes") else {
                    return Ok(DiskRead::Damaged);
                };
                let probe = json!({ "settings": {}, "muted_panes": raw_mutes });
                match shared_preferences_body(&probe).and_then(|b| b.muted_panes) {
                    Some(list) => Ok(DiskRead::Valid(list)),
                    None => Ok(DiskRead::Damaged),
                }
            }
            _ => Ok(DiskRead::Damaged),
        }
    }

    fn read_disk(&self) -> Result<DiskRead<SharedPreferences>, StorePrimitivesError> {
        let read = read_state_document_with_ops(&self.path, self.ops.as_ref())?;
        match read {
            StateDocument::Missing => Ok(DiskRead::Missing),
            StateDocument::Malformed => Ok(DiskRead::Damaged),
            StateDocument::Json { value } => {
                let Some(body) = shared_preferences_body(&value) else {
                    return Ok(DiskRead::Damaged);
                };
                let revision = value
                    .as_object()
                    .and_then(|obj| obj.get("revision"))
                    .and_then(parse_safe_non_negative_int)
                    .unwrap_or(0);
                let state_id = match &self.state_id {
                    StateIdRead::Valid(id) => Some(id.clone()),
                    _ => None,
                };
                Ok(DiskRead::Valid(SharedPreferences {
                    revision,
                    state_id,
                    settings: body.settings,
                    pins: body.pins,
                    muted_panes: self.current.muted_panes.clone(),
                    tab_labels: self.current.tab_labels.clone(),
                }))
            }
        }
    }

    /// Returns a snapshot of the current in-memory preferences.
    pub fn get(&self) -> SharedPreferences {
        self.current.clone()
    }

    /// Returns the current pane run epoch from `agent-harness-policy.json`, if set.
    pub fn pane_run_epoch(&self) -> Option<&str> {
        self.agent_policy.pane_run_epoch()
    }

    /// Subscribes a listener invoked on each saved change; returns a subscription ID.
    pub fn subscribe(&mut self, listener: PreferenceListener) -> u64 {
        let id = self.next_listener_id;
        self.next_listener_id += 1;
        self.listeners.push((id, listener));
        id
    }

    /// Removes a previously registered listener by subscription ID.
    pub fn unsubscribe(&mut self, id: u64) {
        self.listeners.retain(|(entry_id, _)| *entry_id != id);
    }

    /// Persists `change` atomically and notifies subscribers.
    pub fn set(
        &mut self,
        mut change: PreferencesChange,
        expected_revision: Option<u64>,
    ) -> Result<SharedPreferences, StorePrimitivesError> {
        let changing_policy = change.settings.contains_key("agentHarnessTool");
        let parsed_policy = if changing_policy {
            let Some(val) = change.settings.get("agentHarnessTool") else {
                return Err(StorePrimitivesError::InvalidFormat(
                    "Invalid agent harness policy.".to_string(),
                ));
            };
            let Some(p) = parse_harness_setting(val) else {
                return Err(StorePrimitivesError::InvalidFormat(
                    "Invalid agent harness policy.".to_string(),
                ));
            };
            Some(p)
        } else {
            None
        };

        let mut base = self.current.clone();
        let mut keep_damaged = false;
        if self.unsettled {
            match self.read_disk()? {
                DiskRead::Valid(held) => base = held,
                DiskRead::Damaged => keep_damaged = true,
                DiskRead::Missing => {}
            }
        }

        if let Some(expected) = expected_revision
            && expected != base.revision
        {
            if base.revision != self.current.revision {
                let held_policy = self.current.settings.get("agentHarnessTool").cloned();
                let mut updated = base.clone();
                if let Some(p) = held_policy {
                    updated.settings.insert("agentHarnessTool".to_string(), p);
                }
                self.current = updated;
                for (_, listener) in &mut self.listeners {
                    let _ = listener(&self.current);
                }
            }
            return Err(StorePrimitivesError::RevisionConflict {
                expected,
                current: base.revision,
            });
        }

        let mut labels_unreadable = false;
        let was_off = base.settings.get("autoTabNames") == Some(&Value::Bool(false));
        if self.labels_unsettled
            && (was_off
                || change.tab_labels.is_some()
                || change.tab_labels_removed.is_some()
                || change.settings.get("autoTabNames") == Some(&Value::Bool(false)))
        {
            match self.read_labels() {
                Ok(DiskRead::Valid(held)) => {
                    if !held.is_empty() && !was_off {
                        base.tab_labels = Some(held);
                    }
                }
                Ok(DiskRead::Missing | DiskRead::Damaged) => {}
                Err(_) => {
                    labels_unreadable = true;
                }
            }
        }

        if labels_unreadable {
            change.tab_labels = None;
            change.tab_labels_removed = None;
            base.tab_labels = None;
        }

        if self.state_id == StateIdRead::Missing {
            self.state_id = read_state_id_with_ops(&self.state_dir, self.ops.as_ref())?;
            if self.state_id == StateIdRead::Missing {
                let id = generate_32_hex_id("state_id");
                write_state_id_with_ops(&self.state_dir, &id, self.ops.as_ref())?;
                self.state_id = StateIdRead::Valid(id);
            }
        }

        let state_id = match &self.state_id {
            StateIdRead::Valid(id) => Some(id.clone()),
            _ => None,
        };

        let normalized = normalize_theme_change(&base.settings, &change);
        let pins = normalized.pins.clone().or_else(|| base.pins.clone());
        let muted = normalized
            .muted_panes
            .clone()
            .or_else(|| base.muted_panes.clone())
            .unwrap_or_default();

        let mut settings = base.settings.clone();
        for (k, v) in &normalized.settings {
            settings.insert(k.clone(), v.clone());
        }
        if let Some(ref p) = parsed_policy {
            let val = serde_json::to_value(p)
                .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
            settings.insert("agentHarnessTool".to_string(), val);
        } else if let Some(held_policy) = self.current.settings.get("agentHarnessTool").cloned() {
            settings.insert("agentHarnessTool".to_string(), held_policy);
        }

        let labels = if labels_unreadable {
            None
        } else {
            next_tab_labels(base.tab_labels.as_ref(), &normalized, &settings)
        };
        let mut kept = labels.filter(|m| !m.is_empty());

        let build_doc = |kept_labels: Option<IndexMap<String, String>>| SharedPreferences {
            revision: base.revision + 1,
            state_id: state_id.clone(),
            settings: settings.clone(),
            pins: pins.clone(),
            muted_panes: Some(muted.clone()),
            tab_labels: kept_labels,
        };

        let labels_held = base.tab_labels.clone();
        let mut labels_fit = true;
        if kept.is_some() {
            let bare = build_doc(None);
            let bare_len = serde_json::to_string(&bare)
                .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?
                .len();
            if bare_len > MAX_PREFERENCES_BYTES {
                return Err(StorePrimitivesError::TooLarge {
                    max_bytes: MAX_PREFERENCES_BYTES,
                });
            }
            let full_len = serde_json::to_string(&build_doc(kept.clone()))
                .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?
                .len();
            if full_len > MAX_PREFERENCES_BYTES {
                kept = None;
                labels_fit = false;
            }
        } else {
            let full_len = serde_json::to_string(&build_doc(None))
                .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?
                .len();
            if full_len > MAX_PREFERENCES_BYTES {
                return Err(StorePrimitivesError::TooLarge {
                    max_bytes: MAX_PREFERENCES_BYTES,
                });
            }
        }

        let kept_json =
            serde_json::to_string(kept.as_ref().unwrap_or(&IndexMap::new())).unwrap_or_default();
        let held_json = serde_json::to_string(labels_held.as_ref().unwrap_or(&IndexMap::new()))
            .unwrap_or_default();
        let labels_changed = !labels_unreadable
            && labels_fit
            && (kept_json != held_json || (was_off && self.labels_unsettled));

        let keep_damaged_mutes = normalized.muted_panes.is_some()
            && self.mutes_unsettled
            && matches!(self.read_mutes()?, DiskRead::Damaged);

        let mut general_settings = settings.clone();
        general_settings.shift_remove("agentHarnessTool");
        let shared_on_disk = SharedPreferences {
            revision: base.revision + 1,
            state_id: None,
            settings: general_settings,
            pins: pins.clone(),
            muted_panes: None,
            tab_labels: None,
        };
        let shared_text = serde_json::to_string_pretty(&shared_on_disk)
            .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
        write_state_document_with_ops(
            &self.path,
            &format!("{shared_text}\n"),
            keep_damaged,
            self.ops.as_ref(),
        )?;

        let mut labels_written = false;
        if labels_changed {
            let save_labels = (|| -> Result<(), StorePrimitivesError> {
                let keep_damaged_labels =
                    self.labels_unsettled && matches!(self.read_labels()?, DiskRead::Damaged);
                let labels_doc = json!({ "tab_labels": kept.clone().unwrap_or_default() });
                let labels_text = serde_json::to_string_pretty(&labels_doc)
                    .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
                write_state_document_with_ops(
                    &self.labels_path,
                    &format!("{labels_text}\n"),
                    keep_damaged_labels,
                    self.ops.as_ref(),
                )?;
                Ok(())
            })();
            match save_labels {
                Ok(()) => {
                    self.labels_unsettled = false;
                    labels_written = true;
                }
                Err(_) => {
                    kept = None;
                    self.labels_unsettled = true;
                }
            }
        }

        if !labels_fit {
            self.labels_unsettled = true;
        }
        if labels_unreadable || !labels_fit || (labels_changed && !labels_written) {
            self.current.tab_labels = None;
        }

        let next = build_doc(kept.clone());

        if normalized.muted_panes.is_some() {
            let mutes_doc = json!({ "muted_panes": muted });
            let mutes_text = serde_json::to_string_pretty(&mutes_doc)
                .map_err(|e| StorePrimitivesError::InvalidFormat(e.to_string()))?;
            if let Err(err) = write_state_document_with_ops(
                &self.mutes_path,
                &format!("{mutes_text}\n"),
                keep_damaged_mutes,
                self.ops.as_ref(),
            ) {
                if labels_written {
                    self.current.tab_labels = kept;
                }
                let mut before_settings = base.settings.clone();
                before_settings.shift_remove("agentHarnessTool");
                let before_on_disk = SharedPreferences {
                    revision: base.revision,
                    state_id: None,
                    settings: before_settings,
                    pins: base.pins.clone(),
                    muted_panes: None,
                    tab_labels: None,
                };
                if let Ok(before_text) = serde_json::to_string_pretty(&before_on_disk) {
                    let _ = write_state_document_with_ops(
                        &self.path,
                        &format!("{before_text}\n"),
                        false,
                        self.ops.as_ref(),
                    );
                }
                return Err(err);
            }
            self.mutes_unsettled = false;
        }

        self.unsettled = false;
        if let Some(ref policy) = parsed_policy {
            let prev_level =
                harness_tool_setting(self.current.settings.get("agentHarnessTool")).level;
            self.agent_policy.save(policy, prev_level)?;
        }
        self.current = next;

        let mut first_failure: Option<StorePrimitivesError> = None;
        for (_, listener) in &mut self.listeners {
            if let Err(err) = listener(&self.current)
                && first_failure.is_none()
            {
                first_failure = Some(err);
            }
        }
        if let Some(err) = first_failure {
            return Err(err);
        }

        Ok(self.current.clone())
    }
}

/// Framework-agnostic HTTP request representation for `/api/preferences`.
#[derive(Debug, Clone, Default)]
pub struct PreferencesHttpRequest {
    pub method: String,
    pub body: String,
    pub headers: HashMap<String, String>,
}

impl PreferencesHttpRequest {
    pub fn get() -> Self {
        Self {
            method: "GET".to_string(),
            body: String::new(),
            headers: HashMap::new(),
        }
    }

    pub fn put(body: impl Into<String>) -> Self {
        Self {
            method: "PUT".to_string(),
            body: body.into(),
            headers: HashMap::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into().to_ascii_lowercase(), value.into());
        self
    }

    fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

/// Framework-agnostic HTTP response representation for `/api/preferences`.
#[derive(Debug, Clone, PartialEq)]
pub struct PreferencesHttpResponse {
    pub status: u16,
    pub body: Value,
    pub cache_control: String,
}

fn reply(body: Value, status: u16) -> PreferencesHttpResponse {
    PreferencesHttpResponse {
        status,
        body,
        cache_control: "no-store".to_string(),
    }
}

fn bad_request(code: &str, message: &str) -> PreferencesHttpResponse {
    reply(
        json!({ "error": { "code": code, "message": message } }),
        400,
    )
}

fn too_large() -> PreferencesHttpResponse {
    let err = StorePrimitivesError::TooLarge {
        max_bytes: MAX_PREFERENCES_BYTES,
    };
    reply(
        json!({ "error": { "code": "too_large", "message": err.to_string() } }),
        413,
    )
}

/// Handles `GET` and `PUT` requests for `/api/preferences`.
///
/// Mirrors `handlePreferencesRequest(request, store)` from `server/preferences.ts`.
pub fn handle_preferences_request(
    request: &PreferencesHttpRequest,
    store: &mut PreferenceStore,
) -> PreferencesHttpResponse {
    if request.method == "GET" {
        let client_doc = preferences_for_client(&store.get());
        let body = serde_json::to_value(client_doc).unwrap_or(Value::Null);
        return reply(body, 200);
    }
    if request.method != "PUT" {
        return reply(
            json!({ "error": { "code": "method_not_allowed", "message": "Use GET or PUT /api/preferences" } }),
            405,
        );
    }

    if let Some(cl) = request.header("content-length")
        && let Ok(announced) = cl.trim_matches(js_blank::is_js_whitespace).parse::<f64>()
        && announced.is_finite()
        && announced > MAX_PREFERENCES_BYTES as f64
    {
        return too_large();
    }

    if request.body.len() > MAX_PREFERENCES_BYTES {
        return too_large();
    }

    let Ok(raw) = serde_json::from_str::<Value>(&request.body) else {
        return bad_request("invalid_json", "The body is not JSON");
    };

    let Some(body) = preferences_put_body(&raw) else {
        return bad_request(
            "invalid_body",
            "Send { settings: object, pins?: string[], muted_panes?: string[], tab_labels?: { [pane|terminal]: string }, tab_labels_removed?: string[], expected_revision?: non-negative safe integer }",
        );
    };

    if let Some(policy_val) = body.change.settings.get("agentHarnessTool")
        && parse_harness_setting(policy_val).is_none()
    {
        return bad_request("invalid_policy", "Invalid agent harness policy.");
    }

    match store.set(body.change, body.expected_revision) {
        Ok(saved) => {
            let client_doc = preferences_for_client(&saved);
            let val = serde_json::to_value(client_doc).unwrap_or(Value::Null);
            reply(val, 200)
        }
        Err(StorePrimitivesError::RevisionConflict { .. }) => {
            let conflict = preferences_conflict(preferences_for_client(&store.get()));
            let val = serde_json::to_value(conflict).unwrap_or(Value::Null);
            reply(val, 409)
        }
        Err(StorePrimitivesError::TooLarge { .. }) => too_large(),
        Err(err) => reply(
            json!({ "error": { "code": "preferences_unwritable", "message": err.to_string() } }),
            500,
        ),
    }
}
