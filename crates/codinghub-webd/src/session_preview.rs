use crate::auth::json_resp;
use crate::guards::decode_uri_component;
use crate::static_dist::RespBody;
use http::{Method, Response, StatusCode};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PREVIEW_CHARS: usize = 120;
pub const MAX_PREVIEW_IDS: usize = 50;
pub const SESSION_STORAGE_CACHE_TTL_MS: u64 = 15_000;
pub const SESSION_STORAGE_CACHE_MAX: usize = 500;
const CHUNK_BYTES: usize = 64 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const KNOWN_ENGINES: &[&str] = &["claude", "codex", "agy", "pi", "omp", "kimi"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewError { pub code: &'static str, pub status: StatusCode, pub message: String }
impl PreviewError {
    fn invalid_id(msg: impl Into<String>) -> Self { Self { code: "invalid_session_id", status: StatusCode::BAD_REQUEST, message: msg.into() } }
    fn forbidden(msg: impl Into<String>) -> Self { Self { code: "forbidden_path", status: StatusCode::FORBIDDEN, message: msg.into() } }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewId { pub agent: Option<String>, pub id: String, pub raw: String }

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionPreview { pub first_line: String, pub last_line: String }

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionStoragePayload { pub display_label: Option<String>, pub bytes: Option<u64>, pub db_bytes: Option<u64>, pub jsonl_bytes: Option<u64>, pub rss_mb: Option<u64> }

struct CacheEntry { expires_at_ms: u64, payload: SessionStoragePayload }

pub struct SessionStorageCache { entries: HashMap<String, CacheEntry>, order: VecDeque<String>, ttl_ms: u64, max_entries: usize }
impl Default for SessionStorageCache { fn default() -> Self { Self::new() } }
impl SessionStorageCache {
    pub fn new() -> Self { Self::with_limits(SESSION_STORAGE_CACHE_TTL_MS, SESSION_STORAGE_CACHE_MAX) }
    pub fn with_limits(ttl_ms: u64, max_entries: usize) -> Self {
        Self { entries: HashMap::new(), order: VecDeque::new(), ttl_ms, max_entries }
    }
    pub fn get(&mut self, key: &str, now_ms: u64) -> Option<SessionStoragePayload> {
        if let Some(e) = self.entries.get(key)
            && e.expires_at_ms > now_ms
        {
            return Some(e.payload.clone());
        }
        self.remove(key);
        None
    }
    pub fn insert(&mut self, key: String, payload: SessionStoragePayload, now_ms: u64) {
        self.remove(&key);
        if self.max_entries == 0 { return; }
        while self.entries.len() >= self.max_entries {
            match self.order.pop_front() { Some(oldest) => { self.entries.remove(&oldest); } None => break }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, CacheEntry { expires_at_ms: now_ms.saturating_add(self.ttl_ms), payload });
    }
    fn remove(&mut self, key: &str) {
        if self.entries.remove(key).is_some() { self.order.retain(|k| k != key); }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn is_valid_agent(s: &str) -> bool {
    !s.is_empty() && s.len() <= 24 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_session_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s != "." && s != ".."
        && !s.contains("..") && !s.contains('/') && !s.contains('\\') && !s.contains('\0')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

pub fn validate_session_preview_id(raw: &str) -> Result<PreviewId, PreviewError> {
    if raw.contains('\0') { return Err(PreviewError::invalid_id("session id 非法")); }
    let (agent, session_id) = match raw.find(':') {
        Some(idx) => {
            let a = &raw[..idx];
            let sep = if raw[idx..].starts_with("::") { 2 } else { 1 };
            if !is_valid_agent(a) { return Err(PreviewError::invalid_id("agent 非法：仅允许 [A-Za-z0-9_-]{1,24}")); }
            (Some(a.to_string()), &raw[idx + sep..])
        }
        None => (None, raw),
    };
    if !is_valid_session_id(session_id) { return Err(PreviewError::invalid_id("session id 非法")); }
    Ok(PreviewId { agent, id: session_id.to_string(), raw: raw.to_string() })
}

pub fn parse_session_preview_ids_param(raw_values: &[String]) -> Result<Vec<PreviewId>, PreviewError> {
    let entries: Vec<&str> = raw_values.iter().flat_map(|v| v.split(',')).map(str::trim).filter(|s| !s.is_empty()).collect();
    if entries.len() > MAX_PREVIEW_IDS { return Err(PreviewError::invalid_id(format!("ids 最多允许 {MAX_PREVIEW_IDS} 个"))); }
    entries.into_iter().map(validate_session_preview_id).collect()
}

fn decode_query_component(raw: &str) -> Option<String> {
    if raw.contains('+') { decode_uri_component(&raw.replace('+', " ")) } else { decode_uri_component(raw) }
}

fn parse_query_params(raw_uri: &str) -> Vec<(String, String)> {
    let Some((_, q)) = raw_uri.split_once('?') else { return Vec::new() };
    q.split('#').next().unwrap_or(q).split('&').filter(|p| !p.is_empty()).filter_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let (dk, dv) = (decode_query_component(k)?, decode_query_component(v)?);
        (!dk.is_empty()).then_some((dk, dv))
    }).collect()
}

pub fn truncate_preview_text(text: &str, max_chars: usize) -> String {
    let limit = max_chars.max(1);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= limit { return collapsed; }
    if limit == 1 { return "…".to_string(); }
    let mut out: String = collapsed.chars().take(limit - 1).collect(); out.push('…'); out
}

fn is_allowed_role(role: &str) -> bool { matches!(role, "user" | "assistant" | "model" | "human") }

fn is_skipped_item(item: &Value) -> bool {
    let Some(obj) = item.as_object() else { return false };
    let t = obj.get("type").or_else(|| obj.get("role")).and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    matches!(t.as_str(), "thinking" | "reasoning" | "redacted_thinking" | "tool_use" | "toolcall"
        | "function_call" | "tool_result" | "toolresult" | "function_call_output" | "custom_tool_call" | "tool")
}

fn is_blocked_type(t: &str) -> bool {
    ["tool", "session", "summary", "compact", "thinking", "reasoning", "status", "meta"].iter().any(|k| t.contains(k))
}

fn collect_texts(content: &Value, out: &mut Vec<String>) {
    match content {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => for item in arr { if !is_skipped_item(item) { collect_texts(item, out); } },
        Value::Object(obj) if !is_skipped_item(content) => {
            if let Some(s) = obj.get("text").and_then(Value::as_str) { out.push(s.to_string()); }
            else if let Some(c) = obj.get("content") { collect_texts(c, out); }
            else if let Some(parts) = obj.get("parts").filter(|v| v.is_array()) { collect_texts(parts, out); }
            else if let Some(msg) = obj.get("message") { collect_texts(msg, out); }
        }
        _ => {}
    }
}

fn collect_fields(obj: &Map<String, Value>, keys: &[&str], out: &mut Vec<String>) {
    for &k in keys { if let Some(v) = obj.get(k).filter(|v| !v.is_null()) { collect_texts(v, out); return; } }
}

fn join_parts(parts: Vec<String>) -> Vec<String> { if parts.is_empty() { Vec::new() } else { vec![parts.join("\n")] } }

fn strip_agy_envelope(text: &str) -> String {
    let open = "<USER_REQUEST>";
    if let (Some(after), Some(end)) = (text.strip_prefix(open), text.rfind("</USER_REQUEST>"))
        && end >= open.len()
    {
        let s = &after[..end - open.len()];
        return s.strip_prefix('\n').unwrap_or(s).strip_suffix('\n').unwrap_or(s).to_string();
    }
    text.to_string()
}

fn extract_payload(payload: &Map<String, Value>, check_conv: bool) -> Vec<String> {
    let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let role = payload.get("role").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let mut parts = Vec::new();
    if ptype == "message" && (role.is_empty() || is_allowed_role(&role)) {
        collect_fields(payload, &["content", "message", "text"], &mut parts);
    } else if (matches!(ptype.as_str(), "user_message" | "agent_message" | "assistant_message") || ptype.is_empty())
        && (!check_conv || role.is_empty() || is_allowed_role(&role))
    { collect_fields(payload, &["message", "content", "text"], &mut parts); }
    join_parts(parts)
}

fn extract_texts_from_record(rec: &Value) -> Vec<String> {
    if let Some(arr) = rec.as_array() { return arr.iter().flat_map(extract_texts_from_record).collect(); }
    let Some(obj) = rec.as_object() else { return Vec::new() };
    let rec_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
    let type_lower = rec_type.to_ascii_lowercase();
    let top_role = obj.get("role").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    let mut parts = Vec::new();
    match rec_type {
        "USER_INPUT" => {
            collect_fields(obj, &["content", "text", "parts"], &mut parts);
            return if parts.is_empty() { Vec::new() } else { vec![strip_agy_envelope(&parts.join("\n"))] };
        }
        "PLANNER_RESPONSE" => { collect_fields(obj, &["content", "text", "parts"], &mut parts); return join_parts(parts); }
        "GENERIC" | "SYSTEM_MESSAGE" => return Vec::new(),
        "event_msg" | "response_item" => if let Some(p) = obj.get("payload").and_then(Value::as_object) { return extract_payload(p, false); },
        "context.append_message" => if let Some(m) = obj.get("message").and_then(Value::as_object) {
            if is_allowed_role(&m.get("role").and_then(Value::as_str).unwrap_or("user").to_ascii_lowercase()) {
                collect_fields(m, &["content", "text", "parts"], &mut parts);
            }
            return join_parts(parts);
        },
        _ => {}
    }
    if let Some(m) = obj.get("message").and_then(Value::as_object)
        && (is_allowed_role(&m.get("role").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase()) || is_allowed_role(&type_lower))
    {
        collect_fields(m, &["content", "text", "parts", "message"], &mut parts);
        return join_parts(parts);
    }
    if let Some(s) = obj.get("message").and_then(Value::as_str)
        && is_allowed_role(if !top_role.is_empty() { &top_role } else { &type_lower })
    {
        return vec![s.to_string()];
    }
    if rec_type == "user" || rec_type == "assistant" {
        collect_fields(obj, &["content", "text", "parts", "message"], &mut parts);
        return join_parts(parts);
    }
    if is_allowed_role(&top_role) {
        let keys: &[&str] = if obj.contains_key("content") || obj.contains_key("text") || obj.contains_key("parts") { &["content", "text", "parts"] } else { &["message"] };
        collect_fields(obj, keys, &mut parts);
        return join_parts(parts);
    }
    if rec_type == "message" {
        if top_role.is_empty() || is_allowed_role(&top_role) { collect_fields(obj, &["content", "text", "parts", "message"], &mut parts); }
        return join_parts(parts);
    }
    if let Some(p) = obj.get("payload").and_then(Value::as_object) {
        let res = extract_payload(p, true);
        if !res.is_empty() { return res; }
    }
    if !matches!(top_role.as_str(), "system" | "tool" | "developer" | "function") && !is_blocked_type(&type_lower) {
        if let Some(s) = obj.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) { parts.push(s.to_string()); }
        else if obj.get("content").is_some_and(Value::is_array) || obj.get("parts").is_some_and(Value::is_array) { collect_fields(obj, &["content", "parts"], &mut parts); }
        else if let Some(s) = obj.get("text").and_then(Value::as_str) { parts.push(s.to_string()); }
        else if type_lower.is_empty() && let Some(s) = obj.get("message").and_then(Value::as_str) { parts.push(s.to_string()); }
        return join_parts(parts);
    }
    Vec::new()
}

pub fn extract_preview_from_jsonl(file_path: &Path, max_chars: usize) -> SessionPreview {
    let Ok(mut file) = fs::File::open(file_path) else { return SessionPreview::default() };
    let limit = max_chars.max(1);
    let (mut first_line, mut last_line, mut text_count) = (None::<String>, None::<String>, 0usize);
    let mut process_line = |raw: &[u8]| {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() { return; }
        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else { return };
        let texts = match parsed { Value::String(s) => vec![s], other => extract_texts_from_record(&other) };
        for t in texts {
            let preview = truncate_preview_text(&t, limit);
            if preview.is_empty() { continue; }
            if first_line.is_none() { first_line = Some(preview.clone()); }
            last_line = Some(preview);
            text_count += 1;
        }
    };
    let (mut buf, mut pending) = (vec![0u8; CHUNK_BYTES], Vec::<u8>::new());
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                let mut start = 0;
                while let Some(rel) = pending[start..].iter().position(|&b| b == b'\n') {
                    process_line(&pending[start..start + rel]);
                    start += rel + 1;
                }
                if start > 0 { pending.drain(..start); }
                if pending.len() > MAX_LINE_BYTES { process_line(&pending); pending.clear(); }
            }
            Err(_) => break,
        }
    }
    if !pending.is_empty() { process_line(&pending); }
    SessionPreview {
        first_line: first_line.unwrap_or_default(),
        last_line: if text_count > 1 { last_line.unwrap_or_default() } else { String::new() },
    }
}

