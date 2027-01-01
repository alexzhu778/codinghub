//! Port of `ovis/server/devin.ts`.
//!
//! Pure-Rust, zero-C-dependency Devin SQLite conversation reader with an injectable
//! [`DevinStore`] trait and [`MemoryDevinStore`] replicating the `sessions`, `message_nodes`,
//! and `tool_call_state` tables.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use indexmap::IndexMap;
use ovis_conversation_and_ledgers::datetime::{format_iso_ms, parse_iso_date_ms};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, ConversationTurn, TurnRole};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{DevinError, DevinStoreError};
use crate::skill_invocations_devin::{
    devin_prompt_skill, devin_session_skills, devin_tool_skill, devin_user_text,
};

pub const MAX_NODES: usize = 5000;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_TEXT: usize = 64 * 1024;
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const MAX_HISTORY_ENTRIES: usize = 64;
const TOOL_BATCH_SIZE: usize = 250;

fn zoned_iso_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?(?:Z|[+-]\d{2}:\d{2})$").ok()
    })
    .as_ref()
}

#[must_use]
pub const fn is_safe_integer(value: i64) -> bool {
    value >= -MAX_SAFE_INTEGER && value <= MAX_SAFE_INTEGER
}

/// Slices `s` to at most `max_units` UTF-16 code units (matching JavaScript `String.prototype.slice(0, MAX_TEXT)`).
fn utf16_slice_prefix(s: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    let mut end_byte = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        let len16 = ch.len_utf16();
        if units + len16 > max_units {
            return &s[..end_byte];
        }
        units += len16;
        end_byte = byte_idx + ch.len_utf8();
    }
    s
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn text_val(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some(s) => utf16_slice_prefix(s, MAX_TEXT).to_string(),
        None => String::new(),
    }
}

fn text_str(value: &str) -> String {
    utf16_slice_prefix(value, MAX_TEXT).to_string()
}

fn bounded_output(value: &str) -> String {
    if utf16_len(value) > MAX_TEXT {
        format!("{}\n\u{2026} trimmed", utf16_slice_prefix(value, MAX_TEXT))
    } else {
        value.to_string()
    }
}

fn record_obj(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn parse_json_obj(value: Option<&str>) -> Map<String, Value> {
    let Some(raw) = value else {
        return Map::new();
    };
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn tool_content(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(blocks)) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| {
                    block
                        .as_object()
                        .and_then(|o| o.get("content"))
                        .and_then(Value::as_object)
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .collect();
            bounded_output(&parts.join("\n"))
        }
        Some(Value::String(s)) => bounded_output(s),
        _ => String::new(),
    }
}

fn stamp(value: i64) -> Option<String> {
    if value <= 0 {
        return None;
    }
    let ms = if (value as f64) < 1e11 {
        value.checked_mul(1000)?
    } else {
        value
    };
    format_iso_ms(ms)
}

/// Row from Devin's `sessions` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinSessionRow {
    pub id: String,
    pub working_directory: String,
    pub main_chain_id: Option<i64>,
    #[serde(default)]
    pub hidden: i64,
    pub model: Option<String>,
    #[serde(default)]
    pub cogs_json: Option<String>,
}

/// Selected session header returned by [`DevinStore::get_session`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinSessionRecord {
    pub main_chain_id: Option<i64>,
    pub model: Option<String>,
    pub cogs_json: Option<String>,
}

/// Row from Devin's `message_nodes` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinMessageNodeRow {
    pub session_id: String,
    pub node_id: i64,
    pub parent_node_id: Option<i64>,
    pub chat_message: Option<String>,
    pub created_at: i64,
}

/// Ancestor node returned by recursive walk (matching SQLite CTE column order for JSON hashing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinAncestryNode {
    pub node_id: i64,
    pub parent_node_id: Option<i64>,
    pub chat_message: Option<String>,
    pub created_at: i64,
    pub depth: usize,
    pub bytes: usize,
}

/// Row from Devin's `tool_call_state` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinToolCallStateRow {
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_call_json: Option<String>,
    pub tool_call_update_json: Option<String>,
}

