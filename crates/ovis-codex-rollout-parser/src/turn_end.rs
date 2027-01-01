//! Turn-end and turn-in-flight detection for Codex rollouts.

use std::fs::OpenOptions;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{CodexRolloutError, Result};

/// Default tail window read by [`codex_last_turn_end`] (256 KiB).
pub const DEFAULT_TURN_END_TAIL_BYTES: u64 = 256 * 1024;

/// How a rollout's last turn stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexTurnEnd {
    /// Codex recorded an error on `task_complete`.
    Failed,
    /// The last turn completed or aborted without an error payload.
    Answered,
    /// A `task_started` was recorded after the last completion/abort.
    Running,
}

/// Determines how a rollout's last turn stands from raw JSONL text.
///
/// Mirrors `codexTurnEnd` in `ovis/server/codex.ts`.
#[must_use]
pub fn codex_turn_end(rollout: &str) -> Option<CodexTurnEnd> {
    let mut end: Option<CodexTurnEnd> = None;
    let mut active: Option<String> = None;

    for line in rollout.split('\n') {
        if !line.contains("\"task_started\"")
            && !line.contains("\"task_complete\"")
            && !line.contains("\"turn_complete\"")
            && !line.contains("\"turn_aborted\"")
        {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("event_msg") {
            continue;
        }
        let Some(payload) = obj.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let Some(event_type) = payload.get("type").and_then(Value::as_str) else {
            continue;
        };
        let turn = payload
            .get("turn_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if event_type == "task_started" {
            active = turn;
            end = Some(CodexTurnEnd::Running);
            continue;
        }
        if event_type != "task_complete"
            && event_type != "turn_complete"
            && event_type != "turn_aborted"
        {
            continue;
        }
        let root = payload
            .get("root_turn_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let ignored = if let Some(ref active_id) = active {
            turn.as_deref()
                .is_some_and(|turn_id| turn_id != active_id.as_str())
        } else {
            turn.as_deref()
                .zip(root)
                .is_some_and(|(turn_id, root_id)| turn_id != root_id)
        };
        if ignored {
            continue;
        }

        let has_error = event_type == "task_complete"
            && payload
                .get("error")
                .and_then(Value::as_object)
                .and_then(|err| err.get("message"))
                .and_then(Value::as_str)
                .is_some_and(|msg| !msg.is_empty());

        end = Some(if has_error {
            CodexTurnEnd::Failed
        } else {
            CodexTurnEnd::Answered
        });
    }

    end
}

/// Reads the trailing `tail_bytes` (default 256 KiB) of a rollout file and reports its turn-end status.
///
/// Mirrors `codexLastTurnEnd` in `ovis/server/codex.ts`.
pub fn codex_last_turn_end(path: &Path, tail_bytes: Option<u64>) -> Result<Option<CodexTurnEnd>> {
    let tail = tail_bytes.unwrap_or(DEFAULT_TURN_END_TAIL_BYTES);
    let file = open_nonblock(path)?;
    let meta = file.metadata().map_err(|source| CodexRolloutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.is_file() {
        return Err(CodexRolloutError::NonRegularFile {
            path: path.to_path_buf(),
        });
    }
    let size = meta.len();
    let start = size.saturating_sub(tail);
    let to_read = usize::try_from(size.saturating_sub(start)).unwrap_or(usize::MAX);
    let bytes = read_at_exact_or_eof(&file, path, start, to_read)?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(codex_turn_end(&text))
}

/// Extracts the last `task_complete.last_agent_message` recorded in a rollout.
///
/// Mirrors `lastFinishedAnswer` in `ovis/server/codex.ts`.
#[must_use]
pub fn last_finished_answer(rollout: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in rollout.split('\n') {
        if !line.contains("\"task_complete\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) == Some("task_complete") {
            last = payload
                .get("last_agent_message")
                .and_then(Value::as_str)
                .map(ToString::to_string);
        }
    }
    last
}

const TURN_RECORDS: &[&str] = &[
    "\"task_started\"",
    "\"turn_started\"",
    "\"task_complete\"",
    "\"turn_complete\"",
    "\"turn_aborted\"",
    "\"user_message\"",
    "\"agent_message\"",
    "\"item_completed\"",
    "\"assistant\"",
];

/// Returns whether a rollout slice ends inside an open turn (`Some(true)`), after a completed/aborted
/// turn (`Some(false)`), or has no turn markers (`None`).
///
/// Mirrors `turnUnderWay` in `ovis/server/codex.ts`.
#[must_use]
pub fn turn_under_way(rollout: &str) -> Option<bool> {
    let mut open: Option<bool> = None;
    for line in rollout.split('\n') {
        if !TURN_RECORDS.iter().any(|marker| line.contains(marker)) {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let entry_type = obj.get("type").and_then(Value::as_str);
        let payload = obj.get("payload").and_then(Value::as_object);
        let payload_type = payload.and_then(|p| p.get("type")).and_then(Value::as_str);

        if entry_type == Some("event_msg")
            && matches!(
                payload_type,
                Some("task_complete" | "turn_complete" | "turn_aborted")
            )
        {
            open = Some(false);
        } else if (entry_type == Some("event_msg")
            && (matches!(
                payload_type,
                Some("task_started" | "turn_started" | "user_message" | "agent_message")
            ) || (payload_type == Some("item_completed")
                && payload
                    .and_then(|p| p.get("item"))
                    .and_then(Value::as_object)
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str)
                    == Some("UserMessage"))))
            || (entry_type == Some("response_item")
                && payload_type == Some("message")
                && payload.and_then(|p| p.get("role")).and_then(Value::as_str) == Some("assistant")
                && payload
                    .and_then(|p| p.get("channel"))
                    .and_then(Value::as_str)
                    != Some("analysis"))
        {
            open = Some(true);
        }
    }
    open
}

#[cfg(unix)]
pub(crate) fn open_nonblock(path: &Path) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(not(unix))]
pub(crate) fn open_nonblock(path: &Path) -> Result<std::fs::File> {
    OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })
}

#[cfg(unix)]
pub(crate) fn read_at_exact_or_eof(
    file: &std::fs::File,
    path: &Path,
    start: u64,
    len: usize,
) -> Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; len];
    let mut total = 0usize;
    while total < len {
        let n = file
            .read_at(&mut buf[total..], start + total as u64)
            .map_err(|source| CodexRolloutError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}

#[cfg(not(unix))]
pub(crate) fn read_at_exact_or_eof(
    file: &std::fs::File,
    path: &Path,
    start: u64,
    len: usize,
) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone().map_err(|source| CodexRolloutError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    cloned
        .seek(SeekFrom::Start(start))
        .map_err(|source| CodexRolloutError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut buf = vec![0u8; len];
    let mut total = 0usize;
    while total < len {
        let n = cloned
            .read(&mut buf[total..])
            .map_err(|source| CodexRolloutError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if n == 0 {
            break;
        }
        total += n;
    }
    buf.truncate(total);
    Ok(buf)
}