fn normalize_engine(agent: &str) -> String {
    match agent.to_ascii_lowercase().as_str() {
        "claude-code" | "claudecode" => "claude".into(),
        "antigravity" | "antigravity-cli" => "agy".into(),
        "kimi-code" => "kimi".into(),
        other => other.into(),
    }
}

fn engine_roots(home_dir: &Path, engine: &str) -> Vec<PathBuf> {
    match engine {
        "claude" => vec![home_dir.join(".claude/projects")],
        "codex" => vec![home_dir.join(".codex/sessions")],
        "agy" => vec![home_dir.join(".gemini/antigravity-cli/brain")],
        "pi" => vec![home_dir.join(".pi/agent/sessions")],
        "omp" => vec![home_dir.join(".omp/agent/sessions")],
        "kimi" => vec![home_dir.join(".kimi/sessions"), home_dir.join(".kimi-code/sessions")],
        _ => Vec::new(),
    }
}

fn collect_candidate_files<F: Fn(&Path, &str) -> bool>(root: &Path, max_depth: usize, match_fn: F) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !fs::metadata(root).is_ok_and(|m| m.is_dir()) { return out; }
    let (mut visited, mut stack) = (HashSet::new(), vec![(root.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = stack.pop() {
        let Ok(real_dir) = fs::canonicalize(&dir) else { continue };
        if !visited.insert(real_dir) { continue; }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let (full, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                match fs::metadata(&full) {
                    Ok(m) if m.is_dir() && depth < max_depth => stack.push((full, depth + 1)),
                    Ok(m) if m.is_file() && match_fn(&full, &name) => out.push(full),
                    Err(_) if name.ends_with(".jsonl") && match_fn(&full, &name) => out.push(full),
                    _ => {}
                }
            } else if ft.is_dir() && depth < max_depth { stack.push((full, depth + 1)); }
            else if ft.is_file() && match_fn(&full, &name) { out.push(full); }
        }
    }
    out
}

fn locate_candidates(engine: &str, session_id: &str, home_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    for root in engine_roots(home_dir, engine) {
        if engine == "agy" {
            for name in ["transcript.jsonl", "transcript_full.jsonl"] {
                let candidate = root.join(session_id).join(".system_generated/logs").join(name);
                if fs::symlink_metadata(&candidate).is_ok() { out.push((candidate, root.clone())); }
            }
            continue;
        }
        let max_depth = if engine == "claude" { 3 } else { 6 };
        let claude_name = format!("{session_id}.jsonl");
        let files = collect_candidate_files(&root, max_depth, |full, name| {
            if engine == "claude" { name == claude_name }
            else { name.ends_with(".jsonl") && (name.contains(session_id) || full.to_string_lossy().contains(session_id)) }
        });
        out.extend(files.into_iter().map(|c| (c, root.clone())));
    }
    out
}

fn select_validated_candidate(candidates: Vec<(PathBuf, PathBuf)>) -> Result<Option<PathBuf>, PreviewError> {
    let mut validated: Vec<(PathBuf, u64)> = Vec::new();
    for (candidate, root) in candidates {
        let Ok(meta) = fs::symlink_metadata(&candidate) else { continue };
        if meta.file_type().is_symlink() { return Err(PreviewError::forbidden("会话文件为软链，已拒绝读取")); }
        if !meta.is_file() { continue; }
        let (Ok(root_real), Ok(real)) = (fs::canonicalize(&root), fs::canonicalize(&candidate)) else { continue };
        let Some(parent) = candidate.parent() else { continue };
        let Ok(dir_real) = fs::canonicalize(parent) else { continue };
        if !real.starts_with(&root_real) || real == root_real || !dir_real.starts_with(&root_real) {
            return Err(PreviewError::forbidden("会话文件路径越界，已拒绝读取"));
        }
        let mtime_ms = fs::metadata(&real).and_then(|m| m.modified()).ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
        validated.push((real, mtime_ms));
    }
    validated.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(validated.into_iter().next().map(|(p, _)| p))
}

pub fn read_session_preview(agent: Option<&str>, id: &str, home_dir: &Path, max_chars: usize) -> Result<SessionPreview, PreviewError> {
    if !is_valid_session_id(id) { return Err(PreviewError::invalid_id("session id 非法")); }
    let file_real = match agent {
        Some(a) => {
            if !is_valid_agent(a) { return Err(PreviewError::invalid_id("agent 非法：仅允许 [A-Za-z0-9_-]{1,24}")); }
            let engine = normalize_engine(a);
            if KNOWN_ENGINES.contains(&engine.as_str()) { select_validated_candidate(locate_candidates(&engine, id, home_dir))? } else { None }
        }
        None => {
            let mut found = None;
            for &engine in KNOWN_ENGINES {
                if let Some(p) = select_validated_candidate(locate_candidates(engine, id, home_dir))? { found = Some(p); break; }
            }
            found
        }
    };
    Ok(file_real.map(|p| extract_preview_from_jsonl(&p, max_chars)).unwrap_or_default())
}

pub fn read_session_previews(items: &[PreviewId], home_dir: &Path, max_chars: usize) -> Result<Map<String, Value>, PreviewError> {
    let mut previews = Map::new();
    for item in items {
        let p = read_session_preview(item.agent.as_deref(), &item.id, home_dir, max_chars)?;
        let entry = json!({ "firstLine": p.first_line, "lastLine": p.last_line });
        previews.insert(item.raw.clone(), entry.clone());
        if item.raw != item.id { previews.insert(item.id.clone(), entry); }
    }
    Ok(previews)
}

fn format_mb_label(bytes: u64) -> String { format!("{:.1} MB", bytes as f64 / 1024.0 / 1024.0) }
fn safe_file_size(path: &Path) -> Option<u64> {
    let meta = fs::symlink_metadata(path).ok()?;
    (!meta.file_type().is_symlink() && meta.is_file()).then_some(meta.len())
}

fn read_pid_rss_mb(pid: u32, proc_root: &Path) -> Option<u64> {
    let status = fs::read_to_string(proc_root.join(pid.to_string()).join("status")).ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("State:") { if rest.trim_start().starts_with('Z') { return None; } }
        else if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some((kb + 512) / 1024);
        }
    }
    None
}