/// Tool state projection matching SQLite `SELECT tool_call_id, tool_call_json, tool_call_update_json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevinToolState {
    pub tool_call_id: String,
    pub tool_call_json: Option<String>,
    pub tool_call_update_json: Option<String>,
}

/// Injectable read-only store abstraction for Devin's SQLite `sessions.db`.
pub trait DevinStore {
    /// Looks up a visible (`hidden = 0`) session by `(session_id, working_directory)`.
    /// Older stores without a `cogs_json` column return `cogs_json: None`.
    fn get_session(
        &self,
        session_id: &str,
        working_directory: &str,
    ) -> Result<Option<DevinSessionRecord>, DevinStoreError>;

    /// Walks the recursive ancestry chain from `main_chain_id` up to root, respecting
    /// `MAX_NODES` and `MAX_BYTES` exactly as the SQLite CTE in `server/devin.ts`.
    /// Returns nodes in root-to-leaf order (reversed from CTE walk).
    fn ancestry_chain(
        &self,
        session_id: &str,
        main_chain_id: i64,
    ) -> Result<Vec<DevinAncestryNode>, DevinStoreError>;

    /// Returns total UTF-8 byte size of `tool_call_json` + `tool_call_update_json`
    /// for matching `(session_id, tool_call_id IN batch)` rows.
    fn tool_call_state_bytes(
        &self,
        session_id: &str,
        tool_call_ids: &[&str],
    ) -> Result<usize, DevinStoreError>;

    /// Returns `tool_call_state` rows matching `(session_id, tool_call_id IN batch)`.
    fn tool_call_states(
        &self,
        session_id: &str,
        tool_call_ids: &[&str],
    ) -> Result<Vec<DevinToolState>, DevinStoreError>;
}

/// Pure-Rust in-memory implementation of [`DevinStore`] for deterministic unit and diff tests.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MemoryDevinStore {
    #[serde(default = "default_true")]
    pub has_cogs_column: bool,
    #[serde(default)]
    pub sessions: Vec<DevinSessionRow>,
    #[serde(default)]
    pub message_nodes: Vec<DevinMessageNodeRow>,
    #[serde(default)]
    pub tool_call_state: Vec<DevinToolCallStateRow>,
}

const fn default_true() -> bool {
    true
}

impl MemoryDevinStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            has_cogs_column: true,
            sessions: Vec::new(),
            message_nodes: Vec::new(),
            tool_call_state: Vec::new(),
        }
    }
}

impl DevinStore for MemoryDevinStore {
    fn get_session(
        &self,
        session_id: &str,
        working_directory: &str,
    ) -> Result<Option<DevinSessionRecord>, DevinStoreError> {
        let found = self.sessions.iter().find(|s| {
            s.id == session_id && s.working_directory == working_directory && s.hidden == 0
        });
        Ok(found.map(|s| DevinSessionRecord {
            main_chain_id: s.main_chain_id,
            model: s.model.clone(),
            cogs_json: if self.has_cogs_column {
                s.cogs_json.clone()
            } else {
                None
            },
        }))
    }

