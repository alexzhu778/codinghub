//! Agent version extraction from session stores (1:1 port of `server/agent-version.ts`).
//!
//! Reads versions strictly from transcript/store files or injectable stores without spawning
//! any agent binary.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ovis_herdr_env::env_traits::{CommandRequest, CommandRunner};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::LaunchProcessError;

/// At most this much of a transcript is read: its start for Codex, its end for Claude.
pub const VERSION_WINDOW_BYTES: usize = 64 * 1024;

/// Injectable random-access byte reader for transcript files.
pub trait ByteReader {
    /// Returns the file size in bytes.
    fn size(&self, path: &Path) -> Result<u64, LaunchProcessError>;

    /// Reads up to `length` bytes starting at byte offset `position`.
    fn read(
        &self,
        path: &Path,
        position: u64,
        length: usize,
    ) -> Result<Vec<u8>, LaunchProcessError>;
}

/// Default local-filesystem [`ByteReader`].
#[derive(Debug, Default, Clone, Copy)]
pub struct FileByteReader;

impl ByteReader for FileByteReader {
    fn size(&self, path: &Path) -> Result<u64, LaunchProcessError> {
        let meta = std::fs::metadata(path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
        Ok(meta.len())
    }

    fn read(
        &self,
        path: &Path,
        position: u64,
        length: usize,
    ) -> Result<Vec<u8>, LaunchProcessError> {
        let mut file = File::open(path)
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
        file.seek(SeekFrom::Start(position))
            .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
        let mut buf = vec![0u8; length];
        let mut total = 0usize;
        while total < length {
            let n = file
                .read(&mut buf[total..])
                .map_err(|e| LaunchProcessError::io(Some(path.display().to_string()), e))?;
            if n == 0 {
                break;
            }
            total += n;
        }
        buf.truncate(total);
        Ok(buf)
    }
}

/// Injectable OpenCode session version store (avoids direct SQLite/host process coupling).
pub trait OpenCodeVersionStore {
    /// Looks up the stored version string for `session_id` in the OpenCode store at `path`.
    fn session_version(
        &self,
        path: &Path,
        session_id: &str,
    ) -> Result<Option<String>, LaunchProcessError>;
}

/// A [`CommandRunner`]-backed OpenCode version reader that queries via an injected command runner
/// (never spawns a real process unless the caller injects one).
pub struct CommandOpenCodeVersionStore<'a> {
    runner: &'a dyn CommandRunner,
    program: String,
}

impl<'a> CommandOpenCodeVersionStore<'a> {
    /// Creates a new [`CommandOpenCodeVersionStore`] using `program` and `runner`.
    #[must_use]
    pub fn new(runner: &'a dyn CommandRunner, program: impl Into<String>) -> Self {
        Self {
            runner,
            program: program.into(),
        }
    }
}

impl OpenCodeVersionStore for CommandOpenCodeVersionStore<'_> {
    fn session_version(
        &self,
        path: &Path,
        session_id: &str,
    ) -> Result<Option<String>, LaunchProcessError> {
        let req = CommandRequest::new(
            self.program.clone(),
            vec![path.to_string_lossy().into_owned(), session_id.to_string()],
        );
        let out = self.runner.run(&req)?;
        if out.code != Some(0) || out.timed_out {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let trimmed = js_blank::js_trim(&text);
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_string()))
        }
    }
}

/// Source descriptor for [`store_agent_version`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSource {
    pub path: PathBuf,
    #[serde(default, rename = "sessionId")]
    pub session_id: Option<String>,
}

fn version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"^\d+\.\d+").expect("static version regex")
    })
}

fn truncated_cli_version_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r#""cli_version":"([^"\\]*)""#).expect("static cli_version regex")
    })
}

fn parse_json_object(line: &str) -> Option<serde_json::Map<String, Value>> {
    match serde_json::from_str::<Value>(line).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn version_of_str(value: &str) -> Option<String> {
    if version_re().is_match(value) {
        Some(value.to_string())
    } else {
        None
    }
}

fn version_of_value(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).and_then(version_of_str)
}