pub fn measure_session_storage(engine_raw: &str, native_id: &str, fg_pid: Option<u32>, home_dir: &Path, proc_root: &Path) -> SessionStoragePayload {
    let engine = normalize_engine(engine_raw);
    if engine == "zcode" {
        let rss_mb = fg_pid.and_then(|p| read_pid_rss_mb(p, proc_root));
        return SessionStoragePayload { display_label: rss_mb.map(|m| format!("RSS {m} MB")), rss_mb, ..Default::default() };
    }
    if native_id == "?" || native_id == "—" { return SessionStoragePayload::default(); }
    if engine == "agy" {
        let root = home_dir.join(".gemini/antigravity-cli");
        let db_path = root.join("conversations").join(format!("{native_id}.db"));
        let db_bytes = safe_file_size(&db_path).map(|s| s + safe_file_size(&root.join("conversations").join(format!("{native_id}.db-wal"))).unwrap_or(0));
        let jsonl_bytes = safe_file_size(&root.join("brain").join(native_id).join(".system_generated/logs/transcript_full.jsonl"));
        let mut parts = Vec::new();
        if let Some(j) = jsonl_bytes { parts.push(format_mb_label(j)); }
        if let Some(d) = db_bytes { parts.push(format!("DB {}", format_mb_label(d))); }
        let bytes = match (db_bytes, jsonl_bytes) { (Some(d), Some(j)) => Some(d + j), (d, j) => d.or(j) };
        return SessionStoragePayload { display_label: (!parts.is_empty()).then(|| parts.join(" / ")), bytes, db_bytes, jsonl_bytes, rss_mb: None };
    }
    if matches!(engine.as_str(), "claude" | "codex" | "pi" | "omp" | "kimi") {
        let jsonl_bytes = select_validated_candidate(locate_candidates(&engine, native_id, home_dir)).ok().flatten().as_deref().and_then(safe_file_size);
        return SessionStoragePayload { display_label: jsonl_bytes.map(format_mb_label), bytes: jsonl_bytes, db_bytes: None, jsonl_bytes, rss_mb: None };
    }
    SessionStoragePayload::default()
}