    fn ancestry_chain(
        &self,
        session_id: &str,
        main_chain_id: i64,
    ) -> Result<Vec<DevinAncestryNode>, DevinStoreError> {
        // Replicate SQLite WITH RECURSIVE ancestry CTE breadth/step semantics.
        let mut queue: Vec<DevinAncestryNode> = Vec::new();
        let mut results: Vec<DevinAncestryNode> = Vec::new();

        for row in &self.message_nodes {
            if row.session_id == session_id && row.node_id == main_chain_id {
                let msg_bytes = row.chat_message.as_deref().unwrap_or("").len();
                let chat_message = if msg_bytes <= MAX_BYTES {
                    row.chat_message.clone()
                } else {
                    None
                };
                queue.push(DevinAncestryNode {
                    node_id: row.node_id,
                    parent_node_id: row.parent_node_id,
                    chat_message,
                    created_at: row.created_at,
                    depth: 1,
                    bytes: msg_bytes,
                });
            }
        }

        let mut head = 0usize;
        while head < queue.len() {
            let current = queue[head].clone();
            head += 1;
            let depth = current.depth;
            let bytes = current.bytes;
            let parent_id = current.parent_node_id;
            results.push(current);

            if depth < MAX_NODES + 1
                && bytes <= MAX_BYTES
                && let Some(pid) = parent_id
            {
                for row in &self.message_nodes {
                    if row.session_id == session_id && row.node_id == pid {
                        let next_bytes =
                            bytes.saturating_add(row.chat_message.as_deref().unwrap_or("").len());
                        let chat_message = if next_bytes <= MAX_BYTES {
                            row.chat_message.clone()
                        } else {
                            None
                        };
                        queue.push(DevinAncestryNode {
                            node_id: row.node_id,
                            parent_node_id: row.parent_node_id,
                            chat_message,
                            created_at: row.created_at,
                            depth: depth + 1,
                            bytes: next_bytes,
                        });
                    }
                }
            }
        }

        results.reverse();
        Ok(results)
    }

    fn tool_call_state_bytes(
        &self,
        session_id: &str,
        tool_call_ids: &[&str],
    ) -> Result<usize, DevinStoreError> {
        let id_set: HashSet<&str> = tool_call_ids.iter().copied().collect();
        let total = self
            .tool_call_state
            .iter()
            .filter(|row| {
                row.session_id == session_id && id_set.contains(row.tool_call_id.as_str())
            })
            .map(|row| {
                row.tool_call_json.as_deref().unwrap_or("").len()
                    + row.tool_call_update_json.as_deref().unwrap_or("").len()
            })
            .sum();
        Ok(total)
    }

    fn tool_call_states(
        &self,
        session_id: &str,
        tool_call_ids: &[&str],
    ) -> Result<Vec<DevinToolState>, DevinStoreError> {
        let id_set: HashSet<&str> = tool_call_ids.iter().copied().collect();
        Ok(self
            .tool_call_state
            .iter()
            .filter(|row| {
                row.session_id == session_id && id_set.contains(row.tool_call_id.as_str())
            })
            .map(|row| DevinToolState {
                tool_call_id: row.tool_call_id.clone(),
                tool_call_json: row.tool_call_json.clone(),
                tool_call_update_json: row.tool_call_update_json.clone(),
            })
            .collect())
    }
}

/// Pagination options for [`devin_conversation`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DevinPageOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<f64>,
}

/// Page returned by [`devin_conversation`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DevinPage {
    pub source: String,
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    pub cursor: Option<String>,
    pub history_id: String,
    pub version: String,
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    nodes: Vec<i64>,
    revision: u64,
    epoch: String,
}

/// Stateful history/revision tracker for Devin conversations (bounded LRU of 64 keys).
#[derive(Debug)]
pub struct DevinHistoryTracker {
    process_salt: String,
    next_epoch_seq: u64,
    histories: IndexMap<String, HistoryEntry>,
}

impl DevinHistoryTracker {
    #[must_use]
    pub fn new(process_salt: impl Into<String>) -> Self {
        Self {
            process_salt: process_salt.into(),
            next_epoch_seq: 0,
            histories: IndexMap::new(),
        }
    }

    pub fn forget(&mut self, session_id: Option<&str>, cwd: Option<&str>, db_path: Option<&str>) {
        match (session_id, cwd) {
            (Some(sid), Some(c)) => {
                let db = db_path
                    .map(ToString::to_string)
                    .unwrap_or_else(default_devin_db_path);
                if let Ok(key) = serde_json::to_string(&[db.as_str(), sid, c]) {
                    self.histories.shift_remove(&key);
                }
            }
            _ => self.histories.clear(),
        }
    }

    fn next_epoch(&mut self) -> String {
        self.next_epoch_seq = self.next_epoch_seq.wrapping_add(1);
        format!("{}:epoch-{}", self.process_salt, self.next_epoch_seq)
    }

