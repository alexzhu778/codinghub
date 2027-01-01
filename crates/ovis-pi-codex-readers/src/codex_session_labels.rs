//! 1:1 Rust port of Ovis `server/codex-session-labels.ts`.
//!
//! Parses Codex JSONL session index lines and queries bounded thread metadata
//! (`name`, `legacyTitle`, `firstMessage`) from a Codex threads SQL store.

use std::collections::HashSet;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// Parses Codex's append-only session index JSONL lines into `lowercased_id -> thread_name`.
///
/// The last valid entry for an ID wins (including an empty string clearing a previous name).
/// Malformed JSON lines are skipped to match `codexIndexedNames`.
#[must_use]
pub fn codex_indexed_names<S: AsRef<str>>(lines: &[S]) -> IndexMap<String, String> {
    let mut names = IndexMap::new();
    for line in lines {
        let Ok(entry) = serde_json::from_str::<Value>(line.as_ref()) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if let (Some(id), Some(thread_name)) = (
            obj.get("id").and_then(Value::as_str),
            obj.get("thread_name").and_then(Value::as_str),
        ) {
            names.insert(id.to_lowercase(), thread_name.to_string());
        }
    }
    names
}

/// Truncation limits for [`codex_stored_labels`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexLabelLimits {
    /// Maximum character length for `name` or `legacyTitle`.
    pub title: usize,
    /// Maximum character length for `first_user_message`.
    pub message: usize,
}

/// Stored metadata label for a Codex thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexStoredLabel {
    /// Explicit thread name (`name` column), if present and text.
    pub name: Option<String>,
    /// Legacy title (`title` column when `name` column does not exist), if present and text.
    pub legacy_title: Option<String>,
    /// First user message (`first_user_message` column), if present and text.
    pub first_message: Option<String>,
}

/// Raw row returned by [`CodexThreadsStore::query_threads`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawThreadLabelRow {
    /// Raw `id` column value.
    pub id: Value,
    /// Raw `name` column value.
    #[serde(default)]
    pub name: Value,
    /// Raw `legacyTitle` column value.
    #[serde(default)]
    pub legacy_title: Value,
    /// Raw `firstMessage` column value.
    #[serde(default)]
    pub first_message: Value,
}

/// Abstraction over a Codex SQLite `threads` table store.
pub trait CodexThreadsStore {
    /// Returns column names from `PRAGMA table_info('threads')`.
    fn table_columns(&self) -> Result<Vec<String>>;

    /// Executes the generated `SELECT` query with bound `ids`.
    fn query_threads(&self, sql: &str, ids: &[String]) -> Result<Vec<RawThreadLabelRow>>;
}

/// Builds the exact SQL query used by `codexStoredLabels`, or returns `None` when
/// `ids_len == 0` or the `threads` table lacks an `id` column.
#[must_use]
pub fn build_stored_labels_sql(
    columns: &HashSet<String>,
    ids_len: usize,
    limits: CodexLabelLimits,
) -> Option<String> {
    if ids_len == 0 || !columns.contains("id") {
        return None;
    }
    let text_of = |col: &str, limit: usize| {
        format!("CASE WHEN typeof({col}) = 'text' THEN substr({col}, 1, {limit}) END")
    };
    let name_expr = if columns.contains("name") {
        text_of("name", limits.title)
    } else {
        "NULL".to_string()
    };
    let legacy_title_expr = if !columns.contains("name") && columns.contains("title") {
        text_of("title", limits.title)
    } else {
        "NULL".to_string()
    };
    let first_expr = if columns.contains("first_user_message") {
        text_of("first_user_message", limits.message)
    } else {
        "NULL".to_string()
    };
    let placeholders = vec!["?"; ids_len].join(", ");
    Some(format!(
        "SELECT id, {name_expr} AS name, {legacy_title_expr} AS legacyTitle, {first_expr} AS firstMessage FROM threads WHERE id COLLATE NOCASE IN ({placeholders}) LIMIT {ids_len}"
    ))
}

