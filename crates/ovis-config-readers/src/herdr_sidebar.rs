//! Port of `server/herdr-sidebar.ts`.
//!
//! Reads herdr's `config.toml`, resolves `[ui.sidebar.agents]` token specs, strips hidden tokens
//! from snapshots/machines, computes decided row tokens without leaking rule operands, and watches
//! the config file for semantic changes.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::pane_tokens::{
    AgentRowTokens, PaneTokenRule, PaneTokenSpec, ROLE_TOKEN, cmp_js_utf16, is_background_role,
    is_valid_pane_token_name, pane_token_rule_matches, pane_token_specs,
};
use crate::toml_parser::parse_toml;

pub const POLL_MS: u64 = 5_000;
/// A config is a short TOML document, not an unbounded log.
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

const TEXT_CONDITIONS: [&str; 3] = ["equals", "contains", "starts_with"];
const NUMBER_CONDITIONS: [&str; 2] = ["gt", "lt"];

#[cfg(all(unix, target_os = "linux"))]
const O_NONBLOCK: i32 = 0x800;
#[cfg(all(unix, target_os = "macos"))]
const O_NONBLOCK: i32 = 0x0004;

/// Pane record in a `SessionSnapshot`, preserving arbitrary extra fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneRecord {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<IndexMap<String, Value>>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Agent record in a `SessionSnapshot`, preserving arbitrary extra fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentRecord {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<IndexMap<String, Value>>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Minimal `SessionSnapshot` contract used by sidebar token filtering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub panes: Vec<PaneRecord>,
    pub agents: Vec<AgentRecord>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Minimal `Machine` contract used by sidebar token filtering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Machine {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    pub snapshot: Option<SessionSnapshot>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Matches `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$` (`AGENT_ID`).
pub fn is_valid_agent_id(agent: &str) -> bool {
    let bytes = agent.as_bytes();
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    bytes.len() <= 64
        && first.is_ascii_alphanumeric()
        && rest
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

/// herdr's `config.toml`, as herdr resolves it (`herdr --help`): `HERDR_CONFIG_PATH`, else
/// `herdr/` under `XDG_CONFIG_HOME` when it is set (on Windows too, as for its sockets), else
/// under `%APPDATA%` on Windows and `~/.config` elsewhere.
pub fn herdr_config_path(env: &HashMap<String, String>, platform: &str, home: &str) -> String {
    if let Some(explicit) = env.get("HERDR_CONFIG_PATH").filter(|s| !s.is_empty()) {
        return explicit.clone();
    }
    let root = if let Some(xdg) = env.get("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(xdg)
    } else if platform == "win32" {
        if let Some(appdata) = env.get("APPDATA").filter(|s| !s.is_empty()) {
            PathBuf::from(appdata)
        } else {
            PathBuf::from(home).join("AppData").join("Roaming")
        }
    } else {
        PathBuf::from(home).join(".config")
    };
    root.join("herdr")
        .join("config.toml")
        .to_string_lossy()
        .into_owned()
}

/// Line-start BOMs outside strings are config markers; inside multiline strings they are value data.
pub fn normalize_config_bom(text: &str) -> String {
    let mut quote: Option<&'static str> = None;
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| {
            let normalized = if quote.is_none() {
                line.strip_prefix('\u{FEFF}').unwrap_or(line)
            } else {
                line
            };
            let bytes = normalized.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let b = bytes[i];
                if let Some(q) = quote {
                    if q.as_bytes()[0] == b'"' && b == b'\\' {
                        i += 1;
                        if let Some(ch) = normalized[i..].chars().next() {
                            i += ch.len_utf8();
                        }
                    } else if normalized[i..].starts_with(q) {
                        i += q.len();
                        // Four or five closing quotes include one or two value quotes, not a new string.
                        if q.len() == 3 {
                            let qb = q.as_bytes()[0];
                            while i < bytes.len() && bytes[i] == qb {
                                i += 1;
                            }
                        }
                        quote = None;
                    } else if let Some(ch) = normalized[i..].chars().next() {
                        i += ch.len_utf8();
                    } else {
                        break;
                    }
                } else if b == b'#' {
                    break;
                } else if b == b'"' {
                    let q = if normalized[i..].starts_with("\"\"\"") {
                        "\"\"\""
                    } else {
                        "\""
                    };
                    quote = Some(q);
                    i += q.len();
                } else if b == b'\'' {
                    let q = if normalized[i..].starts_with("'''") {
                        "'''"
                    } else {
                        "'"
                    };
                    quote = Some(q);
                    i += q.len();
                } else if let Some(ch) = normalized[i..].chars().next() {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            // Single-line strings cannot carry delimiter state into the next line.
            if quote.is_some_and(|q| q.len() == 1) {
                quote = None;
            }
            normalized
        })
        .collect();
    lines.join("\n")
}

/// herdr's `config.toml` at `path`, parsed, or `None` when it is no regular file of a config's
/// size, cannot be read whole, or is no TOML. The opened file is checked too: a FIFO swapped in
/// after a stat must not block the server. A file that grew while being read is not taken.
pub fn read_herdr_config(path: &Path) -> Option<Value> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(O_NONBLOCK);
    }
    let mut file = opts.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
        return None;
    }
    let expected_size = usize::try_from(meta.len()).ok()?;
    let mut buffer = vec![0u8; expected_size + 1];
    let mut length = 0usize;
    while length < buffer.len() {
        match file.read(&mut buffer[length..]) {
            Ok(0) => break,
            Ok(count) => length += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    if length > expected_size {
        return None;
    }
    let text = String::from_utf8_lossy(&buffer[..length]);
    parse_toml(&normalize_config_bom(&text)).ok()
}

fn as_table(value: &Value) -> Option<&Map<String, Value>> {
    value.as_object()
}

/// A rule with exactly one condition of its kind, as herdr accepts it; anything else is left out.
fn token_rule(value: &Value) -> Option<PaneTokenRule> {
    let rule = as_table(value)?;
    let text_keys: Vec<&str> = TEXT_CONDITIONS
        .iter()
        .copied()
        .filter(|k| rule.contains_key(*k))
        .collect();
    let number_keys: Vec<&str> = NUMBER_CONDITIONS
        .iter()
        .copied()
        .filter(|k| rule.contains_key(*k))
        .collect();
    if text_keys.len() + number_keys.len() != 1 {
        return None;
    }
    let hide = if rule.get("hide") == Some(&Value::Bool(true)) {
        Some(true)
    } else {
        None
    };

    if let Some(&key) = text_keys.first() {
        let condition = rule.get(key)?.as_str()?.to_string();
        let ignore_case = if rule.get("ignore_case") == Some(&Value::Bool(true)) {
            Some(true)
        } else {
            None
        };
        let mut out = PaneTokenRule {
            ignore_case,
            hide,
            ..Default::default()
        };
        match key {
            "equals" => out.equals = Some(condition),
            "contains" => out.contains = Some(condition),
            "starts_with" => out.starts_with = Some(condition),
            _ => return None,
        }
        return Some(out);
    }

    let &key = number_keys.first()?;
    let condition = rule.get(key)?.as_f64()?;
    if !condition.is_finite() || rule.contains_key("ignore_case") {
        return None;
    }
    let mut out = PaneTokenRule {
        hide,
        ..Default::default()
    };
    match key {
        "gt" => out.gt = Some(condition),
        "lt" => out.lt = Some(condition),
        _ => return None,
    }
    Some(out)
}

/// herdr tests each place's rules on its own, so a token hidden at its first place may still show at a later one.
fn token_specs(rows: &Value) -> Option<Vec<PaneTokenSpec>> {
    let outer = rows.as_array()?;
    if !outer.iter().all(Value::is_array) {
        return None;
    }
    let mut specs = Vec::new();
    for row in outer {
        let entries = row.as_array()?;
        for entry in entries {
            let style = as_table(entry);
            let token = if let Some(s) = entry.as_str() {
                Some(s)
            } else {
                style
                    .and_then(|obj| obj.get("token"))
                    .and_then(Value::as_str)
            };
            let Some(token) = token else {
                continue;
            };
            let Some(name) = token.strip_prefix('$') else {
                continue;
            };
            if !is_valid_pane_token_name(name) {
                continue;
            }
            let rules: Vec<PaneTokenRule> = style
                .and_then(|obj| obj.get("rules"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(token_rule).collect())
                .unwrap_or_default();
            if rules.iter().any(|r| r.hide == Some(true)) {
                specs.push(PaneTokenSpec {
                    name: name.to_string(),
                    rules: Some(rules),
                });
            } else {
                specs.push(PaneTokenSpec {
                    name: name.to_string(),
                    rules: None,
                });
            }
        }
    }
    Some(specs)
}

/// The `$name` tokens herdr's `[ui.sidebar.agents]` rows draw, from a parsed `config.toml`;
/// `None` when the config sets neither `rows` nor `rows_by_agent`.
pub fn agent_row_tokens(config: &Value) -> Option<AgentRowTokens> {
    let layout = as_table(config)
        .and_then(|c| c.get("ui"))
        .and_then(as_table)
        .and_then(|u| u.get("sidebar"))
        .and_then(as_table)
        .and_then(|s| s.get("agents"))
        .and_then(as_table)?;

    let rows = layout.get("rows").and_then(token_specs);
    let mut by_agent = IndexMap::new();
    if let Some(map) = layout.get("rows_by_agent").and_then(as_table) {
        for (agent, value) in map {
            if !is_valid_agent_id(agent) {
                continue;
            }
            if let Some(specs) = token_specs(value) {
                by_agent.insert(agent.clone(), specs);
            }
        }
    }
    if rows.is_none() && by_agent.is_empty() {
        return None;
    }
    Some(AgentRowTokens { rows, by_agent })
}

fn nonblank(value: Option<&str>) -> Option<&str> {
    value.filter(|s| !s.trim().is_empty())
}

fn hidden_everywhere(specs: &[PaneTokenSpec], name: &str, value: &Value) -> bool {
    let Some(s) = value.as_str() else {
        return false;
    };
    if s.trim().is_empty() {
        return false;
    }
    let mut found = false;
    for spec in specs {
        if spec.name != name {
            continue;
        }
        found = true;
        let hidden = spec
            .rules
            .as_ref()
            .and_then(|rules| rules.iter().find(|r| pane_token_rule_matches(r, s)))
            .and_then(|r| r.hide)
            == Some(true);
        if !hidden {
            return false;
        }
    }
    found
}

/// The PCs as browsers are told them (#1349): without the token values herdr's rows hide wherever
/// they name them.
pub fn without_hidden_tokens(
    layout: Option<&AgentRowTokens>,
    machines: &[Machine],
) -> Vec<Machine> {
    let Some(layout) = layout else {
        return machines.to_vec();
    };
    machines
        .iter()
        .map(|machine| {
            let Some(snapshot) = &machine.snapshot else {
                return machine.clone();
            };
            let filtered = snapshot_without_hidden_tokens(Some(layout), snapshot);
            let mut next = machine.clone();
            next.snapshot = Some(filtered);
            next
        })
        .collect()
}

/// One PC's snapshot as a browser is told it, without the token values herdr's rows hide (#2160).
pub fn snapshot_without_hidden_tokens(
    layout: Option<&AgentRowTokens>,
    snapshot: &SessionSnapshot,
) -> SessionSnapshot {
    let Some(layout) = layout else {
        return snapshot.clone();
    };
    let mut record_agent: HashMap<&str, Option<&str>> = HashMap::new();
    for record in &snapshot.agents {
        record_agent
            .entry(record.pane_id.as_str())
            .or_insert(record.agent.as_deref());
    }
    let mut pane_agent: HashMap<&str, Option<&str>> = HashMap::new();
    for pane in &snapshot.panes {
        pane_agent.entry(pane.pane_id.as_str()).or_insert_with(|| {
            nonblank(pane.agent.as_deref()).or_else(|| {
                record_agent
                    .get(pane.pane_id.as_str())
                    .copied()
                    .flatten()
                    .and_then(|a| nonblank(Some(a)))
            })
        });
    }

    let filter_tokens = |tokens: Option<&IndexMap<String, Value>>,
                         agent: Option<&str>|
     -> Option<IndexMap<String, Value>> {
        let tokens = tokens?;
        let Some(specs) = pane_token_specs(Some(layout), agent) else {
            return Some(tokens.clone());
        };
        let mut kept = IndexMap::with_capacity(tokens.len());
        for (name, value) in tokens {
            if (name == ROLE_TOKEN && is_background_role(value))
                || !hidden_everywhere(specs, name, value)
            {
                kept.insert(name.clone(), value.clone());
            }
        }
        Some(kept)
    };

    let panes = snapshot
        .panes
        .iter()
        .map(|pane| {
            let agent = pane_agent.get(pane.pane_id.as_str()).copied().flatten();
            let mut next = pane.clone();
            next.tokens = filter_tokens(pane.tokens.as_ref(), agent);
            next
        })
        .collect();

    let agents = snapshot
        .agents
        .iter()
        .map(|record| {
            let agent = if let Some(&a) = pane_agent.get(record.pane_id.as_str()) {
                a
            } else {
                nonblank(record.agent.as_deref())
            };
            let mut next = record.clone();
            next.tokens = filter_tokens(record.tokens.as_ref(), agent);
            next
        })
        .collect();

    SessionSnapshot {
        panes,
        agents,
        extra: snapshot.extra.clone(),
    }
}

pub fn reported_token_values(machines: &[Machine]) -> HashMap<String, HashSet<String>> {
    let mut reported: HashMap<String, HashSet<String>> = HashMap::new();
    for machine in machines {
        let Some(snapshot) = &machine.snapshot else {
            continue;
        };
        let token_maps = snapshot
            .panes
            .iter()
            .filter_map(|p| p.tokens.as_ref())
            .chain(snapshot.agents.iter().filter_map(|a| a.tokens.as_ref()));
        for tokens in token_maps {
            for (name, value) in tokens {
                let Some(s) = value.as_str() else {
                    continue;
                };
                if s.trim().is_empty() {
                    continue;
                }
                reported
                    .entry(name.clone())
                    .or_default()
                    .insert(s.to_string());
            }
        }
    }
    reported
}

/// What browsers are told of the rows (#1349): the rows' tokens as they are, with the hide rules of
/// each place that has them decided here for the values reported.
pub fn decided_row_tokens(
    layout: Option<&AgentRowTokens>,
    reported: &[&HashMap<String, HashSet<String>>],
) -> Option<AgentRowTokens> {
    let layout = layout?;
    let values_of = |name: &str| -> Vec<String> {
        let mut set: HashSet<&str> = HashSet::new();
        for map in reported {
            if let Some(values) = map.get(name) {
                for v in values {
                    set.insert(v.as_str());
                }
            }
        }
        set.into_iter().map(str::to_string).collect()
    };

    let decide = |specs: &[PaneTokenSpec]| -> Vec<PaneTokenSpec> {
        specs
            .iter()
            .map(|spec| {
                let Some(rules) = &spec.rules else {
                    return PaneTokenSpec {
                        name: spec.name.clone(),
                        rules: None,
                    };
                };
                let mut shown: Vec<String> = values_of(&spec.name)
                    .into_iter()
                    .filter(|value| {
                        rules
                            .iter()
                            .find(|rule| pane_token_rule_matches(rule, value))
                            .and_then(|rule| rule.hide)
                            != Some(true)
                    })
                    .collect();
                shown.sort_by(|a, b| cmp_js_utf16(a, b));
                let mut out_rules: Vec<PaneTokenRule> = shown
                    .into_iter()
                    .map(|value| PaneTokenRule {
                        equals: Some(value),
                        ..Default::default()
                    })
                    .collect();
                out_rules.push(PaneTokenRule {
                    contains: Some(String::new()),
                    hide: Some(true),
                    ..Default::default()
                });
                PaneTokenSpec {
                    name: spec.name.clone(),
                    rules: Some(out_rules),
                }
            })
            .collect()
    };

    let rows = layout.rows.as_deref().map(decide);
    let by_agent = layout
        .by_agent
        .iter()
        .map(|(agent, specs)| (agent.clone(), decide(specs)))
        .collect();
    Some(AgentRowTokens { rows, by_agent })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    size: u64,
}

type Listener = Arc<dyn Fn(Option<AgentRowTokens>) + Send + Sync>;

struct InnerState {
    stamp: Option<Option<FileStamp>>,
    layout: Option<AgentRowTokens>,
    next_listener_id: u64,
    listeners: IndexMap<u64, Listener>,
    stop_flag: bool,
    poller: Option<JoinHandle<()>>,
}

/// Subscription handle returned by [`HerdrSidebarConfig::subscribe`]. Dropping or calling
/// [`Subscription::unsubscribe`] removes the listener and stops polling when none remain.
pub struct Subscription {
    id: u64,
    state: Arc<Mutex<InnerState>>,
    unsubscribed: bool,
}

impl Subscription {
    pub fn unsubscribe(mut self) {
        self.detach();
    }

    fn detach(&mut self) {
        if self.unsubscribed {
            return;
        }
        self.unsubscribed = true;
        let handle = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            guard.listeners.shift_remove(&self.id);
            if guard.listeners.is_empty() {
                guard.stop_flag = true;
                guard.poller.take()
            } else {
                None
            }
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.detach();
    }
}

/// herdr's sidebar rows for agents, read from its `config.toml`, and read again when the file
/// changes while a listener is subscribed.
pub struct HerdrSidebarConfig {
    path: PathBuf,
    poll_ms: u64,
    state: Arc<Mutex<InnerState>>,
}

impl HerdrSidebarConfig {
    pub fn new(path: impl Into<PathBuf>, poll_ms: u64) -> Self {
        Self {
            path: path.into(),
            poll_ms: poll_ms.max(1),
            state: Arc::new(Mutex::new(InnerState {
                stamp: None,
                layout: None,
                next_listener_id: 1,
                listeners: IndexMap::new(),
                stop_flag: false,
                poller: None,
            })),
        }
    }

    pub fn with_default_poll(path: impl Into<PathBuf>) -> Self {
        Self::new(path, POLL_MS)
    }

    pub fn get(&self) -> Option<AgentRowTokens> {
        refresh_state(&self.path, &self.state);
        self.state
            .lock()
            .ok()
            .and_then(|guard| guard.layout.clone())
    }

    pub fn subscribe<F>(&self, listener: F) -> Subscription
    where
        F: Fn(Option<AgentRowTokens>) + Send + Sync + 'static,
    {
        let listener: Listener = Arc::new(listener);
        let id = {
            let Ok(mut guard) = self.state.lock() else {
                return Subscription {
                    id: 0,
                    state: Arc::clone(&self.state),
                    unsubscribed: true,
                };
            };
            let id = guard.next_listener_id;
            guard.next_listener_id += 1;
            guard.listeners.insert(id, listener);
            if guard.poller.is_none() {
                guard.stop_flag = false;
                let path = self.path.clone();
                let poll_ms = self.poll_ms;
                let state = Arc::clone(&self.state);
                let handle = thread::spawn(move || {
                    loop {
                        thread::sleep(Duration::from_millis(poll_ms));
                        let should_stop = state.lock().map(|g| g.stop_flag).unwrap_or(true);
                        if should_stop {
                            break;
                        }
                        refresh_state(&path, &state);
                    }
                });
                guard.poller = Some(handle);
            }
            id
        };
        Subscription {
            id,
            state: Arc::clone(&self.state),
            unsubscribed: false,
        }
    }
}

impl Drop for HerdrSidebarConfig {
    fn drop(&mut self) {
        let handle = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            guard.stop_flag = true;
            guard.poller.take()
        };
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn read_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    if meta.is_file() && meta.len() <= MAX_CONFIG_BYTES {
        Some(FileStamp {
            modified: meta.modified().ok(),
            size: meta.len(),
        })
    } else {
        None
    }
}

fn refresh_state(path: &Path, state: &Arc<Mutex<InnerState>>) {
    let stamp = read_stamp(path);
    let listeners_and_layout: Option<(Vec<Listener>, Option<AgentRowTokens>)> = {
        let Ok(mut guard) = state.lock() else {
            return;
        };
        if guard.stamp.as_ref() == Some(&stamp) {
            return;
        }
        guard.stamp = Some(stamp.clone());
        let next = if stamp.is_some() {
            read_herdr_config(path).and_then(|parsed| agent_row_tokens(&parsed))
        } else {
            None
        };
        let changed = next != guard.layout;
        guard.layout = next.clone();
        if changed {
            Some((guard.listeners.values().cloned().collect(), next))
        } else {
            None
        }
    };

    if let Some((listeners, layout)) = listeners_and_layout {
        for told in listeners {
            told(layout.clone());
        }
    }
}
