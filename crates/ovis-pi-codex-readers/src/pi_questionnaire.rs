//! 1:1 Rust port of Ovis `server/pi-questionnaire.ts`.
//!
//! Computes pending `questionnaire` tool calls on the active Pi branch,
//! verifying strict root-to-leaf ancestry before authorizing a prompt answer.

use std::collections::HashSet;
use std::fs::Metadata;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::pi_tree::{BoundFiles, PiIndexCache};
use crate::time_util::{ctime_nanos, file_identity, mtime_nanos};

const MAX_CACHE_ENTRIES: usize = 4;

/// An unresolved `questionnaire` tool call on the active Pi branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiQuestionnaireCall {
    /// Tool call identifier.
    pub id: String,
    /// Raw JSON arguments supplied to the `questionnaire` tool call.
    pub args: Value,
}

#[derive(Debug, Clone)]
struct CachedQuestionnaires {
    stamp: String,
    calls: Vec<PiQuestionnaireCall>,
}

fn metadata_stamp(meta: &Metadata) -> String {
    format!(
        "{}:{}:{}:{}",
        file_identity(meta),
        meta.len(),
        mtime_nanos(meta),
        ctime_nanos(meta)
    )
}

/// LRU cache for [`pending_pi_questionnaires`](PiQuestionnaireCache::pending).
#[derive(Debug, Default)]
pub struct PiQuestionnaireCache {
    cache: IndexMap<PathBuf, CachedQuestionnaires>,
}

impl PiQuestionnaireCache {
    /// Creates an empty questionnaire cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all cached entries.
    pub fn clear(&mut self) {
        self.cache.clear();
    }

    /// Returns pending `questionnaire` calls on the active Pi branch for `path`.
    ///
    /// Returns `Ok(None)` when the transcript fails strict ancestry authorization
    /// (non-file, broken/cyclic/duplicate ancestry, missing `parentId` key,
    /// duplicate open tool call ID, or concurrent file change).
    /// Returns `Err(...)` on filesystem I/O failure or malformed JSONL.
    pub fn pending(
        &mut self,
        path: &Path,
        index_cache: &mut PiIndexCache,
        bound: Option<&BoundFiles>,
    ) -> Result<Option<Vec<PiQuestionnaireCall>>> {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidArgument(
                "Pi transcript path must not be empty".to_string(),
            ));
        }
        let before = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        let before_stamp = metadata_stamp(&before);

        let cached = self.cache.shift_remove(path);
        if let Some(hit) = cached
            && hit.stamp == before_stamp
        {
            let calls = hit.calls.clone();
            self.cache.insert(path.to_path_buf(), hit);
            return Ok(Some(calls));
        }

        if !before.is_file() {
            return Ok(None);
        }

        let (index_file, last_entry_id) = {
            let index = index_cache.entry_index(path, bound)?;
            let Some(last) = index.entries.last() else {
                return Ok(None);
            };
            (index.file.clone(), last.id.clone())
        };
        if index_file != file_identity(&before) {
            return Ok(None);
        }

        let ranges = index_cache.branch_record_ranges(path, before.len(), bound)?;
        let mut open: IndexMap<String, PiQuestionnaireCall> = IndexMap::new();
        let mut expected_parent: Option<String> = None;
        let mut leaf: Option<String> = None;
        let mut seen: HashSet<String> = HashSet::new();

        for item in ranges {
            let entry: Value = serde_json::from_str(&item.line).map_err(|e| {
                Error::InvalidFormat(format!("Malformed JSON in Pi questionnaire branch: {e}"))
            })?;
            let Some(obj) = entry.as_object() else {
                return Ok(None);
            };
            let Some(id) = obj.get("id").and_then(Value::as_str) else {
                return Ok(None);
            };
            if id.is_empty() || seen.contains(id) {
                return Ok(None);
            }
            // Strict check: `parentId` key must exist and match `expected_parent`
            // (JSON `null` matches `None`; absent key corresponds to JS `undefined !== null`).
            let Some(parent_val) = obj.get("parentId") else {
                return Ok(None);
            };
            let parent_matches = match (&expected_parent, parent_val) {
                (None, Value::Null) => true,
                (Some(expected), Value::String(actual)) => actual == expected,
                _ => false,
            };
            if !parent_matches {
                return Ok(None);
            }

            seen.insert(id.to_string());
            expected_parent = Some(id.to_string());
            leaf = Some(id.to_string());

            if obj.get("type").and_then(Value::as_str) != Some("message") {
                continue;
            }
            let Some(message) = obj.get("message").and_then(Value::as_object) else {
                continue;
            };
            let role = message.get("role").and_then(Value::as_str);
            if role == Some("assistant")
                && let Some(content) = message.get("content").and_then(Value::as_array)
            {
                for part in content {
                    let Some(part_obj) = part.as_object() else {
                        continue;
                    };
                    if part_obj.get("type").and_then(Value::as_str) != Some("toolCall")
                        || part_obj.get("name").and_then(Value::as_str) != Some("questionnaire")
                        || part_obj.get("incomplete").and_then(Value::as_bool) == Some(true)
                    {
                        continue;
                    }
                    let Some(call_id) = part_obj.get("id").and_then(Value::as_str) else {
                        return Ok(None);
                    };
                    if call_id.is_empty() || open.contains_key(call_id) {
                        return Ok(None);
                    }
                    let args = part_obj.get("arguments").cloned().unwrap_or(Value::Null);
                    open.insert(
                        call_id.to_string(),
                        PiQuestionnaireCall {
                            id: call_id.to_string(),
                            args,
                        },
                    );
                }
            } else if role == Some("toolResult")
                && let Some(tool_call_id) = message.get("toolCallId").and_then(Value::as_str)
            {
                open.shift_remove(tool_call_id);
            }
        }

        let after = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        if leaf.as_deref() != Some(last_entry_id.as_str()) || metadata_stamp(&after) != before_stamp
        {
            return Ok(None);
        }

        let calls: Vec<PiQuestionnaireCall> = open.into_values().collect();
        self.cache.insert(
            path.to_path_buf(),
            CachedQuestionnaires {
                stamp: before_stamp,
                calls: calls.clone(),
            },
        );
        if self.cache.len() > MAX_CACHE_ENTRIES {
            self.cache.shift_remove_index(0);
        }
        Ok(Some(calls))
    }
}
