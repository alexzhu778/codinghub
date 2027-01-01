//! Per-engine activity evidence inspectors (Layer 4) + subcli & watch self-report.
//!
//! Incorporates all Stage 184 busy/idle fixes:
//! 1. New turn start detection (`C1345` P1-1): real user prompt / `<bash-input>` / `/compact`
//!    newer than `end_turn`/`turn_duration` => `main_turn_busy = true`. Non-user messages
//!    (`tool_result`, `<task-notification>`, system) NEVER clear `end_turn`.
//! 2. `! <cmd>` (`<bash-input>` / `<bash-stdout>`, `C1345` P2-1): unclosed `<bash-input>`
//!    => `main_turn_busy = true`; matching `<bash-stdout>` immediately recovers to idle/bg-only.
//! 3. Zero terminal screen reading (`C1345` P1-2): missing/corrupt transcript NEVER yields
//!    `positive_idle_evidence = true`.
//! 4. Strict `watch_idle = (idle === true)` (B1 fix).

use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

pub const TRANSCRIPT_TAIL_BYTES: usize = 128 * 1024;
pub const SUBAGENT_TAIL_BYTES: usize = 64 * 1024;
pub const STREAMING_WRITE_WINDOW_MS: i64 = 3_000;
pub const WATCH_HEARTBEAT_STALE_MS: i64 = 30_000;
pub const CLAUDE_SUBAGENT_STALE_IDLE_MS: i64 = 10 * 60 * 1000;
pub const CLAUDE_EMPTY_SUBAGENT_STALE_MS: i64 = 30_000;

#[derive(Debug, Clone, Default)]
pub struct EngineInspection {
    pub main_turn_busy: bool,
    pub running_native_subagents: u32,
    pub running_bg_commands_from_engine: u32,
    pub has_transcript_bg_commands: bool,
    pub watch_denoise_candidate: bool,
    pub positive_idle_evidence: bool,
    pub main_turn_idle_confirmed: bool,
    pub transcript_present: bool,
    pub transcript_quiet_ms: Option<i64>,
    pub transcript_size: Option<u64>,
    pub transcript_mtime_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchSelfReport {
    pub watch_armed: bool,
    /// Strictly `true` ONLY when `state.json` / `idle.json` explicitly has `"idle": true` (B1 fix).
    pub watch_idle_exact: bool,
    pub watch_self_idle: Option<bool>,
    pub ext_busy: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct CachedSubcliMeta {
    pub mtime_ns: i128,
    pub size: u64,
    pub running: bool,
    pub owners: Vec<String>,
    pub has_parent_name: bool,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct RunningSubcliJob {
    pub owners: Vec<String>,
    pub has_parent_name: bool,
    pub pid: Option<u32>,
}

pub fn file_fingerprint(path: &Path) -> Option<(u64, i128)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    Some((size, mtime_ns))
}

pub fn safe_seat_key(value: &str) -> String {
    let mut out = String::new();
    let mut last_us = false;
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' || ch == '-' {
            out.push(ch);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    let out = out.trim_start_matches('.').replace("..", "_");
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

/// Read the last `max_bytes` of a file, returning `(text, file_size, mtime_ms)`.
pub fn read_tail_text(path: &Path, max_bytes: usize) -> Option<(String, u64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let mut file = File::open(path).ok()?;
    let start = size.saturating_sub(max_bytes as u64);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut buf = Vec::with_capacity((size - start) as usize);
    file.read_to_end(&mut buf).ok()?;

    // If we started mid-file, drop the first partial line
    let slice = if start > 0 {
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            &buf[pos + 1..]
        } else {
            &buf[..]
        }
    } else {
        &buf[..]
    };

    let text = String::from_utf8_lossy(slice).into_owned();
    Some((text, size, mtime_ms))
}

fn parse_jsonl_objects(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed)
            && val.is_object()
        {
            out.push(val);
        }
    }
    out
}