/// A `session_meta` line longer than the window cannot be JSON-parsed, but Codex writes
/// `cli_version` before its embedded instructions: read it from the record's head.
fn truncated_codex_version(text: &str) -> Option<String> {
    let payload_idx = text.find(r#""payload":{"#)?;
    if !text[..payload_idx].contains(r#""type":"session_meta""#) {
        return None;
    }
    let caps = truncated_cli_version_re().captures(&text[payload_idx..])?;
    let val = caps.get(1)?.as_str();
    version_of_str(val)
}

/// Codex: `payload.cli_version` of the `session_meta` record, the rollout's first line.
fn codex_version(
    path: &Path,
    reader: &dyn ByteReader,
) -> Result<Option<String>, LaunchProcessError> {
    let size = reader.size(path)?;
    let to_read = usize::try_from(size)
        .unwrap_or(VERSION_WINDOW_BYTES)
        .min(VERSION_WINDOW_BYTES);
    let bytes = reader.read(path, 0, to_read)?;
    let text = String::from_utf8_lossy(&bytes);
    let end = text.find('\n');
    if end.is_none() && bytes.len() == VERSION_WINDOW_BYTES {
        return Ok(truncated_codex_version(&text));
    }
    let first_line = match end {
        Some(idx) => &text[..idx],
        None => &text,
    };
    let Some(record) = parse_json_object(first_line) else {
        return Ok(None);
    };
    if record.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Ok(None);
    }
    let payload = record.get("payload").and_then(Value::as_object);
    Ok(payload.and_then(|p| version_of_value(p.get("cli_version"))))
}

/// Claude: the `version` of the last record that carries one, within the transcript's last 64 KiB.
fn claude_version(
    path: &Path,
    reader: &dyn ByteReader,
) -> Result<Option<String>, LaunchProcessError> {
    let size = reader.size(path)?;
    let window = VERSION_WINDOW_BYTES as u64;
    let start = size.saturating_sub(window);
    let length = usize::try_from(size.saturating_sub(start)).unwrap_or(VERSION_WINDOW_BYTES);
    let bytes = reader.read(path, start, length)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    for line in lines.into_iter().rev() {
        if let Some(obj) = parse_json_object(line)
            && let Some(version) = version_of_value(obj.get("version"))
        {
            return Ok(Some(version));
        }
    }
    Ok(None)
}

/// Strictly reads the stored agent version, propagating I/O or store errors as [`LaunchProcessError`].
pub fn store_agent_version_checked(
    agent: Option<&str>,
    source: Option<&VersionSource>,
    reader: &dyn ByteReader,
    opencode: Option<&dyn OpenCodeVersionStore>,
) -> Result<Option<String>, LaunchProcessError> {
    let Some(src) = source else {
        return Ok(None);
    };
    match agent {
        Some("claude") => claude_version(&src.path, reader),
        Some("codex") => codex_version(&src.path, reader),
        Some("opencode") => {
            let Some(session_id) = src.session_id.as_deref().filter(|s| !s.is_empty()) else {
                return Ok(None);
            };
            let Some(store) = opencode else {
                return Ok(None);
            };
            let raw = store.session_version(&src.path, session_id)?;
            Ok(raw.as_deref().and_then(version_of_str))
        }
        _ => Ok(None),
    }
}

/// Compatibility wrapper matching Ovis `storeAgentVersion`: returns `None` when the store is
/// unreadable or the agent carries no version record.
#[must_use]
pub fn store_agent_version(
    agent: Option<&str>,
    source: Option<&VersionSource>,
    reader: &dyn ByteReader,
    opencode: Option<&dyn OpenCodeVersionStore>,
) -> Option<String> {
    store_agent_version_checked(agent, source, reader, opencode)
        .ok()
        .flatten()
}