    /// Reads a Devin conversation page from `store` using this tracker's revision/epoch state.
    pub fn read_conversation(
        &mut self,
        store: &dyn DevinStore,
        session_id: &str,
        cwd: &str,
        options: &DevinPageOptions,
        db_path: &str,
    ) -> Result<DevinPage, DevinError> {
        let session = store
            .get_session(session_id, cwd)
            .map_err(|_| DevinError::HistoryUnavailable)?
            .ok_or(DevinError::HistoryUnavailable)?;

        if let Some(main_id) = session.main_chain_id
            && !is_safe_integer(main_id)
        {
            return Err(DevinError::HistoryUnavailable);
        }

        let chain = match session.main_chain_id {
            None => Vec::new(),
            Some(main_id) => store
                .ancestry_chain(session_id, main_id)
                .map_err(|_| DevinError::HistoryUnavailable)?,
        };

        if let Some(first) = chain.first()
            && (first.parent_node_id.is_some()
                || chain.len() > MAX_NODES
                || first.bytes > MAX_BYTES)
        {
            return Err(DevinError::HistoryUnavailable);
        }
        if session.main_chain_id.is_some() && chain.is_empty() {
            return Err(DevinError::HistoryUnavailable);
        }

        let mut ids = Vec::with_capacity(chain.len());
        let mut unique_ids = HashSet::with_capacity(chain.len());
        for node in &chain {
            if !is_safe_integer(node.node_id) {
                return Err(DevinError::HistoryUnavailable);
            }
            if let Some(pid) = node.parent_node_id
                && !is_safe_integer(pid)
            {
                return Err(DevinError::HistoryUnavailable);
            }
            if !unique_ids.insert(node.node_id) {
                return Err(DevinError::HistoryUnavailable);
            }
            ids.push(node.node_id);
        }

        let key = serde_json::to_string(&[db_path, session_id, cwd])
            .map_err(|_| DevinError::HistoryUnavailable)?;
        let previous = self.histories.get(&key).cloned();
        let replacement = previous.as_ref().is_some_and(|prev| {
            ids.len() < prev.nodes.len()
                || prev
                    .nodes
                    .iter()
                    .enumerate()
                    .any(|(index, id)| ids.get(index) != Some(id))
        });
        let revision = previous.as_ref().map_or(0, |p| p.revision) + u64::from(replacement);
        let epoch = match previous {
            Some(prev) => prev.epoch,
            None => self.next_epoch(),
        };
        self.histories.shift_remove(&key);
        self.histories.insert(
            key.clone(),
            HistoryEntry {
                nodes: ids.clone(),
                revision,
                epoch: epoch.clone(),
            },
        );
        if self.histories.len() > MAX_HISTORY_ENTRIES {
            self.histories.shift_remove_index(0);
        }

        let mut hid_hasher = Sha256::new();
        hid_hasher.update(key.as_bytes());
        hid_hasher.update(self.process_salt.as_bytes());
        hid_hasher.update(epoch.as_bytes());
        hid_hasher.update(revision.to_string().as_bytes());
        let history_id = hex_lower(&hid_hasher.finalize());

        let before = parse_node_cursor(options.before.as_deref(), session_id, &epoch, revision)?;
        let since = parse_node_cursor(options.since.as_deref(), session_id, &epoch, revision)?;
        let from = parse_node_cursor(options.from.as_deref(), session_id, &epoch, revision)?;

        let positions: HashMap<i64, usize> = ids
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, index))
            .collect();
        for boundary in [before, since, from].into_iter().flatten() {
            if !positions.contains_key(&boundary) {
                return Err(DevinError::HistoryChanged);
            }
        }

        let mut call_ids_set = indexmap::IndexSet::new();
        for node in &chain {
            let message = parse_json_obj(node.chat_message.as_deref());
            if message.get("role").and_then(Value::as_str) == Some("assistant")
                && let Some(Value::Array(tool_calls)) = message.get("tool_calls")
            {
                for raw in tool_calls {
                    let id = text_val(raw.as_object().and_then(|o| o.get("id")));
                    if !id.is_empty() {
                        call_ids_set.insert(id);
                    }
                }
            }
        }
        let call_ids: Vec<String> = call_ids_set.into_iter().collect();

        let mut state_bytes = 0usize;
        for chunk in call_ids.chunks(TOOL_BATCH_SIZE) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let batch_bytes = store
                .tool_call_state_bytes(session_id, &refs)
                .map_err(|_| DevinError::HistoryUnavailable)?;
            state_bytes = state_bytes.saturating_add(batch_bytes);
            if state_bytes > MAX_BYTES {
                return Err(DevinError::HistoryUnavailable);
            }
        }

        let mut states: Vec<DevinToolState> = Vec::new();
        for chunk in call_ids.chunks(TOOL_BATCH_SIZE) {
            let refs: Vec<&str> = chunk.iter().map(String::as_str).collect();
            let mut batch_states = store
                .tool_call_states(session_id, &refs)
                .map_err(|_| DevinError::HistoryUnavailable)?;
            states.append(&mut batch_states);
        }

        let mut updates: HashMap<String, DevinToolState> = HashMap::new();
        for state in &states {
            updates.insert(state.tool_call_id.clone(), state.clone());
        }

        let session_skills = devin_session_skills(session.cogs_json.as_deref());
        let mut ver_hasher = Sha256::new();
        ver_hasher.update(history_id.as_bytes());
        let main_chain_str = match session.main_chain_id {
            Some(id) => id.to_string(),
            None => "null".to_string(),
        };
        ver_hasher.update(main_chain_str.as_bytes());
        let model_json =
            serde_json::to_string(&session.model).map_err(|_| DevinError::HistoryUnavailable)?;
        ver_hasher.update(model_json.as_bytes());
        let skills_vec: Vec<&str> = session_skills.iter().map(String::as_str).collect();
        let skills_json =
            serde_json::to_string(&skills_vec).map_err(|_| DevinError::HistoryUnavailable)?;
        ver_hasher.update(skills_json.as_bytes());
        for node in &chain {
            let node_json =
                serde_json::to_string(node).map_err(|_| DevinError::HistoryUnavailable)?;
            ver_hasher.update(node_json.as_bytes());
        }
        states.sort_by(|a, b| a.tool_call_id.cmp(&b.tool_call_id));
        for state in &states {
            let state_json =
                serde_json::to_string(state).map_err(|_| DevinError::HistoryUnavailable)?;
            ver_hasher.update(state_json.as_bytes());
        }
        let version = hex_lower(&ver_hasher.finalize());

        let mut turns: Vec<(i64, ConversationTurn)> = Vec::new();
        let mut pending: HashMap<String, (usize, usize)> = HashMap::new();
        let mut metadata = ConversationMetadata {
            model: session.model.clone(),
            reasoning_effort: None,
            context: None,
            provider: None,
            permission_mode: None,
        };

        for node in &chain {
            let message = parse_json_obj(node.chat_message.as_deref());
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "system" {
                continue;
            }
            let meta_val = message.get("metadata");
            let meta = record_obj(meta_val);
            if let Some(gen_model) = meta.get("generation_model").and_then(Value::as_str) {
                metadata.model = Some(text_str(gen_model));
            }
            if let Some(effort) = meta.get("reasoning_effort").and_then(Value::as_str) {
                metadata.reasoning_effort = Some(text_str(effort));
            }

            let ts = meta
                .get("created_at")
                .and_then(Value::as_str)
                .filter(|s| zoned_iso_re().is_some_and(|re| re.is_match(s)))
                .and_then(parse_iso_date_ms)
                .and_then(format_iso_ms)
                .or_else(|| stamp(node.created_at));

            if role == "tool" {
                let call_id = text_val(message.get("tool_call_id"));
                if let Some(&(turn_idx, part_idx)) = pending.get(&call_id)
                    && let Some(part_obj) = turns
                        .get_mut(turn_idx)
                        .and_then(|(_, t)| t.parts.get_mut(part_idx))
                        .and_then(Value::as_object_mut)
                {
                    if let Some(content_str) = message.get("content").and_then(Value::as_str)
                        && !content_str.is_empty()
                    {
                        part_obj.insert(
                            "output".to_string(),
                            Value::String(tool_content(Some(&Value::String(
                                content_str.to_string(),
                            )))),
                        );
                    }
                    if message.get("is_error").and_then(Value::as_bool) == Some(true)
                        || message.get("error").and_then(Value::as_bool) == Some(true)
                    {
                        part_obj.insert("error".to_string(), Value::Bool(true));
                    }
                    let success = meta
                        .get("extensions")
                        .and_then(Value::as_object)
                        .and_then(|e| e.get("chisel/tool_result_meta"))
                        .and_then(Value::as_object)
                        .and_then(|r| r.get("success"))
                        .and_then(Value::as_bool);
                    let is_err = part_obj.get("error").and_then(Value::as_bool) == Some(true);
                    if let Some(skill_obj) =
                        part_obj.get_mut("skill").and_then(Value::as_object_mut)
                    {
                        if is_err || success == Some(false) {
                            skill_obj
                                .insert("status".to_string(), Value::String("failed".to_string()));
                        } else if success == Some(true) {
                            skill_obj
                                .insert("status".to_string(), Value::String("loaded".to_string()));
                        }
                    }
                }
                continue;
            }

            if role != "user" && role != "assistant" {
                continue;
            }

            let mut parts: Vec<Value> = Vec::new();
            let mut new_pending_offsets: Vec<(String, usize)> = Vec::new();

            if role == "assistant" {
                let thinking = match message.get("thinking") {
                    Some(Value::String(s)) => text_str(s),
                    Some(Value::Object(o)) => text_val(o.get("thinking")),
                    _ => String::new(),
                };
                if !thinking.is_empty() {
                    let mut p = Map::new();
                    p.insert("kind".to_string(), Value::String("thinking".to_string()));
                    p.insert("text".to_string(), Value::String(thinking));
                    parts.push(Value::Object(p));
                }
            }

            let stored = text_val(message.get("content"));
            let content = if role == "user" {
                let meta_value = Value::Object(meta);
                text_str(&devin_user_text(&stored, Some(&meta_value)))
            } else {
                stored.clone()
            };
            if !content.is_empty() {
                let mut p = Map::new();
                p.insert("kind".to_string(), Value::String("text".to_string()));
                p.insert("text".to_string(), Value::String(content.clone()));
                parts.push(Value::Object(p));
            }

            if role == "user"
                && let Some(prompt_skill) = devin_prompt_skill(&stored, &content, &session_skills)
                && let Ok(skill_val) = serde_json::to_value(prompt_skill)
            {
                let mut p = Map::new();
                p.insert("kind".to_string(), Value::String("skill".to_string()));
                p.insert("skill".to_string(), skill_val);
                parts.push(Value::Object(p));
            }

            if role == "assistant"
                && let Some(Value::Array(tool_calls)) = message.get("tool_calls")
            {
                for raw_call in tool_calls {
                    let call = record_obj(Some(raw_call));
                    let call_name = text_val(call.get("name"));
                    if call_name.is_empty() {
                        continue;
                    }
                    let id = text_val(call.get("id"));
                    if !id.is_empty()
                        && (pending.contains_key(&id)
                            || new_pending_offsets.iter().any(|(k, _)| k == &id))
                    {
                        continue;
                    }
                    let state = updates.get(&id);
                    let update =
                        parse_json_obj(state.and_then(|s| s.tool_call_update_json.as_deref()));
                    let saved = parse_json_obj(state.and_then(|s| s.tool_call_json.as_deref()));
                    let args_val = call.get("arguments").or_else(|| saved.get("rawInput"));
                    let input = match args_val {
                        Some(Value::String(s)) => text_str(s),
                        None => String::new(),
                        Some(other) => {
                            let serialized = serde_json::to_string(other).unwrap_or_default();
                            text_str(&serialized)
                        }
                    };
                    let update_title = text_val(update.get("title"));
                    let saved_title = text_val(saved.get("title"));
                    let summary = if !update_title.is_empty() {
                        update_title
                    } else if !saved_title.is_empty() {
                        saved_title
                    } else {
                        call_name.clone()
                    };
                    let mut part = Map::new();
                    part.insert("kind".to_string(), Value::String("tool".to_string()));
                    part.insert("name".to_string(), Value::String(call_name.clone()));
                    part.insert("summary".to_string(), Value::String(summary));
                    part.insert("input".to_string(), Value::String(input));
                    part.insert(
                        "output".to_string(),
                        Value::String(tool_content(update.get("content"))),
                    );
                    let update_status = update.get("status").and_then(Value::as_str);
                    if matches!(update_status, Some("error" | "failed")) {
                        part.insert("error".to_string(), Value::Bool(true));
                    }
                    let parsed_args = match args_val {
                        Some(Value::String(s)) => parse_json_obj(Some(s)),
                        other => record_obj(other),
                    };
                    if let Some(skill) = devin_tool_skill(&call_name, &parsed_args, update_status)
                        && let Ok(skill_val) = serde_json::to_value(skill)
                    {
                        part.insert("skill".to_string(), skill_val);
                    }
                    let offset = parts.len();
                    parts.push(Value::Object(part));
                    if !id.is_empty() {
                        new_pending_offsets.push((id, offset));
                    }
                }
            }

            if !parts.is_empty() {
                let is_assistant_continuation = role == "assistant"
                    && turns
                        .last()
                        .is_some_and(|(_, t)| t.role == TurnRole::Assistant);
                if is_assistant_continuation {
                    let turn_idx = turns.len() - 1;
                    if let Some((_, last_turn)) = turns.last_mut() {
                        let base = last_turn.parts.len();
                        last_turn.parts.extend(parts);
                        last_turn.end_ts = ts;
                        for (id, offset) in new_pending_offsets {
                            pending.insert(id, (turn_idx, base + offset));
                        }
                    }
                } else {
                    let turn_idx = turns.len();
                    let turn_role = if role == "user" {
                        TurnRole::User
                    } else {
                        TurnRole::Assistant
                    };
                    turns.push((
                        node.node_id,
                        ConversationTurn {
                            role: turn_role,
                            ts,
                            end_ts: None,
                            text_rows: None,
                            parts,
                        },
                    ));
                    for (id, offset) in new_pending_offsets {
                        pending.insert(id, (turn_idx, offset));
                    }
                }
            }
        }

        let limit = normalize_limit(options.limit);
        let in_range: Vec<(i64, ConversationTurn)> = turns
            .iter()
            .filter(|(node_id, _)| {
                let Some(&pos) = positions.get(node_id) else {
                    return false;
                };
                let ok_before = before
                    .and_then(|b| positions.get(&b))
                    .is_none_or(|&bpos| pos < bpos);
                let ok_since = since
                    .and_then(|s| positions.get(&s))
                    .is_none_or(|&spos| pos >= spos);
                let ok_from = from
                    .and_then(|f| positions.get(&f))
                    .is_none_or(|&fpos| pos >= fpos);
                ok_before && ok_since && ok_from
            })
            .cloned()
            .collect();

        let page: Vec<(i64, ConversationTurn)> = if options.limit.is_none()
            && let Some(prompts_raw) = options.prompts
            && prompts_raw.is_finite()
        {
            let prompts = (prompts_raw.floor() as isize).clamp(1, 50) as usize;
            let start = prompts_back(&in_range, prompts);
            let tail = &in_range[start..];
            let slice_start = tail.len().saturating_sub(200);
            tail[slice_start..].to_vec()
        } else {
            let slice_start = in_range.len().saturating_sub(limit);
            in_range[slice_start..].to_vec()
        };

        let first = page.first().map(|(node_id, _)| *node_id);
        let first_all = turns.first().map(|(node_id, _)| *node_id);
        let page_cursor = match first {
            None => None,
            Some(f) if from.is_none() && Some(f) == first_all => None,
            Some(f) if from == Some(f) => options.from.clone(),
            Some(f) => Some(encode_cursor(session_id, &epoch, revision, f)),
        };

        Ok(DevinPage {
            source: "devin-transcript".to_string(),
            turns: page.into_iter().map(|(_, turn)| turn).collect(),
            metadata,
            cursor: page_cursor,
            history_id,
            version,
        })
    }
}