/// Discover transcript path on disk for `(engine, native_id)` across `account_dirs` (multi-account
/// `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `agent_panel.account_home` / `codinghub.agy_home` / roster
/// `seatEnvs`) and fallback `home_dir`.
pub fn find_transcript_path(
    engine: &str,
    native_id: &str,
    home_dir: &Path,
    account_dirs: &[PathBuf],
) -> Option<PathBuf> {
    let nid = native_id.trim();
    if nid.is_empty() || matches!(nid, "—" | "-" | "?") {
        return None;
    }

    let mut search_roots: Vec<&Path> = Vec::with_capacity(account_dirs.len() + 1);
    for dir in account_dirs {
        if !search_roots.contains(&dir.as_path()) {
            search_roots.push(dir.as_path());
        }
    }
    if !search_roots.contains(&home_dir) {
        search_roots.push(home_dir);
    }

    match engine {
        "claude" => {
            let filename = format!("{nid}.jsonl");
            for root in search_roots {
                for base in [
                    root.join("projects"),
                    root.join(".claude").join("projects"),
                ] {
                    if let Ok(entries) = std::fs::read_dir(&base) {
                        for entry in entries.flatten() {
                            let cand = entry.path().join(&filename);
                            if cand.is_file() {
                                return Some(cand);
                            }
                        }
                    }
                }
            }
            None
        }
        "codex" => {
            for root in search_roots {
                for sessions_root in [
                    root.join("sessions"),
                    root.join(".codex").join("sessions"),
                ] {
                    if let Some(found) =
                        find_file_containing_recursive(&sessions_root, nid, ".jsonl", 4)
                    {
                        return Some(found);
                    }
                }
            }
            None
        }
        "agy" => {
            for root in search_roots {
                // Real path: `.gemini/antigravity-cli/brain/<nid>/.system_generated/logs/transcript_full.jsonl`
                // Legacy fallback: `.gemini/antigravity/brain/...`
                for subdir in ["antigravity-cli", "antigravity"] {
                    let p = root
                        .join(".gemini")
                        .join(subdir)
                        .join("brain")
                        .join(nid)
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript_full.jsonl");
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
            None
        }
        "omp" => {
            for root in search_roots {
                let mut bases = vec![
                    root.join(".omp").join("agent").join("sessions"),
                    root.join("sessions"),
                ];
                if let Ok(entries) = std::fs::read_dir(root.join(".omp").join("profiles")) {
                    for entry in entries.flatten() {
                        bases.push(entry.path().join("agent").join("sessions"));
                    }
                }
                for base in bases {
                    if let Some(found) =
                        find_file_containing_recursive(&base, nid, ".jsonl", 4)
                    {
                        return Some(found);
                    }
                }
            }
            None
        }
        "pi" => {
            for root in search_roots {
                for base in [
                    root.join(".pi").join("agent").join("sessions"),
                    root.join("sessions"),
                ] {
                    if let Some(found) =
                        find_file_containing_recursive(&base, nid, ".jsonl", 4)
                    {
                        return Some(found);
                    }
                }
            }
            None
        }
        "opencode" => {
            for root in search_roots {
                for cand in [
                    root.join(".local").join("share").join("opencode").join("opencode.db"),
                    root.join("opencode").join("opencode.db"),
                    root.join("opencode.db"),
                ] {
                    if cand.is_file() {
                        return Some(cand);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn find_file_containing_recursive(
    dir: &Path,
    needle: &str,
    suffix: &str,
    max_depth: usize,
) -> Option<PathBuf> {
    if max_depth == 0 || !dir.is_dir() {
        return None;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.ends_with(suffix)
                && name.contains(needle)
            {
                return Some(path);
            }
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }
    for sd in subdirs {
        if let Some(found) = find_file_containing_recursive(&sd, needle, suffix, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Claude inspector
// ---------------------------------------------------------------------------

fn extract_claude_notification_strings(rec: &Value) -> Vec<String> {
    let mut blocks = Vec::new();
    let rec_type = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if rec_type == "queue-operation"
        && let Some(c) = rec.get("content").and_then(|v| v.as_str())
    {
        blocks.push(c.to_string());
    }
    if rec_type == "user"
        && let Some(content) = rec.get("message").and_then(|m| m.get("content"))
    {
        if let Some(s) = content.as_str() {
            blocks.push(s.to_string());
        } else if let Some(arr) = content.as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    blocks.push(s.to_string());
                } else if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    blocks.push(t.to_string());
                } else if let Some(c) = item.get("content").and_then(|v| v.as_str()) {
                    blocks.push(c.to_string());
                }
            }
        }
    }
    if rec_type == "attachment"
        && let Some(att) = rec.get("attachment")
        && att.get("commandMode").and_then(|v| v.as_str()) == Some("task-notification")
        && let Some(p) = att.get("prompt").and_then(|v| v.as_str())
    {
        blocks.push(p.to_string());
    }
    blocks
}

fn extract_xml_tag(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)?;
    let val = body[start..start + end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn parse_task_notifications(block: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(start) = rest.find("<task-notification>") {
        let after = &rest[start + "<task-notification>".len()..];
        let Some(end) = after.find("</task-notification>") else {
            break;
        };
        let body = &after[..end];
        if let Some(task_id) = extract_xml_tag(body, "task-id") {
            let tool_use_id = extract_xml_tag(body, "tool-use-id");
            out.push((task_id, tool_use_id));
        }
        rest = &after[end + "</task-notification>".len()..];
    }
    out
}

fn extract_user_text(rec: &Value) -> String {
    let Some(content) = rec.get("message").and_then(|m| m.get("content")) else {
        return String::new();
    };
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                parts.push(s);
            } else if item.get("type").and_then(|v| v.as_str()) == Some("text")
                && let Some(t) = item.get("text").and_then(|v| v.as_str())
            {
                parts.push(t);
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn is_tool_result_only_user_record(rec: &Value) -> bool {
    if let Some(arr) = rec
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    {
        return !arr.is_empty()
            && arr
                .iter()
                .all(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"));
    }
    false
}

/// Inspect a Claude JSONL transcript + `<dir>/<sessionId>/subagents/agent-*.jsonl`.
pub fn inspect_claude(
    transcript_path: &Path,
    native_id: Option<&str>,
    now_ms: i64,
    prev_bytes: Option<u64>,
    has_active_subtree_procs: bool,
) -> EngineInspection {
    let Some((text, size, mtime_ms)) = read_tail_text(transcript_path, TRANSCRIPT_TAIL_BYTES)
    else {
        return EngineInspection::default();
    };

    let records = parse_jsonl_objects(&text);
    // Corrupt/empty transcript: NEVER report positive idle evidence (`C1345` P1-2)
    if records.is_empty() {
        return EngineInspection {
            transcript_present: true,
            transcript_size: Some(size),
            transcript_mtime_ms: Some(mtime_ms),
            transcript_quiet_ms: Some((now_ms - mtime_ms).max(0)),
            ..Default::default()
        };
    }

    let delta_bytes = prev_bytes.map(|p| size.saturating_sub(p)).unwrap_or(0);
    let quiet_ms = (now_ms - mtime_ms).max(0);
    let streaming_active = delta_bytes > 0 || quiet_ms < STREAMING_WRITE_WINDOW_MS;

    let mut last_assistant_stop_reason: Option<String> = None;
    let mut open_tool_use_ids: HashMap<String, String> = HashMap::new();
    let mut bg_bash_ids: HashSet<String> = HashSet::new();
    let mut wakeup_ids: HashSet<String> = HashSet::new();
    let mut completed_task_ids: HashSet<String> = HashSet::new();
    let mut completed_tool_use_ids: HashSet<String> = HashSet::new();
    let mut async_agent_ids: HashSet<String> = HashSet::new();

    // New-turn & `! <cmd>` tracking (`C1345` P1-1 & P2-1, `C1382` P1-1 & P1-4)
    let mut last_turn_end_idx: Option<usize> = None;
    let mut last_real_user_idx: Option<usize> = None;
    let mut last_activity_idx: Option<usize> = None;
    let mut compact_pending = false;
    let mut bash_input_open = false;

    for (idx, rec) in records.iter().enumerate() {
        for blk in extract_claude_notification_strings(rec) {
            for (tid, tuid) in parse_task_notifications(&blk) {
                completed_task_ids.insert(tid);
                if let Some(u) = tuid {
                    completed_tool_use_ids.insert(u);
                }
            }
        }

        let rec_type = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if rec_type == "system" {
            let subtype = rec.get("subtype").and_then(|v| v.as_str()).unwrap_or("");
            if subtype == "turn_duration" {
                last_turn_end_idx = Some(idx);
                compact_pending = false;
            } else if subtype == "local_command" {
                let content = rec.get("content").and_then(|v| v.as_str()).unwrap_or("");
                if content.contains("<local-command-stderr>")
                    || content.contains("<local-command-stdout>")
                {
                    bash_input_open = false;
                    if compact_pending {
                        compact_pending = false;
                        last_turn_end_idx = Some(idx);
                    }
                }
            } else if subtype == "scheduled_task_fire"
                && let Some(id) = wakeup_ids.iter().next().cloned()
            {
                bg_bash_ids.remove(&id);
                wakeup_ids.remove(&id);
            }
            continue;
        }

        if rec_type == "assistant" {
            let stop_opt = rec
                .get("message")
                .and_then(|m| m.get("stop_reason"))
                .or_else(|| rec.get("stop_reason"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            if let Some(stop) = stop_opt {
                last_assistant_stop_reason = Some(stop.to_string());
                if stop == "end_turn" {
                    last_turn_end_idx = Some(idx);
                    compact_pending = false;
                } else {
                    last_activity_idx = Some(idx);
                }
            } else {
                // Streaming/partial assistant record (`stop_reason: null` or absent) counts as main-turn activity (`C1382` P1-1).
                last_assistant_stop_reason = None;
                last_activity_idx = Some(idx);
            }
            if let Some(arr) = rec
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in arr {
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_use")
                        && let Some(id) = block.get("id").and_then(|v| v.as_str())
                    {
                        let name = block
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        open_tool_use_ids.insert(id.to_string(), name.clone());
                        if (name == "Task" || name == "Agent")
                            && block
                                .get("input")
                                .and_then(|i| i.get("run_in_background"))
                                .and_then(|v| v.as_bool())
                                == Some(true)
                        {
                            async_agent_ids.insert(id.to_string());
                        }
                    }
                }
            }
            continue;
        }

        if rec_type == "user" {
            let mut tool_result_use_ids = Vec::new();
            if let Some(arr) = rec
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in arr {
                    if block.get("type").and_then(|v| v.as_str()) == Some("tool_result")
                        && let Some(tid) = block.get("tool_use_id").and_then(|v| v.as_str())
                    {
                        open_tool_use_ids.remove(tid);
                        tool_result_use_ids.push(tid.to_string());
                    }
                }
            }

            if let Some(tur) = rec.get("toolUseResult").and_then(|v| v.as_object()) {
                if let Some(bg_id) = tur
                    .get("backgroundTaskId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    bg_bash_ids.insert(bg_id.to_string());
                }
                let task_id = tur
                    .get("taskId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty());
                let task_type = tur.get("taskType").and_then(|v| v.as_str()).unwrap_or("");
                let is_workflow = task_type == "local_workflow"
                    && tur.get("status").and_then(|v| v.as_str()) == Some("async_launched");
                let is_monitor = tur
                    .get("timeoutMs")
                    .and_then(|v| v.as_f64())
                    .map(|n| n.is_finite())
                    .unwrap_or(false);
                if let Some(tid) = task_id
                    && (is_workflow || is_monitor)
                {
                    bg_bash_ids.insert(tid.to_string());
                }
                if tur
                    .get("scheduledFor")
                    .and_then(|v| v.as_f64())
                    .map(|n| n.is_finite() && n > 0.0)
                    .unwrap_or(false)
                {
                    if let Some(old_w) = wakeup_ids.iter().next().cloned() {
                        bg_bash_ids.remove(&old_w);
                        wakeup_ids.remove(&old_w);
                    }
                    for tid in &tool_result_use_ids {
                        bg_bash_ids.insert(tid.clone());
                        wakeup_ids.insert(tid.clone());
                    }
                }
                if tur
                    .get("task_type")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    if let Some(stop_id) = tur.get("task_id").and_then(|v| v.as_str()) {
                        bg_bash_ids.remove(stop_id.trim());
                    }
                } else if let Some(shell_id) = tur.get("shell_id").and_then(|v| v.as_str()) {
                    bg_bash_ids.remove(shell_id.trim());
                }
                if tur.get("isAsync").and_then(|v| v.as_bool()) == Some(true)
                    && let Some(aid) = tur
                        .get("agentId")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                {
                    for tid in &tool_result_use_ids {
                        async_agent_ids.remove(tid);
                    }
                    async_agent_ids.insert(aid.to_string());
                }
            }

            // Check `<bash-input>` / `<bash-stdout>`, Esc interrupt, local commands, `/compact`, and real user prompt
            let is_meta = rec.get("isMeta").and_then(|v| v.as_bool()).unwrap_or(false);
            let is_compact_summary = rec
                .get("isCompactSummary")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if is_compact_summary {
                // Compaction finished -> recover to idle (`C1358` #4).
                bash_input_open = false;
                open_tool_use_ids.clear();
                compact_pending = false;
                last_turn_end_idx = Some(idx);
            } else if is_tool_result_only_user_record(rec) || !tool_result_use_ids.is_empty() {
                // Tool result counts as main-turn activity (`C1382` P1-1).
                last_activity_idx = Some(idx);
            } else {
                let utext = extract_user_text(rec);
                let trimmed = utext.trim();
                let is_esc_interrupt = trimmed.starts_with("[Request interrupted by user");
                let cmd_name = extract_xml_tag(trimmed, "command-name");
                let is_compact_cmd = cmd_name
                    .as_deref()
                    .map(|c| c.eq_ignore_ascii_case("/compact"))
                    .unwrap_or(false);
                let is_other_local_cmd = cmd_name.is_some() && !is_compact_cmd;

                if is_esc_interrupt {
                    // User pressed Esc to interrupt turn/tool -> session returns to idle (`C1358` #4).
                    bash_input_open = false;
                    open_tool_use_ids.clear();
                    compact_pending = false;
                    last_turn_end_idx = Some(idx);
                } else if trimmed.contains("<local-command-stdout>")
                    || trimmed.contains("<local-command-stderr>")
                {
                    bash_input_open = false;
                    if compact_pending {
                        compact_pending = false;
                        last_turn_end_idx = Some(idx);
                    }
                } else if trimmed.contains("<bash-stdout>") || trimmed.contains("<bash-stderr>") {
                    bash_input_open = false;
                } else if trimmed.contains("<bash-input>") {
                    bash_input_open = true;
                    last_activity_idx = Some(idx);
                } else if is_compact_cmd {
                    // Manual `/compact` in progress -> busy until `isCompactSummary: true`, local-command error, or turn end.
                    last_real_user_idx = Some(idx);
                    last_activity_idx = Some(idx);
                    compact_pending = true;
                } else if !is_meta
                    && !is_other_local_cmd
                    && !trimmed.is_empty()
                    && !trimmed.contains("<local-command-caveat>")
                {
                    // `[邮局]`, `<task-notification>`, and real human prompts all count as main-turn activity
                    // for `main_turn_idle_confirmed` (`C1382` P1-1); only real human prompts advance `last_real_user_idx`.
                    last_activity_idx = Some(idx);
                    if !trimmed.starts_with("[邮局]") && !trimmed.contains("<task-notification>") {
                        last_real_user_idx = Some(idx);
                    }
                }
            }
        }
    }

    for done_id in &completed_task_ids {
        bg_bash_ids.remove(done_id);
        wakeup_ids.remove(done_id);
        async_agent_ids.remove(done_id);
    }
    for done_tid in &completed_tool_use_ids {
        open_tool_use_ids.remove(done_tid);
        async_agent_ids.remove(done_tid);
    }

    // New turn started by real user input after previous turn_end (`C1345` P1-1)
    let new_turn_after_end = match (last_real_user_idx, last_turn_end_idx) {
        (Some(u), Some(e)) => u > e,
        (Some(_), None) => true,
        _ => false,
    };

    let main_turn_busy =
        streaming_active || !open_tool_use_ids.is_empty() || bash_input_open || new_turn_after_end;
    let ended_after_activity = match (last_turn_end_idx, last_activity_idx) {
        (Some(end_i), Some(act_i)) => end_i > act_i,
        (Some(_), None) => true,
        _ => false,
    };
    let main_turn_idle_confirmed = !main_turn_busy && ended_after_activity;
    let _ = last_assistant_stop_reason;
    let can_expire_stale_subagent = main_turn_idle_confirmed && !has_active_subtree_procs;

    // Scan `<dir>/<sessionId>/subagents/agent-*.jsonl`
    let mut open_subagents: HashSet<String> = HashSet::new();
    let file_sid = transcript_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());
    if let (Some(base_dir), Some(sid)) = (
        transcript_path.parent(),
        file_sid.as_deref().or(native_id),
    ) {
        let sub_dir = base_dir.join(sid).join("subagents");
        if let Ok(entries) = std::fs::read_dir(&sub_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let Some(fname_str) = fname.to_str() else {
                    continue;
                };
                let Some(rest) = fname_str.strip_prefix("agent-") else {
                    continue;
                };
                let Some(agent_id) = rest.strip_suffix(".jsonl") else {
                    continue;
                };
                if agent_id.is_empty() || completed_task_ids.contains(agent_id) {
                    continue;
                }
                let meta_path = sub_dir.join(format!("agent-{agent_id}.meta.json"));
                if let Ok(meta_raw) = std::fs::read_to_string(&meta_path)
                    && let Ok(meta_val) = serde_json::from_str::<Value>(&meta_raw)
                    && let Some(tuid) = meta_val.get("toolUseId").and_then(|v| v.as_str())
                    && completed_tool_use_ids.contains(tuid)
                {
                    continue;
                }
                let Some((sub_text, _sub_size, sub_mtime)) =
                    read_tail_text(&entry.path(), SUBAGENT_TAIL_BYTES)
                else {
                    continue;
                };
                let sub_age_ms = (now_ms - sub_mtime).max(0);
                let sub_records = parse_jsonl_objects(&sub_text);
                if sub_records.is_empty() {
                    if can_expire_stale_subagent && sub_age_ms >= CLAUDE_EMPTY_SUBAGENT_STALE_MS {
                        continue;
                    }
                    open_subagents.insert(agent_id.to_string());
                    continue;
                }
                let last_rec = &sub_records[sub_records.len() - 1];
                let stop = last_rec
                    .get("message")
                    .and_then(|m| m.get("stop_reason"))
                    .or_else(|| last_rec.get("stop_reason"))
                    .and_then(|v| v.as_str());
                if last_rec.get("type").and_then(|v| v.as_str()) == Some("assistant")
                    && stop == Some("end_turn")
                {
                    continue;
                }
                if can_expire_stale_subagent && sub_age_ms >= CLAUDE_SUBAGENT_STALE_IDLE_MS {
                    continue;
                }
                open_subagents.insert(agent_id.to_string());
            }
        }
    }

    for tid in &async_agent_ids {
        if !completed_tool_use_ids.contains(tid) && !completed_task_ids.contains(tid) {
            open_subagents.insert(tid.clone());
        }
    }

    let running_native_subagents = open_subagents.len() as u32;
    let running_bg_commands_from_engine = bg_bash_ids.len() as u32;

    EngineInspection {
        main_turn_busy,
        running_native_subagents,
        running_bg_commands_from_engine,
        has_transcript_bg_commands: running_bg_commands_from_engine > 0,
        positive_idle_evidence: !main_turn_busy
            && running_native_subagents == 0
            && running_bg_commands_from_engine == 0,
        main_turn_idle_confirmed,
        watch_denoise_candidate: false,
        transcript_present: true,
        transcript_quiet_ms: Some(quiet_ms),
        transcript_size: Some(size),
        transcript_mtime_ms: Some(mtime_ms),
    }
}

// ---------------------------------------------------------------------------
// Codex inspector
// ---------------------------------------------------------------------------

fn is_write_stdin_invocation(name: &str, payload: &Value) -> bool {
    if name.eq_ignore_ascii_case("write_stdin") {
        return true;
    }
    if let Some(raw) = payload
        .get("input")
        .or_else(|| payload.get("arguments"))
        .and_then(|v| v.as_str())
        && raw.contains("write_stdin(")
    {
        return true;
    }
    false
}

fn codex_sessions_root(main_path: &Path) -> Option<PathBuf> {
    for anc in main_path.ancestors().skip(1).take(5) {
        if anc.file_name().and_then(|n| n.to_str()) == Some("sessions") {
            return Some(anc.to_path_buf());
        }
    }
    main_path.parent().map(Path::to_path_buf)
}

/// Maximum age before an unclosed codex child subagent rollout is treated as stale/dead
/// (reuses `CLAUDE_SUBAGENT_STALE_IDLE_MS`, 10 minutes — `inspectors.rs:27`, `C1602`).
const CODEX_SUBAGENT_STALE_MS: i64 = CLAUDE_SUBAGENT_STALE_IDLE_MS;
const CODEX_META_FIRST_LINE_CAP: usize = 128 * 1024;
const CODEX_SCAN_FILE_LIMIT: usize = 1024;

type CodexChildMetaEntry = (u64, u64, Option<(String, String)>);

fn codex_child_meta_cache() -> &'static std::sync::Mutex<HashMap<PathBuf, CodexChildMetaEntry>> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<PathBuf, CodexChildMetaEntry>>> =
        OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn read_first_jsonl_object(path: &Path) -> Option<Value> {
    use std::io::{BufRead as _, BufReader, Read as _};
    let f = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(f.take(CODEX_META_FIRST_LINE_CAP as u64));
    let mut line = String::new();
    let n = reader.read_line(&mut line).ok()?;
    if n == 0 {
        return None;
    }
    serde_json::from_str::<Value>(line.trim()).ok()
}

fn cached_codex_child_meta(path: &Path) -> Option<(String, String)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    if let Ok(g) = codex_child_meta_cache().lock()
        && let Some((cs, cm, val)) = g.get(path)
        && *cs == size
        && *cm == mtime_ns
    {
        return val.clone();
    }
    let parsed = read_first_jsonl_object(path).and_then(|v| {
        let payload = v.get("payload")?;
        let parent = payload
            .get("source")
            .and_then(|s| s.get("subagent"))
            .and_then(|s| s.get("thread_spawn"))
            .and_then(|t| t.get("parent_thread_id"))
            .or_else(|| payload.get("parent_thread_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let child = payload
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(String::from))?;
        Some((parent, child))
    });
    if let Ok(mut g) = codex_child_meta_cache().lock() {
        if g.len() >= 2048 {
            g.clear();
        }
        g.insert(path.to_path_buf(), (size, mtime_ns, parsed.clone()));
    }
    parsed
}

fn collect_jsonl_files_bounded(dir: &Path, max_depth: usize, out: &mut Vec<PathBuf>, limit: usize) {
    if max_depth == 0 || out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let p = entry.path();
        if p.is_file() {
            if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                out.push(p);
            }
        } else if p.is_dir() {
            collect_jsonl_files_bounded(&p, max_depth - 1, out, limit);
        }
    }
}

fn inspect_codex_child_rollouts(
    main_path: &Path,
    native_id: Option<&str>,
    now_ms: i64,
    open_subagents: &mut HashSet<String>,
) {
    let main_id = native_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            let meta = read_first_jsonl_object(main_path)?;
            meta.get("payload")
                .and_then(|p| p.get("id"))
                .and_then(Value::as_str)
                .map(String::from)
        });
    let Some(parent_id) = main_id else {
        return;
    };
    let Some(root) = codex_sessions_root(main_path) else {
        return;
    };
    let mut files = Vec::new();
    collect_jsonl_files_bounded(&root, 4, &mut files, CODEX_SCAN_FILE_LIMIT);
    files.sort_by_key(|p| {
        std::cmp::Reverse(
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        )
    });
    for cand in files {
        if cand == main_path {
            continue;
        }
        let mtime_ms = std::fs::metadata(&cand)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let quiet_ms = (now_ms - mtime_ms).max(0);
        if quiet_ms >= CODEX_SUBAGENT_STALE_MS {
            if let Some((child_parent, child_id)) = cached_codex_child_meta(&cand)
                && child_parent == parent_id
            {
                open_subagents.remove(&child_id);
            }
            continue;
        }
        let Some((child_parent, child_id)) = cached_codex_child_meta(&cand) else {
            continue;
        };
        if child_parent != parent_id {
            continue;
        }
        let Some((tail, _, _)) = read_tail_text(&cand, TRANSCRIPT_TAIL_BYTES) else {
            continue;
        };
        let mut child_open_turns: HashSet<String> = HashSet::new();
        let mut child_closed = 0usize;
        for rec in parse_jsonl_objects(&tail) {
            let p = rec.get("payload").unwrap_or(&Value::Null);
            let ty = p
                .get("type")
                .or_else(|| rec.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let tid = p
                .get("turn_id")
                .or_else(|| rec.get("turn_id"))
                .and_then(Value::as_str)
                .unwrap_or("main");
            match ty {
                "turn_started" | "task_started" | "turn/started" => {
                    child_open_turns.insert(tid.to_string());
                }
                "turn_completed" | "task_complete" | "task_completed" | "turn/completed"
                | "turn_aborted" => {
                    child_open_turns.remove(tid);
                    if tid == "main" {
                        child_open_turns.clear();
                    }
                    child_closed += 1;
                }
                _ => {}
            }
        }
        if !child_open_turns.is_empty() || quiet_ms < STREAMING_WRITE_WINDOW_MS {
            open_subagents.insert(child_id);
        } else if child_closed > 0 {
            open_subagents.remove(&child_id);
        }
    }
}

pub fn inspect_codex(
    transcript_path: &Path,
    native_id: Option<&str>,
    now_ms: i64,
    prev_bytes: Option<u64>,
) -> EngineInspection {
    let Some((text, size, mtime_ms)) = read_tail_text(transcript_path, TRANSCRIPT_TAIL_BYTES)
    else {
        return EngineInspection::default();
    };
    let records = parse_jsonl_objects(&text);
    if records.is_empty() {
        return EngineInspection {
            transcript_present: true,
            transcript_size: Some(size),
            transcript_mtime_ms: Some(mtime_ms),
            transcript_quiet_ms: Some((now_ms - mtime_ms).max(0)),
            ..Default::default()
        };
    }

    let delta_bytes = prev_bytes.map(|p| size.saturating_sub(p)).unwrap_or(0);
    let quiet_ms = (now_ms - mtime_ms).max(0);
    let streaming_active = delta_bytes > 0 || quiet_ms < STREAMING_WRITE_WINDOW_MS;

    let mut open_turns: HashSet<String> = HashSet::new();
    let mut open_subagents: HashSet<String> = HashSet::new();
    let mut open_commands: Vec<String> = Vec::new();
    let mut closed_turns_seen: usize = 0;
    let mut seq: usize = 0;

    for rec in &records {
        let payload = rec.get("payload").unwrap_or(&Value::Null);
        let item = payload.get("item").unwrap_or(&Value::Null);
        let top_type = rec
            .get("type")
            .or_else(|| rec.get("event"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let payload_type = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ty = if !payload_type.is_empty() {
            payload_type
        } else {
            top_type
        };
        let turn_id = payload
            .get("turn_id")
            .or_else(|| rec.get("turn_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let call_id = payload
            .get("call_id")
            .or_else(|| item.get("call_id"))
            .or_else(|| payload.get("id"))
            .or_else(|| rec.get("call_id"))
            .or_else(|| rec.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let name = payload
            .get("name")
            .or_else(|| rec.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();

        match ty {
            "turn_started" | "task_started" | "turn/started" => {
                open_turns.insert(if turn_id.is_empty() {
                    "main".to_string()
                } else {
                    turn_id.to_string()
                });
            }
            "turn_completed" | "task_complete" | "task_completed" | "turn/completed"
            | "turn_aborted" => {
                if !turn_id.is_empty() {
                    open_turns.remove(turn_id);
                } else {
                    open_turns.clear();
                }
                closed_turns_seen += 1;
            }
            "item_completed"
                if item.get("type").and_then(|v| v.as_str()) == Some("SubAgentActivity") =>
            {
                let kind = item
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let key = item
                    .get("agent_thread_id")
                    .or_else(|| item.get("agent_id"))
                    .or_else(|| item.get("thread_id"))
                    .or_else(|| item.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if kind == "started" {
                    seq += 1;
                    let k = if key.is_empty() {
                        format!("agent#{seq}")
                    } else {
                        key.to_string()
                    };
                    open_subagents.insert(k);
                } else if matches!(
                    kind.as_str(),
                    "completed" | "failed" | "cancelled" | "canceled" | "interrupted" | "stopped"
                ) && !key.is_empty()
                {
                    open_subagents.remove(key);
                }
            }
            "spawn_agent" | "collab_agent_started" => {
                open_subagents.insert(if call_id.is_empty() {
                    "subagent".to_string()
                } else {
                    call_id.to_string()
                });
            }
            "collab_agent_completed" | "agent_completed" => {
                if !call_id.is_empty() {
                    open_subagents.remove(call_id);
                }
            }
            "custom_tool_call" | "function_call" if name == "exec" || name == "exec_command" => {
                if !is_write_stdin_invocation(name, payload) {
                    seq += 1;
                    open_commands.push(if call_id.is_empty() {
                        format!("cmd#{seq}")
                    } else {
                        call_id.to_string()
                    });
                }
            }
            "exec_command_begin" => {
                seq += 1;
                open_commands.push(if call_id.is_empty() {
                    format!("cmd#{seq}")
                } else {
                    call_id.to_string()
                });
            }
            "exec_command_end" => {
                if !call_id.is_empty() {
                    open_commands.retain(|c| c != call_id);
                }
            }
            "item_completed"
                if item.get("type").and_then(|v| v.as_str()) == Some("CommandExecution") =>
            {
                let pref = item
                    .get("call_id")
                    .or_else(|| item.get("callId"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                if !pref.is_empty() && open_commands.iter().any(|c| c == pref) {
                    open_commands.retain(|c| c != pref);
                } else if !open_commands.is_empty() {
                    open_commands.remove(0);
                }
            }
            _ => {}
        }
    }

    inspect_codex_child_rollouts(transcript_path, native_id, now_ms, &mut open_subagents);
    let main_turn_busy = streaming_active || !open_turns.is_empty();
    let main_turn_idle_confirmed = !main_turn_busy && closed_turns_seen > 0;
    let running_native_subagents = open_subagents.len() as u32;
    let running_bg_commands_from_engine = open_commands.len() as u32;

    EngineInspection {
        main_turn_busy,
        running_native_subagents,
        running_bg_commands_from_engine,
        has_transcript_bg_commands: running_bg_commands_from_engine > 0,
        positive_idle_evidence: !main_turn_busy
            && running_native_subagents == 0
            && running_bg_commands_from_engine == 0,
        main_turn_idle_confirmed,
        watch_denoise_candidate: false,
        transcript_present: true,
        transcript_quiet_ms: Some(quiet_ms),
        transcript_size: Some(size),
        transcript_mtime_ms: Some(mtime_ms),
    }
}

// ---------------------------------------------------------------------------
// Agy inspector (`scripts/activity/engine-inspectors.mjs:1745-1850`)
// ---------------------------------------------------------------------------

fn agy_created_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)Created the following subagent:\s*\{[\s\S]*?"conversationId"\s*:\s*"([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})""#)
            .expect("valid agy created regex")
    })
}

fn agy_sender_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\[Message\][^\n]*?\bsender=([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\b")
            .expect("valid agy sender regex")
    })
}

fn agy_gone_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bSubagent\s+([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\s+(?:has gone idle|was\s+(?:killed|terminated|cancelled|canceled|failed|errored)|has been\s+(?:killed|terminated|cancelled|canceled|failed|errored))\b")
            .expect("valid agy gone regex")
    })
}

fn extract_agy_open_subagent_ids(records: &[Value]) -> HashSet<String> {
    let mut open = HashSet::new();
    let created_re = agy_created_re();
    let sender_re = agy_sender_re();
    let gone_re = agy_gone_re();
    for rec in records {
        let Some(content) = rec.get("content").and_then(|v| v.as_str()) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        if let Some(caps) = created_re.captures(content)
            && let Some(m) = caps.get(1)
        {
            open.insert(m.as_str().to_ascii_lowercase());
        }
        if rec.get("type").and_then(|v| v.as_str()) == Some("SYSTEM_MESSAGE") {
            if let Some(caps) = sender_re.captures(content)
                && let Some(m) = caps.get(1)
            {
                open.remove(&m.as_str().to_ascii_lowercase());
            }
            if let Some(caps) = gone_re.captures(content)
                && let Some(m) = caps.get(1)
            {
                open.remove(&m.as_str().to_ascii_lowercase());
            }
        }
    }
    open
}

/// Extra Gate #4 for `agy` (`C1382` P1-2): the last main-conversation record must be a
/// completed final model reply (`source=MODEL`, `type=PLANNER_RESPONSE`, `status=DONE`, no `tool_calls`).
/// Prevents 10s+ thinking pauses after user messages, tool results (`GENERIC`), or tool calls from
/// being misclassified as idle. Only gates watch denoise / `main_turn_idle_confirmed`, never forces busy.
pub fn agy_last_main_record_is_final_reply(records: &[Value]) -> bool {
    let Some(last) = records.last() else {
        return false;
    };
    let source_ok = last.get("source").and_then(|v| v.as_str()) == Some("MODEL");
    let type_ok = last.get("type").and_then(|v| v.as_str()) == Some("PLANNER_RESPONSE");
    let status_ok = last.get("status").and_then(|v| v.as_str()) == Some("DONE");
    let has_tool_calls = last
        .get("tool_calls")
        .or_else(|| last.get("toolCalls"))
        .map(|v| match v {
            Value::Array(arr) => !arr.is_empty(),
            Value::Null => false,
            _ => true,
        })
        .unwrap_or(false);
    source_ok && type_ok && status_ok && !has_tool_calls
}

/// Gate #4 for `omp`/`pi` (`I-515`): the last `type == "message"` record must be
/// an `assistant` reply whose `stopReason != "toolUse"` and with no open `toolCall`
/// content block. Ensures background `watch` idle correction matches claude/codex/agy.
pub fn omp_last_main_record_is_final_reply(records: &[Value]) -> bool {
    let Some(last_msg) = records
        .iter()
        .rev()
        .find(|r| r.get("type").and_then(|v| v.as_str()) == Some("message"))
    else {
        return false;
    };
    let Some(msg) = last_msg.get("message") else {
        return false;
    };
    if msg.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return false;
    }
    let stop_reason = msg
        .get("stopReason")
        .or_else(|| msg.get("stop_reason"))
        .or_else(|| last_msg.get("stopReason"))
        .and_then(|v| v.as_str());
    if stop_reason == Some("toolUse") || stop_reason == Some("tool_use") {
        return false;
    }
    let has_tool_call = msg
        .get("content")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter().any(|item| {
                matches!(
                    item.get("type").and_then(|v| v.as_str()),
                    Some("toolCall" | "tool_use")
                )
            })
        })
        .unwrap_or(false);
    !has_tool_call
}

pub fn inspect_agy(
    transcript_path: &Path,
    watch_report: &WatchSelfReport,
    now_ms: i64,
    prev_bytes: Option<u64>,
) -> EngineInspection {
    inspect_agy_or_omp("agy", transcript_path, watch_report, now_ms, prev_bytes)
}

pub fn inspect_agy_or_omp(
    engine: &str,
    transcript_path: &Path,
    watch_report: &WatchSelfReport,
    now_ms: i64,
    prev_bytes: Option<u64>,
) -> EngineInspection {
    let Some((text, size, mtime_ms)) = read_tail_text(transcript_path, TRANSCRIPT_TAIL_BYTES)
    else {
        return EngineInspection::default();
    };
    let records = parse_jsonl_objects(&text);
    if records.is_empty() {
        return EngineInspection {
            transcript_present: true,
            transcript_size: Some(size),
            transcript_mtime_ms: Some(mtime_ms),
            transcript_quiet_ms: Some((now_ms - mtime_ms).max(0)),
            ..Default::default()
        };
    }

    let delta_bytes = prev_bytes.map(|p| size.saturating_sub(p)).unwrap_or(0);
    let quiet_ms = (now_ms - mtime_ms).max(0);
    let streaming_active = delta_bytes > 0 || quiet_ms < STREAMING_WRITE_WINDOW_MS;

    let running_native_subagents = if engine == "agy" {
        extract_agy_open_subagent_ids(&records).len() as u32
    } else {
        0
    };

    let final_reply_ok = if engine == "agy" {
        agy_last_main_record_is_final_reply(&records)
    } else if engine == "omp" || engine == "pi" {
        omp_last_main_record_is_final_reply(&records)
    } else {
        true
    };

    // Parity with `scripts/activity/engine-inspectors.mjs:1819-1851` + `C1382` P1-2 Gate #4:
    let self_reports_idle =
        watch_report.watch_self_idle == Some(true) || watch_report.ext_busy == Some(false);
    let self_reports_busy =
        watch_report.watch_self_idle == Some(false) || watch_report.ext_busy == Some(true);

    let main_turn_busy = self_reports_busy || streaming_active;
    let watch_denoise_candidate = watch_report.watch_armed
        && self_reports_idle
        && !streaming_active
        && running_native_subagents == 0
        && final_reply_ok;
    let positive_idle_evidence = !main_turn_busy
        && !streaming_active
        && running_native_subagents == 0
        && self_reports_idle
        && final_reply_ok;
    let main_turn_idle_confirmed = !streaming_active
        && !self_reports_busy
        && running_native_subagents > 0
        && final_reply_ok;

    EngineInspection {
        main_turn_busy,
        running_native_subagents,
        running_bg_commands_from_engine: 0,
        has_transcript_bg_commands: false,
        watch_denoise_candidate,
        positive_idle_evidence,
        main_turn_idle_confirmed,
        transcript_present: true,
        transcript_quiet_ms: Some(quiet_ms),
        transcript_size: Some(size),
        transcript_mtime_ms: Some(mtime_ms),
    }
}

// ---------------------------------------------------------------------------
// Subcli jobs & watch self-report
// ---------------------------------------------------------------------------

/// Scan `project_root/work/subcli/jobs/*/meta.json` ONCE per project per tick,
/// returning alive running jobs with their normalized owners (`parent`, `parentName`,
/// `owner`, `parentRole`, `seat`) and optional runner PID (`pid` / `runnerPid`).
/// Finished (non-running) jobs whose `(mtime_ns, size)` are unchanged in `cache`
/// are skipped without reading `meta.json` (`C1363` #1, `C1367` #2).
pub fn scan_project_subcli_jobs_cached(
    project_root: &Path,
    proc_root: &Path,
    proc_snapshot: &super::proc_scan::ProcSnapshot,
    cache: &mut HashMap<PathBuf, CachedSubcliMeta>,
    read_counter: Option<&AtomicUsize>,
) -> Vec<RunningSubcliJob> {
    let mut jobs: Vec<RunningSubcliJob> = Vec::new();
    let jobs_dir = project_root.join("work").join("subcli").join("jobs");
    let Ok(entries) = std::fs::read_dir(&jobs_dir) else {
        return jobs;
    };

    for entry in entries.flatten() {
        let meta_path = entry.path().join("meta.json");
        let Some((size, mtime_ns)) = file_fingerprint(&meta_path) else {
            continue;
        };

        if let Some(cached) = cache.get(&meta_path)
            && cached.mtime_ns == mtime_ns
            && cached.size == size
            && !cached.running
        {
            // Finished job unchanged on disk -> skip reading meta.json completely.
            continue;
        }

        if let Some(counter) = read_counter {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        let Ok(raw) = std::fs::read_to_string(&meta_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let status = val
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        // Match legacy probe-core.mjs:308: ONLY `"running"` is treated as active.
        let running = status == "running";

        let mut owners: Vec<String> = Vec::new();
        let has_parent_name = if let Some(pn) = val
            .get("parentName")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            owners.push(pn);
            true
        } else {
            for key in ["parent", "owner", "parentRole", "seat"] {
                if let Some(s) = val
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    && !owners.contains(&s)
                {
                    owners.push(s);
                }
            }
            false
        };

        let runner_pid: Option<u32> = val
            .get("pid")
            .or_else(|| val.get("runnerPid"))
            .and_then(|v| match v {
                Value::Number(n) => n.as_u64().and_then(|x| u32::try_from(x).ok()),
                Value::String(s) => s.trim().parse::<u32>().ok(),
                _ => None,
            })
            .filter(|p| *p > 0);

        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(
            meta_path,
            CachedSubcliMeta {
                mtime_ns,
                size,
                running,
                owners: owners.clone(),
                has_parent_name,
                pid: runner_pid,
            },
        );

        if !running || owners.is_empty() {
            continue;
        }

        // Verify runner PID liveness against proc_snapshot / proc_root (probe-core.mjs:314-320).
        if let Some(pid) = runner_pid {
            let alive = if !proc_snapshot.procs.is_empty() {
                proc_snapshot.procs.contains_key(&pid)
            } else if proc_root.is_dir() {
                crate::is_pid_alive(pid, proc_root)
            } else {
                true
            };
            if !alive {
                continue;
            }
        }

        jobs.push(RunningSubcliJob {
            owners,
            has_parent_name,
            pid: runner_pid,
        });
    }
    jobs
}

pub fn count_matching_subcli_jobs(
    jobs: &[RunningSubcliJob],
    seat: Option<&str>,
    position: Option<&str>,
) -> u32 {
    let seat_l = seat
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let pos_l = position
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if seat_l.is_none() && pos_l.is_none() {
        return 0;
    }
    jobs.iter()
        .filter(|job| {
            job.owners.iter().any(|o| {
                seat_l.as_deref() == Some(o.as_str())
                    || (!job.has_parent_name && pos_l.as_deref() == Some(o.as_str()))
            })
        })
        .count() as u32
}

pub fn count_running_subcli_jobs(
    project_root: &Path,
    seat_name: Option<&str>,
    position: Option<&str>,
    proc_root: &Path,
    proc_snapshot: &super::proc_scan::ProcSnapshot,
) -> u32 {
    let mut tmp_cache = HashMap::new();
    let jobs = scan_project_subcli_jobs_cached(
        project_root,
        proc_root,
        proc_snapshot,
        &mut tmp_cache,
        None,
    );
    count_matching_subcli_jobs(&jobs, seat_name, position)
}

/// Parse ISO-8601 UTC/offset timestamp (`YYYY-MM-DDTHH:MM:SS(.sss)?(Z|+HH:MM|-HH:MM)`)
/// or numeric epoch milliseconds into epoch ms (pure Rust, zero external crates).
pub fn parse_iso_or_epoch_ms(val: &Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        return Some(n);
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
    {
        return Some(f as i64);
    }
    let s = val.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(n);
    }
    // Parse `YYYY-MM-DDTHH:MM:SS(.sss)?(Z|+HH:MM|-HH:MM)`
    let (date_part, rest) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: i64 = d_it.next()?.parse().ok()?;
    let day: i64 = d_it.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time_and_frac, tz_offset_sec): (&str, i64) = if let Some(stripped) = rest
        .strip_suffix('Z')
        .or_else(|| rest.strip_suffix('z'))
    {
        (stripped, 0)
    } else if let Some(pos) = rest.rfind(['+', '-']) {
        let (tpart, tz) = rest.split_at(pos);
        let sign: i64 = if tz.starts_with('-') { -1 } else { 1 };
        let tz_digits = &tz[1..];
        let (tzh, tzm): (i64, i64) = if let Some((h, m)) = tz_digits.split_once(':') {
            (h.parse().ok()?, m.parse().ok()?)
        } else if tz_digits.len() == 4 {
            (tz_digits[..2].parse().ok()?, tz_digits[2..].parse().ok()?)
        } else {
            return None;
        };
        (tpart, sign * (tzh * 3600 + tzm * 60))
    } else {
        (rest, 0)
    };

    let (hms, frac_ms): (&str, i64) = if let Some((t, f)) = time_and_frac.split_once('.') {
        let digits: String = f.chars().take_while(|c| c.is_ascii_digit()).collect();
        let ms = match digits.len() {
            0 => 0,
            1 => digits.parse::<i64>().ok()? * 100,
            2 => digits.parse::<i64>().ok()? * 10,
            _ => digits[..3].parse::<i64>().ok()?,
        };
        (t, ms)
    } else {
        (time_and_frac, 0)
    };

    let mut t_it = hms.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let sec: i64 = t_it.next().unwrap_or("0").parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }

    // Howard Hinnant days_from_civil
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if month > 2 { month - 3 } else { month + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;

    let total_sec = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_sec;
    Some(total_sec * 1_000 + frac_ms)
}

fn parse_pid_value(val: Option<&Value>) -> Option<u32> {
    let v = val?;
    match v {
        Value::Number(n) => n.as_u64().and_then(|x| u32::try_from(x).ok()),
        Value::String(s) => s.trim().parse::<u32>().ok(),
        _ => None,
    }
    .filter(|p| *p > 0)
}

fn is_pid_alive_in_proc(
    pid: u32,
    proc_root: &Path,
    proc_snapshot: &super::proc_scan::ProcSnapshot,
) -> bool {
    if pid == 0 {
        return false;
    }
    if proc_snapshot.scan_ok {
        return proc_snapshot.procs.contains_key(&pid);
    }
    if proc_root.is_dir() {
        return crate::is_pid_alive(pid, proc_root);
    }
    false
}

fn scan_ext_log_for_idle(log_path: &Path) -> Option<bool> {
    let (text, _, _) = read_tail_text(log_path, 32 * 1024)?;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        let mut ev = String::new();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            && let Some(e) = parsed
                .get("ev")
                .or_else(|| parsed.get("event"))
                .and_then(|v| v.as_str())
        {
            ev = e.to_string();
        }
        if ev.is_empty() && line.contains("agent_end") {
            ev = "agent_end".to_string();
        }
        if ev.is_empty() && line.contains("agent_start") {
            ev = "agent_start".to_string();
        }
        if ev == "agent_end" {
            return Some(true);
        }
        if ev == "agent_start" {
            return Some(false);
        }
    }
    None
}

/// Port of `scripts/activity/engine-inspectors.mjs:1550-1750` (`readWatchAndExtSelfReport`).
/// Reads `watch.state.json` (never `state.json`), validates live PID (`pid` -> `watch.pid`) and
/// fresh heartbeat (ISO-8601 or numeric ms), then resolves self-idle via `idle.json` -> `ext.log` -> `armed`.
/// Also validates live PID for `ext.state.json`.
pub fn read_watch_self_report(
    project_root: Option<&Path>,
    seat_name: &str,
    env: &HashMap<String, String>,
    proc_root: &Path,
    proc_snapshot: &super::proc_scan::ProcSnapshot,
    now_ms: i64,
) -> WatchSelfReport {
    let key = safe_seat_key(seat_name);
    let (watch_dir, ext_dir) = if let Some(root) = project_root {
        let runtime = root.join("work").join("runtime");
        (
            Some(runtime.join("mail-watch").join(&key)),
            Some(runtime.join("ext-inbox").join(&key)),
        )
    } else if let Some(xdg) = env
        .get("XDG_RUNTIME_DIR")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        (
            Some(PathBuf::from(xdg).join("codinghub-watch").join(&key)),
            None,
        )
    } else {
        (None, None)
    };

    let mut watch_armed = false;
    let mut watch_self_idle: Option<bool> = None;

    if let Some(ref dir) = watch_dir {
        let watch_state = std::fs::read_to_string(dir.join("watch.state.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let pid_file = std::fs::read_to_string(dir.join("watch.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|p| *p > 0);

        let pid = watch_state
            .as_ref()
            .and_then(|ws| parse_pid_value(ws.get("pid")))
            .or(pid_file);

        let alive = pid.is_some_and(|p| is_pid_alive_in_proc(p, proc_root, proc_snapshot));

        let armed_valid = if let Some(ref ws) = watch_state
            && alive
        {
            let hb_ms = ws
                .get("heartbeatAt")
                .or_else(|| ws.get("heartbeat"))
                .or_else(|| ws.get("updatedAt"))
                .and_then(parse_iso_or_epoch_ms);
            let is_armed_state = ws.get("state").and_then(|v| v.as_str()) == Some("armed")
                || ws.get("armed").and_then(|v| v.as_bool()) == Some(true);
            hb_ms.is_some_and(|hb| (now_ms - hb) <= WATCH_HEARTBEAT_STALE_MS) && is_armed_state
        } else {
            false
        };

        if armed_valid {
            watch_armed = true;

            // Priority #1: idle.json
            if let Ok(idle_raw) = std::fs::read_to_string(dir.join("idle.json"))
                && let Ok(idle_val) = serde_json::from_str::<Value>(&idle_raw)
            {
                if let Some(b) = idle_val.get("idle").and_then(|v| v.as_bool()) {
                    watch_self_idle = Some(b);
                } else if let Some(b) = idle_val.get("busy").and_then(|v| v.as_bool()) {
                    watch_self_idle = Some(!b);
                } else if let Some(ev) = idle_val.get("lastEvent").and_then(|v| v.as_str()) {
                    if ev == "agent_end" {
                        watch_self_idle = Some(true);
                    } else if ev == "agent_start" {
                        watch_self_idle = Some(false);
                    }
                }
            }

            // Priority #2: ext.log
            if watch_self_idle.is_none() {
                watch_self_idle = scan_ext_log_for_idle(&dir.join("ext.log"));
            }

            // Priority #3: armed watch = idle self-report (`scripts/activity/engine-inspectors.mjs:1671-1675`)
            if watch_self_idle.is_none() {
                watch_self_idle = Some(true);
            }
        }
    }

    // ext-inbox self-report (check ext_dir first, fallback watch_dir for legacy layouts)
    let mut ext_busy: Option<bool> = None;
    let ext_candidates: Vec<&Path> = ext_dir
        .as_deref()
        .into_iter()
        .chain(watch_dir.as_deref())
        .collect();
    for cand in ext_candidates {
        let ext_state_path = cand.join("ext.state.json");
        if let Ok(raw) = std::fs::read_to_string(&ext_state_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            let ext_alive = parse_pid_value(val.get("pid"))
                .is_some_and(|p| is_pid_alive_in_proc(p, proc_root, proc_snapshot));
            if ext_alive {
                ext_busy = val.get("busy").and_then(|v| v.as_bool());
            }
            break;
        } else if ext_dir.as_deref() == Some(cand)
            && let Some(idle_flag) = scan_ext_log_for_idle(&cand.join("ext.log"))
        {
            ext_busy = Some(!idle_flag);
            break;
        }
    }

    let watch_idle_exact = (watch_self_idle == Some(true) || ext_busy == Some(false))
        && watch_self_idle != Some(false)
        && ext_busy != Some(true);

    WatchSelfReport {
        watch_armed,
        watch_idle_exact,
        watch_self_idle,
        ext_busy,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write_jsonl(dir: &Path, name: &str, lines: &[Value]) -> PathBuf {
        let p = dir.join(name);
        let mut s = String::new();
        for l in lines {
            s.push_str(&serde_json::to_string(l).unwrap());
            s.push('\n');
        }
        std::fs::write(&p, s).unwrap();
        p
    }

    #[test]
    fn claude_new_user_prompt_during_bg_task_marks_main_turn_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_jsonl(
            tmp.path(),
            "sess.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "start bg"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "sleep 90", "run_in_background": true}}]}}),
                json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}]}, "toolUseResult": {"backgroundTaskId": "bg1"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "started"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "now do another task"}}),
            ],
        );
        let now = 2_000_000_000_000i64;
        let res = inspect_claude(&p, Some("sess"), now, None, false);
        assert!(res.main_turn_busy, "new real user prompt must start main_turn");
        assert!(!res.main_turn_idle_confirmed);
        assert_eq!(res.running_bg_commands_from_engine, 1);
    }

    #[test]
    fn claude_bash_input_busy_then_bash_stdout_recovers_to_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_jsonl(
            tmp.path(),
            "bash.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<bash-input>sleep 10</bash-input>"}}),
            ],
        );
        let now = 2_000_000_000_000i64;
        let r1 = inspect_claude(&p, Some("bash"), now, None, false);
        assert!(r1.main_turn_busy, "unclosed <bash-input> must be main_turn_busy");

        // Now append <bash-stdout> (e.g. `! echo hi` completed)
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{}",
            json!({"type": "user", "message": {"role": "user", "content": "<bash-stdout>hi</bash-stdout>"}})
        )
        .unwrap();
        let r2 = inspect_claude(&p, Some("bash"), now, None, false);
        assert!(!r2.main_turn_busy, "<bash-stdout> must recover to idle");
        assert!(r2.positive_idle_evidence);
    }

    #[test]
    fn claude_bg_task_only_confirms_main_turn_idle_and_counts_bg() {
        let tmp = tempfile::tempdir().unwrap();
        let p = write_jsonl(
            tmp.path(),
            "bg.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "run bg"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"run_in_background": true}}]}}),
                json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu1", "content": "ok"}]}, "toolUseResult": {"backgroundTaskId": "bg1"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn"}}),
            ],
        );
        let now = 2_000_000_000_000i64;
        let res = inspect_claude(&p, Some("bg"), now, None, false);
        assert!(!res.main_turn_busy);
        assert!(res.main_turn_idle_confirmed);
        assert_eq!(res.running_bg_commands_from_engine, 1);
    }

    #[test]
    fn claude_esc_interrupt_local_model_and_compact_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 2_000_000_000_000i64;

        // 1) Esc interrupt (`[Request interrupted by user]` and `for tool use`) -> idle
        let p_esc = write_jsonl(
            tmp.path(),
            "esc.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "do something"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "tu1", "name": "Bash", "input": {"command": "sleep 5"}}]}}),
                json!({"type": "user", "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}}),
            ],
        );
        let r_esc = inspect_claude(&p_esc, Some("esc"), now, None, false);
        assert!(!r_esc.main_turn_busy, "Esc interrupt must return to idle");
        assert!(r_esc.positive_idle_evidence);

        // 2) `/model` local command + `<local-command-stdout>` -> idle
        let p_model = write_jsonl(
            tmp.path(),
            "model.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/model</command-name>"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>Set model to sonnet</local-command-stdout>"}}),
            ],
        );
        let r_model = inspect_claude(&p_model, Some("model"), now, None, false);
        assert!(!r_model.main_turn_busy, "/model local command must not stick busy");
        assert!(r_model.positive_idle_evidence);

        // 3) Manual `/compact`: busy while in progress, idle after `isCompactSummary: true`
        let p_cmp = write_jsonl(
            tmp.path(),
            "compact.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/compact</command-name>"}}),
            ],
        );
        let r_cmp_busy = inspect_claude(&p_cmp, Some("compact"), now, None, false);
        assert!(r_cmp_busy.main_turn_busy, "/compact in progress must be busy");

        let mut f = std::fs::OpenOptions::new().append(true).open(&p_cmp).unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{}",
            json!({"type": "user", "isCompactSummary": true, "message": {"role": "user", "content": "Summary of prior session"}})
        )
        .unwrap();
        let r_cmp_done = inspect_claude(&p_cmp, Some("compact"), now, None, false);
        assert!(!r_cmp_done.main_turn_busy, "completed /compact must recover to idle");
        assert!(r_cmp_done.positive_idle_evidence);

        // 4) `[邮局]` mailbox injection notice alone does NOT mark busy; subsequent assistant turn does
        let p_mail = write_jsonl(
            tmp.path(),
            "mail_inject.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "[邮局] 有新信：请收信"}}),
            ],
        );
        let r_mail = inspect_claude(&p_mail, Some("mail"), now, None, false);
        assert!(!r_mail.main_turn_busy, "[邮局] injection notice must not mark busy");
        assert!(r_mail.positive_idle_evidence);
    }

    #[test]
    fn claude_corrupt_transcript_never_reports_positive_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("corrupt.jsonl");
        std::fs::write(&p, "{not valid json\n").unwrap();
        let res = inspect_claude(&p, Some("corrupt"), 2_000_000_000_000, None, false);
        assert!(!res.positive_idle_evidence);
        assert!(!res.main_turn_idle_confirmed);
    }

    #[test]
    fn agy_subagent_lifecycle_removes_completed_and_respects_watch_self_report() {
        let tmp = tempfile::tempdir().unwrap();
        let u1 = "11111111-2222-3333-4444-555555555555";
        let u2 = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let p = write_jsonl(
            tmp.path(),
            "transcript_full.jsonl",
            &[
                json!({"type": "GENERIC", "content": format!("Created the following subagent: {{\"conversationId\": \"{u1}\"}}")}),
                json!({"type": "GENERIC", "content": format!("Created the following subagent: {{\"conversationId\": \"{u2}\"}}")}),
                json!({"type": "SYSTEM_MESSAGE", "content": format!("[Message] from child sender={u1} done")}),
                json!({"type": "SYSTEM_MESSAGE", "content": format!("Subagent {u2} has gone idle")}),
                json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "all subagents finished"}),
            ],
        );
        let now = 2_000_000_000_000i64;
        let watch_idle = WatchSelfReport {
            watch_armed: true,
            watch_idle_exact: true,
            watch_self_idle: Some(true),
            ext_busy: Some(false),
        };
        let r_idle = inspect_agy(&p, &watch_idle, now, None);
        assert_eq!(r_idle.running_native_subagents, 0, "completed & idle subagents must be removed");
        assert!(!r_idle.main_turn_busy);
        assert!(r_idle.positive_idle_evidence);
        assert!(r_idle.watch_denoise_candidate);

        let watch_busy = WatchSelfReport {
            watch_armed: true,
            watch_idle_exact: false,
            watch_self_idle: Some(false),
            ext_busy: Some(true),
        };
        let r_busy = inspect_agy(&p, &watch_busy, now, None);
        assert!(r_busy.main_turn_busy, "watch self-reported busy must mark main turn busy");
        assert!(!r_busy.positive_idle_evidence);
    }

    #[test]
    fn c1382_p1_1_claude_stale_turn_end_does_not_confirm_idle_after_new_activity() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 2_000_000_000_000i64;

        // Turn 1 ends, then Turn 2 has tool_result while bg bash runs -> main_turn_idle_confirmed MUST be false
        let p_tr = write_jsonl(
            tmp.path(),
            "stale-tool-result.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "t1 done"}], "stop_reason": "end_turn"}}),
                json!({"type": "system", "subtype": "turn_duration", "durationMs": 500}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "tu-1", "name": "Bash", "input": {"command": "sleep 60", "run_in_background": true}}]}}),
                json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "tu-1", "content": "running in background"}]}}),
            ],
        );
        let r_tr = inspect_claude(&p_tr, Some("tr"), now, None, true);
        assert!(!r_tr.main_turn_idle_confirmed, "stale turn 1 end_turn must NOT confirm idle after tool_result");

        // Turn 1 ends, then [邮局] arrives -> main_turn_idle_confirmed MUST be false, while main_turn_busy stays false
        let p_mail = write_jsonl(
            tmp.path(),
            "stale-mail.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "[邮局] 有新信：请收信"}}),
            ],
        );
        let r_mail = inspect_claude(&p_mail, Some("mail"), now, None, false);
        assert!(!r_mail.main_turn_busy, "P1-1 must not change main_turn_busy for [邮局]");
        assert!(!r_mail.main_turn_idle_confirmed, "stale turn end before [邮局] must NOT confirm idle");

        // Turn 1 ends, then <task-notification> -> main_turn_idle_confirmed MUST be false
        let p_tn = write_jsonl(
            tmp.path(),
            "stale-task-notif.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<task-notification><status>completed</status></task-notification>"}}),
            ],
        );
        let r_tn = inspect_claude(&p_tn, Some("tn"), now, None, false);
        assert!(!r_tn.main_turn_idle_confirmed);

        // Turn 1 ends, then assistant with stop_reason: null -> main_turn_idle_confirmed MUST be false
        let p_null = write_jsonl(
            tmp.path(),
            "stale-null-stop.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "..."}], "stop_reason": null}}),
            ],
        );
        let r_null = inspect_claude(&p_null, Some("null"), now, None, false);
        assert!(!r_null.main_turn_idle_confirmed);

        // Turn 1 ends, then isMeta and /model local command -> MUST STILL confirm idle!
        let p_meta = write_jsonl(
            tmp.path(),
            "meta-after-end.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "meta note"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/model</command-name>"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>switched</local-command-stdout>"}}),
            ],
        );
        let r_meta = inspect_claude(&p_meta, Some("meta"), now, None, false);
        assert!(r_meta.main_turn_idle_confirmed, "isMeta and /model must NOT invalidate main_turn_idle_confirmed");
        assert!(!r_meta.main_turn_busy);

        // New end_turn after activity restores main_turn_idle_confirmed == true
        let p_recovered = write_jsonl(
            tmp.path(),
            "recovered-end.jsonl",
            &[
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "t1"}], "stop_reason": "end_turn"}}),
                json!({"type": "user", "message": {"role": "user", "content": "new human prompt"}}),
                json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "t2"}], "stop_reason": "end_turn"}}),
            ],
        );
        let r_rec = inspect_claude(&p_recovered, Some("rec"), now, None, false);
        assert!(r_rec.main_turn_idle_confirmed);
        assert!(!r_rec.main_turn_busy);
    }

    #[test]
    fn c1382_p1_4_claude_compact_error_recovers_for_both_user_and_system_local_command() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 2_000_000_000_000i64;

        // 1) type=user <local-command-stderr> ends pending /compact
        let p_user_err = write_jsonl(
            tmp.path(),
            "compact-user-stderr.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/compact</command-name>"}}),
                json!({"type": "user", "message": {"role": "user", "content": "<local-command-stderr>Error: Error during compaction: Error: Conversation too long.</local-command-stderr>"}}),
            ],
        );
        let r_ue = inspect_claude(&p_user_err, Some("ue"), now, None, false);
        assert!(!r_ue.main_turn_busy, "user local-command-stderr must end pending /compact");
        assert!(r_ue.main_turn_idle_confirmed);

        // 2) type=system, subtype=local_command top-level content <local-command-stderr> ends pending /compact
        let p_sys_err = write_jsonl(
            tmp.path(),
            "compact-system-stderr.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/compact</command-name>"}}),
                json!({"type": "system", "subtype": "local_command", "content": "<local-command-stderr>Error: compaction failed</local-command-stderr>"}),
            ],
        );
        let r_se = inspect_claude(&p_sys_err, Some("se"), now, None, false);
        assert!(!r_se.main_turn_busy, "system local_command stderr must end pending /compact");
        assert!(r_se.main_turn_idle_confirmed);

        // 3) type=system, subtype=local_command <local-command-stdout> also ends pending /compact
        let p_sys_out = write_jsonl(
            tmp.path(),
            "compact-system-stdout.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "<command-name>/compact</command-name>"}}),
                json!({"type": "system", "subtype": "local_command", "content": "<local-command-stdout>Compacted.</local-command-stdout>"}),
            ],
        );
        let r_so = inspect_claude(&p_sys_out, Some("so"), now, None, false);
        assert!(!r_so.main_turn_busy);
        assert!(r_so.main_turn_idle_confirmed);

        // 4) When NO /compact is pending, local-command-stderr does NOT flip busy turn to idle
        let p_no_compact = write_jsonl(
            tmp.path(),
            "no-compact-stderr.jsonl",
            &[
                json!({"type": "user", "message": {"role": "user", "content": "real user prompt"}}),
                json!({"type": "system", "subtype": "local_command", "content": "<local-command-stderr>unrelated warning</local-command-stderr>"}),
            ],
        );
        let r_nc = inspect_claude(&p_no_compact, Some("nc"), now, None, false);
        assert!(r_nc.main_turn_busy, "local-command-stderr without pending /compact must not clear busy");
        assert!(!r_nc.main_turn_idle_confirmed);
    }

    #[test]
    fn c1382_p1_2_read_watch_self_report_real_format_pid_heartbeat_and_ext() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path();
        let watch_dir = proj.join("work/runtime/mail-watch/agy1");
        let ext_dir = proj.join("work/runtime/ext-inbox/agy1");
        std::fs::create_dir_all(&watch_dir).unwrap();
        std::fs::create_dir_all(&ext_dir).unwrap();

        let my_pid = std::process::id();
        let proc_root = Path::new("/proc");
        let empty_snap = super::super::proc_scan::ProcSnapshot::default();
        let env = HashMap::new();
        // 2026-12-24T08:25:29.247Z in epoch ms
        let hb_iso = "2026-12-24T08:25:29.247Z";
        let hb_ms = parse_iso_or_epoch_ms(&json!(hb_iso)).expect("ISO-8601 must parse");
        let now_fresh = hb_ms + 5_000;
        let now_stale = hb_ms + WATCH_HEARTBEAT_STALE_MS + 5_000;

        // 1) Real watch.state.json format (no `idle`, no `heartbeatAtMs`) -> armed + self_idle=Some(true)
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!(
                r#"{{"pid":{my_pid},"ppid":1,"armedAt":"2026-12-24T08:00:00.000Z","heartbeatAt":"{hb_iso}","cursor":709,"state":"armed"}}"#
            ),
        )
        .unwrap();
        let r_real = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert!(r_real.watch_armed);
        assert_eq!(r_real.watch_self_idle, Some(true));
        assert!(r_real.watch_idle_exact);

        // 2) Stale heartbeat -> NOT armed
        let r_stale = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_stale);
        assert!(!r_stale.watch_armed);
        assert_eq!(r_stale.watch_self_idle, None);

        // 3) idle.json overrides armed
        std::fs::write(watch_dir.join("idle.json"), r#"{"idle":false}"#).unwrap();
        let r_idle_false = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert!(r_idle_false.watch_armed);
        assert_eq!(r_idle_false.watch_self_idle, Some(false));
        std::fs::remove_file(watch_dir.join("idle.json")).unwrap();

        // 4) watch_dir/ext.log agent_start -> watch_self_idle=Some(false), then agent_end -> Some(true)
        std::fs::write(watch_dir.join("ext.log"), "{\"ev\":\"agent_start\"}\n").unwrap();
        let r_ext_busy = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_ext_busy.watch_self_idle, Some(false));
        std::fs::write(
            watch_dir.join("ext.log"),
            "{\"ev\":\"agent_start\"}\n{\"ev\":\"agent_end\"}\n",
        )
        .unwrap();
        let r_ext_end = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_ext_end.watch_self_idle, Some(true));
        std::fs::remove_file(watch_dir.join("ext.log")).unwrap();

        // 4b) ext_dir/ext.log agent_start -> ext_busy=Some(true), agent_end -> ext_busy=Some(false)
        std::fs::write(ext_dir.join("ext.log"), "{\"ev\":\"agent_start\"}\n").unwrap();
        let r_extdir_busy = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_extdir_busy.ext_busy, Some(true));
        std::fs::write(ext_dir.join("ext.log"), "{\"ev\":\"agent_end\"}\n").unwrap();
        let r_extdir_end = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_extdir_end.ext_busy, Some(false));

        // 5) ext.state.json checks PID liveness
        std::fs::write(
            ext_dir.join("ext.state.json"),
            format!(r#"{{"pid":{my_pid},"busy":true}}"#),
        )
        .unwrap();
        let r_ext_live = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_ext_live.ext_busy, Some(true));
        std::fs::write(
            ext_dir.join("ext.state.json"),
            r#"{"pid":99999999,"busy":true}"#,
        )
        .unwrap();
        let r_ext_dead = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert_eq!(r_ext_dead.ext_busy, None);

        // 6) Dead watch PID -> NOT armed
        std::fs::write(
            watch_dir.join("watch.state.json"),
            format!(r#"{{"pid":99999999,"heartbeatAt":"{hb_iso}","state":"armed"}}"#),
        )
        .unwrap();
        let r_dead = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert!(!r_dead.watch_armed);
        assert_eq!(r_dead.watch_self_idle, None);

        // 7) Legacy state.json without watch.state.json is ignored
        std::fs::remove_file(watch_dir.join("watch.state.json")).unwrap();
        std::fs::write(
            watch_dir.join("state.json"),
            format!(r#"{{"pid":{my_pid},"heartbeatAt":"{hb_iso}","state":"armed"}}"#),
        )
        .unwrap();
        let r_legacy = read_watch_self_report(Some(proj), "agy1", &env, proc_root, &empty_snap, now_fresh);
        assert!(!r_legacy.watch_armed);
    }

    #[test]
    fn c1382_p1_2_agy_gate4_and_subagent_main_turn_idle_confirmed() {
        let tmp = tempfile::tempdir().unwrap();
        let now = 2_000_000_000_000i64;
        let watch_idle = WatchSelfReport {
            watch_armed: true,
            watch_idle_exact: true,
            watch_self_idle: Some(true),
            ext_busy: Some(false),
        };

        // 1) User prompt with no final MODEL reply -> watch_denoise_candidate=false, NEVER forces busy
        let p_thinking = write_jsonl(
            tmp.path(),
            "agy-thinking.jsonl",
            &[json!({"source": "USER", "type": "USER_INPUT", "content": "please analyze"})],
        );
        let r_think = inspect_agy(&p_thinking, &watch_idle, now, None);
        assert!(!r_think.watch_denoise_candidate);
        assert!(!r_think.positive_idle_evidence);
        assert!(!r_think.main_turn_busy, "Gate #4 must never force main_turn_busy");

        // 2) MODEL PLANNER_RESPONSE DONE with tool_calls -> watch_denoise_candidate=false
        let p_tools = write_jsonl(
            tmp.path(),
            "agy-tools.jsonl",
            &[json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": [{"name": "run_cmd"}]})],
        );
        let r_tools = inspect_agy(&p_tools, &watch_idle, now, None);
        assert!(!r_tools.watch_denoise_candidate);
        assert!(!r_tools.positive_idle_evidence);
        assert!(!r_tools.main_turn_busy);

        // 3) Stage 185 I-515: omp uses its own Gate #4 (`omp_last_main_record_is_final_reply`)
        let p_omp_done = write_jsonl(
            tmp.path(),
            "omp-done.jsonl",
            &[json!({"type": "message", "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": "waiting"}]}})],
        );
        let r_omp = inspect_agy_or_omp("omp", &p_omp_done, &watch_idle, now, None);
        assert!(r_omp.watch_denoise_candidate, "omp final assistant reply should denoise watch");
        let p_omp_tool = write_jsonl(
            tmp.path(),
            "omp-tool.jsonl",
            &[json!({"type": "message", "message": {"role": "assistant", "stopReason": "toolUse", "content": [{"type": "toolCall", "name": "bash"}]}})],
        );
        assert!(!inspect_agy_or_omp("omp", &p_omp_tool, &watch_idle, now, None).watch_denoise_candidate);

        // 4) agy with running subagent: main_turn_idle_confirmed requires BOTH subagent > 0 AND Gate #4
        let u1 = "11111111-2222-3333-4444-555555555555";
        let p_sub_no_reply = write_jsonl(
            tmp.path(),
            "agy-sub-no-reply.jsonl",
            &[json!({"type": "GENERIC", "content": format!("Created the following subagent: {{\"conversationId\": \"{u1}\"}}")})],
        );
        let r_sub_no = inspect_agy(&p_sub_no_reply, &watch_idle, now, None);
        assert_eq!(r_sub_no.running_native_subagents, 1);
        assert!(!r_sub_no.main_turn_idle_confirmed);

        let p_sub_with_reply = write_jsonl(
            tmp.path(),
            "agy-sub-with-reply.jsonl",
            &[
                json!({"type": "GENERIC", "content": format!("Created the following subagent: {{\"conversationId\": \"{u1}\"}}")}),
                json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "spawned subagent"}),
            ],
        );
        let r_sub_yes = inspect_agy(&p_sub_with_reply, &watch_idle, now, None);
        assert_eq!(r_sub_yes.running_native_subagents, 1);
        assert!(r_sub_yes.main_turn_idle_confirmed);
        assert!(!r_sub_yes.watch_denoise_candidate);
    }

    #[test]
    fn i515_finds_omp_and_pi_transcripts_and_checks_final_reply() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let omp_sess = home.join(".omp/agent/sessions/proj");
        let pi_sess = home.join(".pi/agent/sessions/proj");
        std::fs::create_dir_all(&omp_sess).unwrap();
        std::fs::create_dir_all(&pi_sess).unwrap();
        let omp_file = omp_sess.join("2026-12-24_ses123.jsonl");
        let pi_file = pi_sess.join("pi456.jsonl");
        std::fs::write(&omp_file, "{}\n").unwrap();
        std::fs::write(&pi_file, "{}\n").unwrap();
        assert_eq!(find_transcript_path("omp", "ses123", home, &[]).as_deref(), Some(omp_file.as_path()));
        assert_eq!(find_transcript_path("pi", "pi456", home, &[]).as_deref(), Some(pi_file.as_path()));

        assert!(omp_last_main_record_is_final_reply(&[json!({
            "type": "message",
            "message": { "role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": "done"}] }
        })]));
        assert!(!omp_last_main_record_is_final_reply(&[json!({
            "type": "message",
            "message": { "role": "assistant", "stopReason": "toolUse", "content": [{"type": "toolCall", "name": "bash"}] }
        })]));
    }

    #[test]
    fn i525_codex_active_child_subagent_rollout_marks_parent_busy() {
        let dir = tempfile::tempdir().unwrap();
        let sess = dir.path().join("sessions/2026/12/25");
        std::fs::create_dir_all(&sess).unwrap();
        let main_path = write_jsonl(
            &sess,
            "rollout-main.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "main-thread-1"}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "t1"}}),
                json!({"type": "event_msg", "payload": {"type": "task_complete", "turn_id": "t1"}}),
            ],
        );
        let _child_path = write_jsonl(
            &sess,
            "rollout-child-1.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "child-1", "source": {"subagent": {"thread_spawn": {"parent_thread_id": "main-thread-1"}}}}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "ct1"}}),
            ],
        );
        let far_future = 2_000_000_000_000i64;
        let insp = inspect_codex(&main_path, Some("main-thread-1"), far_future, None);
        assert_eq!(insp.running_native_subagents, 0, "stale far-future child must expire: {insp:?}");
        let fresh_now = std::fs::metadata(&main_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap()
            + 5_000;
        let insp_active = inspect_codex(&main_path, Some("main-thread-1"), fresh_now, None);
        assert_eq!(insp_active.running_native_subagents, 1, "active child rollout within 10m must mark parent busy: {insp_active:?}");
        assert!(!insp_active.positive_idle_evidence);
    }

    #[test]
    fn c1602_i525_codex_20kb_header_and_100_files_and_stale_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let sess = dir.path().join("sessions/2026/12/25");
        std::fs::create_dir_all(&sess).unwrap();
        let pad = "p".repeat(20 * 1024);
        for i in 0..105 {
            let _ = write_jsonl(
                &sess,
                &format!("rollout-noise-{i:03}.jsonl"),
                &[json!({"type": "session_meta", "payload": {"id": format!("noise-{i}"), "base_instructions": pad}})],
            );
        }
        let main_path = write_jsonl(
            &sess,
            "rollout-main-20k.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "main-20k", "base_instructions": pad}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "t1"}}),
                json!({"type": "event_msg", "payload": {"type": "task_complete", "turn_id": "t1"}}),
            ],
        );
        let child_path = write_jsonl(
            &sess,
            "rollout-child-20k.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "child-20k", "base_instructions": pad, "source": {"subagent": {"thread_spawn": {"parent_thread_id": "main-20k"}}}}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "ct1"}}),
            ],
        );
        let mtime_ms = std::fs::metadata(&child_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap();
        let active = inspect_codex(&main_path, Some("main-20k"), mtime_ms + 5_000, None);
        assert_eq!(active.running_native_subagents, 1, "20KB header child in >100-file dir must be found: {active:?}");
        assert!(!active.positive_idle_evidence);
        let stale = inspect_codex(&main_path, Some("main-20k"), mtime_ms + CODEX_SUBAGENT_STALE_MS + 60_000, None);
        assert_eq!(stale.running_native_subagents, 0, "dead child past 10m cutoff must expire: {stale:?}");
        assert!(stale.positive_idle_evidence);
    }

    #[test]
    fn i525_codex_completed_child_subagent_rollout_allows_idle() {
        let dir = tempfile::tempdir().unwrap();
        let sess = dir.path().join("sessions/2026/12/25");
        std::fs::create_dir_all(&sess).unwrap();
        let main_path = write_jsonl(
            &sess,
            "rollout-main.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "main-thread-2"}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "t1"}}),
                json!({"type": "event_msg", "payload": {"type": "spawn_agent", "call_id": "child-2"}}),
                json!({"type": "event_msg", "payload": {"type": "task_complete", "turn_id": "t1"}}),
            ],
        );
        let _child_path = write_jsonl(
            &sess,
            "rollout-child-2.jsonl",
            &[
                json!({"type": "session_meta", "payload": {"id": "child-2", "source": {"subagent": {"thread_spawn": {"parent_thread_id": "main-thread-2"}}}}}),
                json!({"type": "event_msg", "payload": {"type": "task_started", "turn_id": "ct1"}}),
                json!({"type": "event_msg", "payload": {"type": "task_complete", "turn_id": "ct1"}}),
            ],
        );
        let far_future = 2_000_000_000_000i64;
        let insp = inspect_codex(&main_path, Some("main-thread-2"), far_future, None);
        assert_eq!(insp.running_native_subagents, 0, "completed quiet child rollout must clear open subagent: {insp:?}");
        assert!(insp.positive_idle_evidence);
    }

    #[test]
    fn i585_subcli_owner_matches_parent_name_only_when_present_and_falls_back_for_legacy() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("work/subcli/jobs");
        let job_named = jobs.join("job-named");
        std::fs::create_dir_all(&job_named).unwrap();
        std::fs::write(
            job_named.join("meta.json"),
            serde_json::to_string(&json!({
                "status": "running",
                "parentName": "supervisor",
                "parentRole": "supervisor",
                "parent": "supervisor"
            }))
            .unwrap(),
        )
        .unwrap();

        let proc_root = dir.path().join("proc-missing");
        let snap = super::super::proc_scan::ProcSnapshot::default();
        assert_eq!(
            count_running_subcli_jobs(dir.path(), Some("supervisor"), Some("supervisor"), &proc_root, &snap),
            1
        );
        assert_eq!(
            count_running_subcli_jobs(dir.path(), Some("supervisor2"), Some("supervisor"), &proc_root, &snap),
            0,
            "supervisor2 must NOT inherit supervisor's running subcli job when parentName is present"
        );

        // Legacy job without parentName falls back to parentRole
        let job_legacy = jobs.join("job-legacy");
        std::fs::create_dir_all(&job_legacy).unwrap();
        std::fs::write(
            job_legacy.join("meta.json"),
            serde_json::to_string(&json!({
                "status": "running",
                "parentRole": "supervisor"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            count_running_subcli_jobs(dir.path(), Some("supervisor2"), Some("supervisor"), &proc_root, &snap),
            1
        );
    }
}