pub fn handle_session_preview_request(method: &Method, raw_uri: &str, home_dir: &Path) -> Response<RespBody> {
    if *method != Method::GET { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "ok": false, "code": "method_not_allowed", "error": "仅支持 GET" }), &[]); }
    let raw_ids: Vec<String> = parse_query_params(raw_uri).into_iter().filter_map(|(k, v)| (k == "ids").then_some(v)).collect();
    let items = match parse_session_preview_ids_param(&raw_ids) {
        Ok(items) => items,
        Err(e) => return json_resp(e.status, json!({ "ok": false, "code": e.code, "error": e.message }), &[]),
    };
    if items.is_empty() { return json_resp(StatusCode::OK, json!({ "ok": true, "previews": {} }), &[]); }
    match read_session_previews(&items, home_dir, MAX_PREVIEW_CHARS) {
        Ok(previews) => json_resp(StatusCode::OK, json!({ "ok": true, "previews": previews }), &[]),
        Err(e) => json_resp(e.status, json!({ "ok": false, "code": e.code, "error": e.message }), &[]),
    }
}

pub fn handle_session_storage_request(method: &Method, raw_uri: &str, home_dir: &Path, proc_root: &Path, cache: &mut SessionStorageCache) -> Response<RespBody> {
    if *method != Method::GET { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "ok": false, "code": "method_not_allowed", "error": "仅支持 GET" }), &[]); }
    let params = parse_query_params(raw_uri);
    let get = |name: &str| params.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    let engine = get("engine").unwrap_or("");
    if !is_valid_agent(engine) { return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "code": "invalid_engine", "error": "engine 非法" }), &[]); }
    let native_id = get("nativeId").unwrap_or("");
    if !is_valid_session_id(native_id) { return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "code": "invalid_native_id", "error": "nativeId 非法" }), &[]); }
    let fg_pid = match get("fgPid") {
        Some(raw) if !raw.is_empty() => {
            if !raw.bytes().all(|b| b.is_ascii_digit()) {
                return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "code": "invalid_fg_pid", "error": "fgPid 非法" }), &[]);
            }
            match raw.parse::<u32>() {
                Ok(p) if p > 0 => Some(p),
                _ => return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "code": "invalid_fg_pid", "error": "fgPid 非法" }), &[]),
            }
        }
        _ => None,
    };
    let key = format!("{engine}::{native_id}::{}", fg_pid.map(|p| p.to_string()).unwrap_or_default());
    let now = now_ms();
    let (payload, cached) = match cache.get(&key, now) {
        Some(hit) => (hit, true),
        None => { let m = measure_session_storage(engine, native_id, fg_pid, home_dir, proc_root); cache.insert(key, m.clone(), now); (m, false) }
    };
    json_resp(StatusCode::OK, json!({
        "ok": true, "engine": engine, "nativeId": native_id, "displayLabel": payload.display_label,
        "bytes": payload.bytes, "dbBytes": payload.db_bytes, "jsonlBytes": payload.jsonl_bytes, "rssMb": payload.rss_mb, "cached": cached,
    }), &[])
}