fn normalize_limit(raw: Option<f64>) -> usize {
    let val = raw.unwrap_or(100.0);
    if !val.is_finite() {
        return 100;
    }
    let floored = val.floor();
    let effective = if floored == 0.0 { 100.0 } else { floored };
    effective.clamp(1.0, 200.0) as usize
}

fn prompts_back(turns: &[(i64, ConversationTurn)], prompts: usize) -> usize {
    let mut users = 0usize;
    for index in (0..turns.len()).rev() {
        if turns[index].1.role == TurnRole::User {
            users += 1;
            if users == prompts {
                return index;
            }
        }
    }
    0
}

fn encode_cursor(id: &str, epoch: &str, revision: u64, node: i64) -> String {
    serde_json::to_string(&(id, epoch, revision, node)).unwrap_or_default()
}

fn parse_node_cursor(
    value: Option<&str>,
    id: &str,
    epoch: &str,
    revision: u64,
) -> Result<Option<i64>, DevinError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let decoded: Value = serde_json::from_str(raw).map_err(|_| DevinError::HistoryChanged)?;
    let Some(arr) = decoded.as_array() else {
        return Err(DevinError::HistoryChanged);
    };
    if arr.len() != 4 {
        return Err(DevinError::HistoryChanged);
    }
    if arr[0].as_str() != Some(id)
        || arr[1].as_str() != Some(epoch)
        || arr[2].as_u64() != Some(revision)
    {
        return Err(DevinError::HistoryChanged);
    }
    let Some(node) = arr[3].as_i64() else {
        return Err(DevinError::HistoryChanged);
    };
    if !is_safe_integer(node) || node < 0 {
        return Err(DevinError::HistoryChanged);
    }
    Ok(Some(node))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Returns the default Devin SQLite database path (`$XDG_DATA_HOME/devin/cli/sessions.db`
/// or `~/.local/share/devin/cli/sessions.db`).
#[must_use]
pub fn default_devin_db_path() -> String {
    let xdg = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty());
    let home = std::env::var("HOME").unwrap_or_default();
    default_devin_db_path_with(xdg.as_deref(), &home)
}