/// Reads bounded thread metadata from `store` for `ids`, matching `codexStoredLabels`.
///
/// Propagates store/SQL errors explicitly via [`Result`].
pub fn codex_stored_labels(
    store: &dyn CodexThreadsStore,
    ids: &[String],
    limits: CodexLabelLimits,
) -> Result<IndexMap<String, CodexStoredLabel>> {
    if ids.is_empty() {
        return Ok(IndexMap::new());
    }
    let columns: HashSet<String> = store.table_columns()?.into_iter().collect();
    let Some(sql) = build_stored_labels_sql(&columns, ids.len(), limits) else {
        return Ok(IndexMap::new());
    };
    let rows = store.query_threads(&sql, ids)?;
    let mut by_id = IndexMap::new();
    for row in rows {
        let Some(id) = row.id.as_str() else {
            continue;
        };
        by_id.insert(
            id.to_lowercase(),
            CodexStoredLabel {
                name: row.name.as_str().map(str::to_string),
                legacy_title: row.legacy_title.as_str().map(str::to_string),
                first_message: row.first_message.as_str().map(str::to_string),
            },
        );
    }
    Ok(by_id)
}

/// In-memory reference implementation of [`CodexThreadsStore`] with exact SQLite
/// `typeof(col) = 'text'`, `substr(col, 1, limit)`, `COLLATE NOCASE IN`, and `LIMIT` semantics.
#[derive(Debug, Clone, Default)]
pub struct InMemoryThreadsStore {
    /// Columns declared on the simulated `threads` table.
    pub columns: Vec<String>,
    /// Rows stored as JSON objects mapping column names to values.
    pub rows: Vec<IndexMap<String, Value>>,
}

impl InMemoryThreadsStore {
    /// Creates a new in-memory threads table with the given column names and rows.
    #[must_use]
    pub fn new(columns: Vec<String>, rows: Vec<IndexMap<String, Value>>) -> Self {
        Self { columns, rows }
    }
}

fn sqlite_substr(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

fn extract_limit_from_sql(sql: &str, col: &str) -> Option<usize> {
    let needle = format!("substr({col}, 1, ");
    let start = sql.find(&needle)? + needle.len();
    let rest = &sql[start..];
    let end = rest.find(')')?;
    rest[..end].parse().ok()
}

impl CodexThreadsStore for InMemoryThreadsStore {
    fn table_columns(&self) -> Result<Vec<String>> {
        Ok(self.columns.clone())
    }

    fn query_threads(&self, sql: &str, ids: &[String]) -> Result<Vec<RawThreadLabelRow>> {
        if !sql.starts_with("SELECT id, ") {
            return Err(Error::InvalidArgument(format!(
                "Unexpected SQL query: {sql}"
            )));
        }
        let col_set: HashSet<&str> = self.columns.iter().map(String::as_str).collect();
        let wanted: HashSet<String> = ids.iter().map(|id| id.to_ascii_lowercase()).collect();
        let name_limit = extract_limit_from_sql(sql, "name");
        let title_limit = extract_limit_from_sql(sql, "title");
        let first_limit = extract_limit_from_sql(sql, "first_user_message");

        let mut out = Vec::new();
        for row in &self.rows {
            if out.len() >= ids.len() {
                break;
            }
            let id_val = row.get("id").cloned().unwrap_or(Value::Null);
            let matches_id = id_val
                .as_str()
                .is_some_and(|s| wanted.contains(&s.to_ascii_lowercase()));
            if !matches_id {
                continue;
            }
            let text_col = |col: &str, limit: Option<usize>| -> Value {
                if !col_set.contains(col) {
                    return Value::Null;
                }
                let Some(lim) = limit else {
                    return Value::Null;
                };
                match row.get(col) {
                    Some(Value::String(s)) => Value::String(sqlite_substr(s, lim)),
                    _ => Value::Null,
                }
            };
            out.push(RawThreadLabelRow {
                id: id_val,
                name: text_col("name", name_limit),
                legacy_title: if col_set.contains("name") {
                    Value::Null
                } else {
                    text_col("title", title_limit)
                },
                first_message: text_col("first_user_message", first_limit),
            });
        }
        Ok(out)
    }
}
