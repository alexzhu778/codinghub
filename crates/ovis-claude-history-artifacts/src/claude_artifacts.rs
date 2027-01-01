//! Port of `server/claude-artifacts.ts`.
//!
//! Reads the pages a Claude Code session published with its `Artifact` tool from the
//! session's JSONL transcript, incrementally from where the last read stopped.

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::js_blank::js_trim;
use crate::stubs::{
    format_iso_timestamp, parse_iso_timestamp_ms, plain, posix_basename, read_lines, remember,
    slice_utf16,
};

pub const LINE_BUDGET: usize = 8 * 1024 * 1024;
pub const MAX_FILES: usize = 64;
pub const MAX_ARTIFACTS: usize = 100;

/// One page a Claude Code session published with its Artifact tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeArtifact {
    pub url: String,
    pub title: Option<String>,
    pub at: Option<String>,
}

fn page_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"https://claude\.ai/(?:code/)?artifact/[A-Za-z0-9_-]+").expect("valid regex")
    })
}

fn words(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        None
    } else {
        Some(slice_utf16(trimmed, 300).to_owned())
    }
}

fn said(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|part| {
                part.as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[derive(Debug, Clone)]
struct ReadState {
    id: String,
    offset: u64,
    skipping: bool,
    calls: HashMap<String, Option<String>>,
    pages: IndexMap<String, ClaudeArtifact>,
}

/// Incremental cache of published artifacts across up to `MAX_FILES` transcript files.
#[derive(Debug, Default)]
pub struct ClaudeArtifactsStore {
    reads: IndexMap<String, ReadState>,
}

impl ClaudeArtifactsStore {
    #[must_use]
    pub fn new() -> Self {
        Self {
            reads: IndexMap::new(),
        }
    }

    /// Read all published artifacts from `path`, newest first, incrementally scanning only appends.
    pub fn claude_artifacts(&mut self, path: &Path) -> Vec<ClaudeArtifact> {
        let Some(stat) = plain(path, None) else {
            return Vec::new();
        };
        let key = path.to_string_lossy().into_owned();
        let existing = self.reads.shift_remove(&key);
        let mut state = match existing {
            Some(r) if r.id == stat.id && r.offset <= stat.size => r,
            _ => ReadState {
                id: stat.id.clone(),
                offset: 0,
                skipping: false,
                calls: HashMap::new(),
                pages: IndexMap::new(),
            },
        };

        while state.offset < stat.size {
            let skipping = state.skipping;
            let done = read_lines(
                path,
                state.offset,
                stat.size,
                &stat.exact,
                LINE_BUDGET,
                |line, _| artifact_line(&mut state, line),
                skipping,
            );
            if done.failed || done.offset == state.offset {
                break;
            }
            state.offset = done.offset;
            state.skipping = done.skipping;
            if !done.more {
                break;
            }
        }

        let result: Vec<ClaudeArtifact> = state.pages.values().rev().cloned().collect();
        remember(&mut self.reads, key, state, MAX_FILES);
        result
    }

    /// Clear all cached transcript read states.
    pub fn forget_artifacts(&mut self) {
        self.reads.clear();
    }

    /// Number of tracked transcript files in the cache.
    #[must_use]
    pub fn cached_files(&self) -> usize {
        self.reads.len()
    }
}

fn artifact_line(state: &mut ReadState, line: &str) {
    if !(line.contains("\"name\":\"Artifact\"")
        || (!state.calls.is_empty() && line.contains("\"tool_result\"")))
    {
        return;
    }
    let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let Some(content) = entry
        .get("message")
        .and_then(Value::as_object)
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return;
    };

    for value in content {
        let Some(block) = value.as_object() else {
            continue;
        };
        if block.get("type").and_then(Value::as_str) == Some("tool_use")
            && block.get("name").and_then(Value::as_str) == Some("Artifact")
            && let Some(id) = block.get("id").and_then(Value::as_str)
        {
            let input = block.get("input").and_then(Value::as_object);
            let file = input
                .and_then(|inp| inp.get("file_path"))
                .and_then(Value::as_str)
                .and_then(|fp| {
                    let base = posix_basename(fp);
                    let trimmed = js_trim(base);
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(slice_utf16(trimmed, 300).to_owned())
                    }
                });
            let action = input
                .and_then(|inp| inp.get("action"))
                .and_then(Value::as_str)
                .unwrap_or("publish");
            let is_asset = input
                .and_then(|inp| inp.get("asset"))
                .and_then(Value::as_bool)
                == Some(true);
            if action == "publish" && !is_asset {
                state.calls.insert(id.to_owned(), file);
            }
            continue;
        }
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }
        let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(file) = state.calls.remove(tool_use_id) else {
            continue;
        };
        if block.get("is_error").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let answer = entry.get("toolUseResult").and_then(Value::as_object);
        let url_from_answer = answer
            .and_then(|a| a.get("url"))
            .and_then(Value::as_str)
            .and_then(|u| page_re().find(u).map(|m| m.as_str().to_owned()));
        let url = match url_from_answer {
            Some(u) => u,
            None => {
                let text = said(block.get("content"));
                match page_re().find(&text) {
                    Some(m) => m.as_str().to_owned(),
                    None => continue,
                }
            }
        };
        let at = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_timestamp_ms)
            .map(format_iso_timestamp);
        let title = words(answer.and_then(|a| a.get("title")))
            .or_else(|| state.pages.get(&url).and_then(|p| p.title.clone()))
            .or(file);
        remember(
            &mut state.pages,
            url.clone(),
            ClaudeArtifact { url, title, at },
            MAX_ARTIFACTS,
        );
    }
    if state.calls.len() > MAX_ARTIFACTS {
        state.calls.clear();
    }
}