#[must_use]
pub fn default_devin_db_path_with(xdg_data_home: Option<&str>, home: &str) -> String {
    let base = match xdg_data_home {
        Some(xdg) if !xdg.is_empty() => PathBuf::from(xdg),
        _ => PathBuf::from(home).join(".local").join("share"),
    };
    base.join("devin")
        .join("cli")
        .join("sessions.db")
        .to_string_lossy()
        .into_owned()
}

fn global_tracker() -> &'static Mutex<DevinHistoryTracker> {
    static TRACKER: OnceLock<Mutex<DevinHistoryTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| Mutex::new(DevinHistoryTracker::new("ovis-devin-process")))
}

/// Clears cached Devin revision/epoch state (all entries if `session_id` or `cwd` is `None`).
pub fn forget_devin_state(session_id: Option<&str>, cwd: Option<&str>, db_path: Option<&str>) {
    if let Ok(mut guard) = global_tracker().lock() {
        guard.forget(session_id, cwd, db_path);
    }
}

/// Reads a Devin conversation page using the process-wide revision tracker.
pub fn devin_conversation(
    store: &dyn DevinStore,
    session_id: &str,
    cwd: &str,
    options: &DevinPageOptions,
    db_path: Option<&str>,
) -> Result<DevinPage, DevinError> {
    let db = db_path
        .map(ToString::to_string)
        .unwrap_or_else(default_devin_db_path);
    let mut guard = global_tracker()
        .lock()
        .map_err(|_| DevinError::HistoryUnavailable)?;
    guard.read_conversation(store, session_id, cwd, options, &db)
}
