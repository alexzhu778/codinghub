use crate::herdr::HerdrTerminal;
use crate::models::{AgentKind, DiscoveredSession};
use anyhow::{bail, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub fn supports_session_resume(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Antigravity
            | AgentKind::Claude
            | AgentKind::Codex
            | AgentKind::Kimi
            | AgentKind::Zcode
            | AgentKind::Pi
    )
}

pub fn validate_session_id(session_id: &str) -> Result<String> {
    let trimmed = session_id.trim();
    if trimmed.is_empty() {
        bail!("会话 ID 不能为空");
    }
    if trimmed.len() > 128 {
        bail!("会话 ID 长度不能超过 128 个字符");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        bail!("会话 ID 包含非法字符（仅允许字母、数字、'.'、'_'、'-'）");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        bail!("会话 ID 不能包含路径遍历片段");
    }
    Ok(trimmed.to_string())
}

pub fn build_resume_argv(
    agent: AgentKind,
    session_id: &str,
    full_access: bool,
    extra_args: &[String],
) -> Result<Vec<String>> {
    if !supports_session_resume(agent) {
        bail!("平台 {agent} 暂不支持原生会话恢复");
    }
    let sid = validate_session_id(session_id)?;
    let mut argv = match agent {
        AgentKind::Antigravity => {
            let mut v = vec!["agy".to_string()];
            if full_access {
                v.push("--dangerously-skip-permissions".to_string());
            }
            v.push("--conversation".to_string());
            v.push(sid);
            v
        }
        AgentKind::Claude => {
            let mut v = vec!["claude".to_string()];
            if full_access {
                v.push("--dangerously-skip-permissions".to_string());
            }
            v.push("--resume".to_string());
            v.push(sid);
            v
        }
        AgentKind::Codex => {
            let mut v = vec!["codex".to_string(), "resume".to_string()];
            if full_access {
                v.push("--dangerously-bypass-approvals-and-sandbox".to_string());
            }
            v.push(sid);
            v
        }
        AgentKind::Zcode => {
            let mut v = vec!["zcode".to_string()];
            if full_access {
                v.push("--mode".to_string());
                v.push("yolo".to_string());
            }
            v.push("--resume".to_string());
            v.push(sid);
            v
        }
        AgentKind::Pi => {
            let mut v = vec!["pi".to_string()];
            if full_access {
                v.push("--approve".to_string());
            }
            v.push("--session".to_string());
            v.push(sid);
            v
        }
        AgentKind::Kimi => {
            let mut v = vec!["kimi".to_string()];
            if full_access {
                v.push("--auto".to_string());
            }
            v.push("--session".to_string());
            v.push(sid);
            v
        }
        _ => bail!("平台 {agent} 暂不支持原生会话恢复"),
    };
    argv.extend(extra_args.iter().cloned());
    Ok(argv)
}

pub fn extract_session_id_from_argv(agent: AgentKind, argv: &[String]) -> Option<String> {
    if argv.is_empty() {
        return None;
    }

    // `-S` is a Kimi-only shorthand; keep other platforms' parsing behavior untouched.
    let allow_kimi_short = agent == AgentKind::Kimi;
    for (idx, arg) in argv.iter().enumerate() {
        if let Some(val) = arg
            .strip_prefix("--resume=")
            .or_else(|| arg.strip_prefix("--conversation="))
            .or_else(|| arg.strip_prefix("--session="))
            .or_else(|| arg.strip_prefix("--session-id="))
            .or_else(|| {
                if allow_kimi_short {
                    arg.strip_prefix("-S=")
                } else {
                    None
                }
            })
        {
            if let Ok(sid) = validate_session_id(val) {
                return Some(sid);
            }
        }
        if matches!(
            arg.as_str(),
            "--conversation" | "--resume" | "-r" | "--session" | "--session-id"
        ) || (allow_kimi_short && arg == "-S")
        {
            if let Some(next) = argv.get(idx + 1) {
                if let Ok(sid) = validate_session_id(next) {
                    return Some(sid);
                }
            }
        }
    }

    if agent == AgentKind::Codex {
        if let Some(resume_pos) = argv.iter().position(|a| a == "resume") {
            let mut i = resume_pos + 1;
            while i < argv.len() {
                let tok = argv[i].as_str();
                if tok.starts_with('-') {
                    if matches!(
                        tok,
                        "-m" | "--model"
                            | "-c"
                            | "--config"
                            | "-p"
                            | "--profile"
                            | "-s"
                            | "--sandbox"
                            | "-a"
                            | "--ask-for-approval"
                            | "-C"
                            | "--cd"
                    ) {
                        i += 2;
                    } else {
                        i += 1;
                    }
                    continue;
                }
                if let Ok(sid) = validate_session_id(tok) {
                    return Some(sid);
                }
                break;
            }
        }
    }

    None
}

pub fn discover_sessions(
    user_home: &Path,
    filter_agent: Option<AgentKind>,
    limit: usize,
) -> Vec<DiscoveredSession> {
    if limit == 0 {
        return Vec::new();
    }
    if let Some(agent) = filter_agent {
        if !supports_session_resume(agent) {
            return Vec::new();
        }
    }

    let mut sessions = Vec::new();
    let include = |agent: AgentKind| filter_agent.is_none_or(|f| f == agent);

    if include(AgentKind::Antigravity) {
        sessions.extend(discover_antigravity_sessions(user_home, limit));
    }
    if include(AgentKind::Claude) {
        sessions.extend(discover_claude_sessions(user_home, limit));
    }
    if include(AgentKind::Codex) {
        sessions.extend(discover_codex_sessions(user_home, limit));
    }
    if include(AgentKind::Zcode) {
        sessions.extend(discover_zcode_sessions(user_home, limit));
    }
    if include(AgentKind::Pi) {
        sessions.extend(discover_pi_sessions(user_home, limit));
    }
    if include(AgentKind::Kimi) {
        sessions.extend(discover_kimi_sessions(user_home, limit));
    }

    sessions.sort_by(|a, b| compare_timestamps_desc(&a.updated_at, &b.updated_at));
    sessions.truncate(limit);

    let active_projects = read_active_project_dirs(user_home);
    if !active_projects.is_empty() {
        for s in &mut sessions {
            s.project_active = is_cwd_in_active_projects(&s.cwd, &active_projects);
        }
    }

    sessions
}

fn normalize_path_for_match(raw: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(raw) {
        return canon;
    }
    let s = raw.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() && s.starts_with('/') {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

fn expand_tilde_path(raw: &str, user_home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        user_home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        user_home.join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

/// Read active (in-progress) project directories registered by `codinghub` (or legacy `multi_cli`).
/// Resolution order: `CODINGHUB_PROJECTS_FILE` -> `MULTI_CLI_PROJECTS_FILE` ->
/// `~/.config/codinghub/projects.json` (if present) -> `~/.config/multi-cli/projects.json`.
pub fn read_active_project_dirs(user_home: &Path) -> Vec<PathBuf> {
    let reg_path = std::env::var_os("CODINGHUB_PROJECTS_FILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("MULTI_CLI_PROJECTS_FILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let primary = user_home
                .join(".config")
                .join("codinghub")
                .join("projects.json");
            if primary.exists() {
                primary
            } else {
                user_home
                    .join(".config")
                    .join("multi-cli")
                    .join("projects.json")
            }
        });
    read_active_project_dirs_from_file(&reg_path, user_home)
}

pub fn read_active_project_dirs_from_file(reg_path: &Path, user_home: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fs::read_to_string(reg_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let entries = val
        .get("projects")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(arr) = entries else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in arr {
        let dir_str = item
            .get("dir")
            .and_then(Value::as_str)
            .or_else(|| item.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(d) = dir_str {
            let expanded = expand_tilde_path(d, user_home);
            let norm = normalize_path_for_match(&expanded);
            if !out.contains(&norm) {
                out.push(norm);
            }
        }
    }
    out
}

pub fn is_cwd_in_active_projects(cwd: &str, active_dirs: &[PathBuf]) -> bool {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || active_dirs.is_empty() {
        return false;
    }
    let cwd_norm = normalize_path_for_match(Path::new(trimmed));
    active_dirs
        .iter()
        .any(|proj| cwd_norm == *proj || cwd_norm.starts_with(proj))
}

pub fn lookup_session_id_for_terminal(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
) -> Option<String> {
    if let Some(sid) = term
        .labels
        .get("agent_panel.session_id")
        .and_then(|s| validate_session_id(s).ok())
    {
        return Some(sid);
    }

    if let Some(sid) = extract_session_id_from_argv(agent, &term.argv)
        .or_else(|| extract_session_id_from_argv(agent, &term.foreground_argv()))
    {
        return Some(sid);
    }

    if let Some(pid) = term.foreground_pid() {
        match agent {
            AgentKind::Claude => {
                let path = user_home
                    .join(".claude")
                    .join("sessions")
                    .join(format!("{pid}.json"));
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if let Some(sid) = val
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .and_then(|s| validate_session_id(s).ok())
                        {
                            return Some(sid);
                        }
                    }
                }
            }
            AgentKind::Zcode => {
                let db_path = user_home.join(".zcode").join("cli").join("db").join("db.sqlite");
                if let Ok(conn) = open_sqlite_readonly(&db_path) {
                    if let Ok(raw_sid) = conn.query_row(
                        "SELECT session_id FROM session_runtime_presence WHERE process_id = ?1 LIMIT 1",
                        params![pid as i64],
                        |r| r.get::<_, String>(0),
                    ) {
                        if let Ok(sid) = validate_session_id(&raw_sid) {
                            return Some(sid);
                        }
                    }
                }
            }
            AgentKind::Kimi => {
                // Kimi Code v2 live lock: `~/.kimi-code/locks/sessions/<sid>.lock` JSON only
                // carries the owning `pid`; token/hostname are never interpreted here.
                let locks_dir = user_home.join(".kimi-code").join("locks").join("sessions");
                if let Ok(entries) = fs::read_dir(&locks_dir) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if let Ok(bytes) = fs::read(&path) {
                            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                if val.get("pid").and_then(Value::as_i64) == Some(pid as i64) {
                                    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                                        if let Some(stem) = name.strip_suffix(".lock") {
                                            if let Ok(sid) = validate_session_id(stem) {
                                                return Some(sid);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                // No matching lock: fall through to the shared cwd-based lookup below.
            }
            _ => {}
        }
    }

    let term_cwd = term.cwd.trim();
    if !term_cwd.is_empty() {
        let term_cwd_norm = term_cwd.trim_end_matches('/');
        let discovered = discover_sessions(user_home, Some(agent), 20);
        if let Some(found) = discovered.into_iter().find(|s| {
            let sc = s.cwd.trim();
            !sc.is_empty() && (sc == term_cwd || sc.trim_end_matches('/') == term_cwd_norm)
        }) {
            return Some(found.session_id);
        }
    }

    None
}

fn open_sqlite_readonly(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        bail!("sqlite database does not exist: {}", path.display());
    }
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

fn system_time_to_rfc3339(t: SystemTime) -> String {
    DateTime::<Utc>::from(t).to_rfc3339()
}

fn file_mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH)
}

fn normalize_timestamp(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let candidate = if s.len() >= 19 && s.as_bytes()[10] == b' ' {
        format!("{}T{}", &s[..10], &s[11..])
    } else {
        s.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&candidate) {
        return dt.with_timezone(&Utc).to_rfc3339();
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S"] {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return ndt.and_utc().to_rfc3339();
        }
    }
    candidate
}

fn compare_timestamps_desc(a: &str, b: &str) -> std::cmp::Ordering {
    match (
        DateTime::parse_from_rfc3339(a),
        DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(da), Ok(db)) => db.cmp(&da),
        _ => b.cmp(a),
    }
}

fn truncate_snippet(raw: &str, max_chars: usize) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_line.is_empty() {
        return String::new();
    }
    let count = first_line.chars().count();
    if count <= max_chars {
        first_line.to_string()
    } else {
        let mut out: String = first_line.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn parse_antigravity_workspace_uris(raw: Option<&str>) -> String {
    let Some(raw_str) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let uri = serde_json::from_str::<Vec<String>>(raw_str)
        .ok()
        .and_then(|arr| arr.into_iter().find(|u| !u.trim().is_empty()))
        .unwrap_or_default();
    if uri.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = Url::parse(&uri) {
        if let Ok(path) = parsed.to_file_path() {
            return path.to_string_lossy().into_owned();
        }
    }
    uri.strip_prefix("file://").unwrap_or(&uri).to_string()
}

fn discover_antigravity_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let app_dir = user_home.join(".gemini").join("antigravity-cli");
    let conv_dir = app_dir.join("conversations");
    let summaries_db = app_dir.join("conversation_summaries.db");

    if let Ok(conn) = open_sqlite_readonly(&summaries_db) {
        let sql_full = "SELECT conversation_id, title, preview, workspace_uris, last_modified_time, step_count
                        FROM conversation_summaries
                        WHERE COALESCE(parent_conversation_id, '') = ''
                          AND COALESCE(nesting_depth, 0) = 0
                          AND COALESCE(agent_name, '') = ''
                        ORDER BY last_modified_time DESC
                        LIMIT ?1";
        let sql_legacy = "SELECT conversation_id, title, preview, workspace_uris, last_modified_time, step_count
                          FROM conversation_summaries
                          WHERE COALESCE(parent_conversation_id, '') = ''
                          ORDER BY last_modified_time DESC
                          LIMIT ?1";
        if let Ok(mut stmt) = conn.prepare(sql_full).or_else(|_| conn.prepare(sql_legacy)) {
            let fetch_limit = (limit.saturating_mul(2)).max(20) as i64;
            if let Ok(rows) = stmt.query_map(params![fetch_limit], |row| {
                let conv_id: String = row.get(0)?;
                let title: Option<String> = row.get(1)?;
                let preview: Option<String> = row.get(2)?;
                let workspace_uris: Option<String> = row.get(3)?;
                let last_modified_time: Option<String> = row.get(4)?;
                let step_count: Option<i64> = row.get(5)?;
                Ok((
                    conv_id,
                    title,
                    preview,
                    workspace_uris,
                    last_modified_time,
                    step_count,
                ))
            }) {
                let mut out = Vec::new();
                for row in rows.flatten() {
                    let (conv_id_raw, title_opt, preview_opt, uris_opt, modified_opt, step_count) =
                        row;
                    let Ok(conv_id) = validate_session_id(&conv_id_raw) else {
                        continue;
                    };
                    if !conv_dir.join(format!("{conv_id}.db")).is_file() {
                        continue;
                    }
                    let title = title_opt
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| {
                            preview_opt
                                .as_deref()
                                .map(|p| truncate_snippet(p, 100))
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or_else(|| conv_id.clone());
                    let cwd = parse_antigravity_workspace_uris(uris_opt.as_deref());
                    let updated_at = normalize_timestamp(modified_opt.as_deref());
                    out.push(DiscoveredSession {
                        agent: AgentKind::Antigravity,
                        session_id: conv_id,
                        title,
                        cwd,
                        updated_at,
                        step_count,
                        running_instance_name: None,
                        running_instance_address: None,
                        project_active: false,
                        lifecycle: None,
                    });
                    if out.len() >= limit {
                        break;
                    }
                }
                return out;
            }
        }
    }

    // Fallback: scan conversations/*.db when conversation_summaries.db is missing or unreadable
    let Ok(entries) = fs::read_dir(&conv_dir) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, SystemTime, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|s| s.to_str()) != Some("db") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(sid) = validate_session_id(stem) else {
            continue;
        };
        let mtime = file_mtime(&path);
        files.push((path, mtime, sid));
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));
    files
        .into_iter()
        .take(limit)
        .map(|(_, mtime, sid)| DiscoveredSession {
            agent: AgentKind::Antigravity,
            session_id: sid.clone(),
            title: sid,
            cwd: String::new(),
            updated_at: system_time_to_rfc3339(mtime),
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
        })
        .collect()
}

fn load_claude_sessions_cwd_map(user_home: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let sessions_dir = user_home.join(".claude").join("sessions");
    let Ok(entries) = fs::read_dir(&sessions_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path) {
            if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                if let (Some(sid), Some(cwd)) = (
                    val.get("sessionId").and_then(Value::as_str),
                    val.get("cwd").and_then(Value::as_str),
                ) {
                    if !cwd.trim().is_empty() {
                        map.insert(sid.trim().to_string(), cwd.trim().to_string());
                    }
                }
            }
        }
    }
    map
}

fn extract_claude_user_text(val: &Value) -> Option<String> {
    if val.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if val.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = val
        .get("message")
        .and_then(|m| m.get("content"))
        .or_else(|| val.get("content"))?;
    match content {
        Value::String(s) => {
            let t = truncate_snippet(s, 100);
            (!t.is_empty()).then_some(t)
        }
        Value::Array(arr) => {
            for item in arr {
                let is_text = item
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|t| t == "text" || t == "input_text");
                if is_text {
                    if let Some(txt) = item.get("text").and_then(Value::as_str) {
                        let t = truncate_snippet(txt, 100);
                        if !t.is_empty() {
                            return Some(t);
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn decode_claude_project_dir_name(dir_name: &str) -> Option<String> {
    let rest = dir_name.strip_prefix('-')?;
    if rest.is_empty() {
        return None;
    }
    let candidate = format!("/{}", rest.replace('-', "/"));
    if Path::new(&candidate).is_dir() {
        Some(candidate)
    } else {
        None
    }
}

fn discover_claude_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let projects_dir = user_home.join(".claude").join("projects");
    let Ok(project_entries) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };

    let mut files: Vec<(PathBuf, SystemTime)> = Vec::new();
    for proj_entry in project_entries.flatten() {
        let proj_path = proj_entry.path();
        if !proj_path.is_dir() {
            continue;
        }
        let Ok(file_entries) = fs::read_dir(&proj_path) else {
            continue;
        };
        for file_entry in file_entries.flatten() {
            let path = file_entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if fname.starts_with("agent-") {
                continue;
            }
            files.push((path.clone(), file_mtime(&path)));
        }
    }

    if files.is_empty() {
        return Vec::new();
    }

    files.sort_by(|a, b| b.1.cmp(&a.1));
    let session_cwd_map = load_claude_sessions_cwd_map(user_home);

    let mut out = Vec::new();
    for (path, mtime) in files.into_iter().take(limit.saturating_mul(2)) {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let reader = BufReader::new(file);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default();

        let mut session_id: Option<String> = None;
        let mut cwd: Option<String> = None;
        let mut ai_title: Option<String> = None;
        let mut first_user_title: Option<String> = None;

        for line in reader.lines().take(60).flatten() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if session_id.is_none() {
                if let Some(sid) = val
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .and_then(|s| validate_session_id(s).ok())
                {
                    session_id = Some(sid);
                }
            }
            if cwd.is_none() {
                if let Some(c) = val
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    cwd = Some(c.to_string());
                }
            }
            if let Some(t) = val
                .get("aiTitle")
                .and_then(Value::as_str)
                .map(|s| truncate_snippet(s, 100))
                .filter(|s| !s.is_empty())
            {
                ai_title = Some(t);
            }
            if first_user_title.is_none() {
                first_user_title = extract_claude_user_text(&val);
            }
        }

        let Some(sid) = session_id.or_else(|| validate_session_id(stem).ok()) else {
            continue;
        };
        let resolved_cwd = cwd
            .or_else(|| session_cwd_map.get(&sid).cloned())
            .or_else(|| {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .and_then(decode_claude_project_dir_name)
            })
            .unwrap_or_default();
        let title = ai_title
            .or(first_user_title)
            .unwrap_or_else(|| sid.clone());

        out.push(DiscoveredSession {
            agent: AgentKind::Claude,
            session_id: sid,
            title,
            cwd: resolved_cwd,
            updated_at: system_time_to_rfc3339(mtime),
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
        });
        if out.len() >= limit {
            break;
        }
    }

    out
}

fn collect_codex_rollouts(dir: &Path, out: &mut Vec<(PathBuf, SystemTime)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_codex_rollouts(&path, out);
        } else if meta.is_file() {
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                out.push((path, mtime));
            }
        }
    }
}

fn extract_codex_response_user_text(payload: &Value) -> Option<String> {
    if payload.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    if payload.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = payload.get("content")?;
    let raw = match content {
        Value::String(s) => Some(s.as_str()),
        Value::Array(arr) => arr.iter().find_map(|item| item.get("text").and_then(Value::as_str)),
        _ => None,
    }?;
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("<INSTRUCTIONS>")
        || trimmed.starts_with("# AGENTS.md")
    {
        return None;
    }
    let snippet = truncate_snippet(trimmed, 100);
    (!snippet.is_empty()).then_some(snippet)
}

fn discover_codex_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let sessions_dir = user_home.join(".codex").join("sessions");
    if !sessions_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    collect_codex_rollouts(&sessions_dir, &mut files);
    if files.is_empty() {
        return Vec::new();
    }

    files.sort_by(|a, b| b.1.cmp(&a.1));

    let mut out = Vec::new();
    for (path, mtime) in files.into_iter().take(limit.saturating_mul(2)) {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut lines = BufReader::new(file).lines();
        let Some(Ok(first_line)) = lines.next() else {
            continue;
        };
        let Ok(first_val) = serde_json::from_str::<Value>(first_line.trim()) else {
            continue;
        };
        if first_val.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let payload = first_val.get("payload").unwrap_or(&first_val);
        if payload
            .get("parent_thread_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            continue;
        }
        let Some(sid) = payload
            .get("id")
            .or_else(|| payload.get("session_id"))
            .and_then(Value::as_str)
            .and_then(|s| validate_session_id(s).ok())
        else {
            continue;
        };
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let updated_at = if mtime != UNIX_EPOCH {
            system_time_to_rfc3339(mtime)
        } else {
            normalize_timestamp(
                first_val
                    .get("timestamp")
                    .or_else(|| payload.get("timestamp"))
                    .and_then(Value::as_str),
            )
        };

        let mut event_prompt: Option<String> = None;
        let mut response_prompt: Option<String> = None;
        for line in lines.take(30).flatten() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
            let item_payload = val.get("payload").unwrap_or(&val);
            if kind == "event_msg"
                && item_payload.get("type").and_then(Value::as_str) == Some("user_message")
            {
                if let Some(msg) = item_payload.get("message").and_then(Value::as_str) {
                    let snippet = truncate_snippet(msg, 100);
                    if !snippet.is_empty() {
                        event_prompt = Some(snippet);
                        break;
                    }
                }
            } else if kind == "response_item" && response_prompt.is_none() {
                response_prompt = extract_codex_response_user_text(item_payload);
            }
        }

        let short_id: String = sid.chars().take(12).collect();
        let title = event_prompt.or(response_prompt).unwrap_or(short_id);

        out.push(DiscoveredSession {
            agent: AgentKind::Codex,
            session_id: sid,
            title,
            cwd,
            updated_at,
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
        });
        if out.len() >= limit {
            break;
        }
    }

    out
}

fn discover_zcode_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let db_path = user_home.join(".zcode").join("cli").join("db").join("db.sqlite");
    let Ok(conn) = open_sqlite_readonly(&db_path) else {
        return Vec::new();
    };
    let sql = "SELECT id, directory, title, time_updated
               FROM session
               WHERE time_deleted IS NULL
                 AND parent_id IS NULL
                 AND (task_type IS NULL OR task_type = 'interactive')
               ORDER BY time_updated DESC
               LIMIT ?1";
    let Ok(mut stmt) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params![limit as i64], |row| {
        let id: String = row.get(0)?;
        let directory: Option<String> = row.get(1)?;
        let title: Option<String> = row.get(2)?;
        let time_updated: Option<i64> = row.get(3)?;
        Ok((id, directory, title, time_updated))
    }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for row in rows.flatten() {
        let (id_raw, dir_opt, title_opt, updated_raw) = row;
        let Ok(sid) = validate_session_id(&id_raw) else {
            continue;
        };
        let title = title_opt
            .as_deref()
            .map(|s| truncate_snippet(s, 100))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| sid.clone());
        let cwd = dir_opt.unwrap_or_default().trim().to_string();
        let updated_at = match updated_raw {
            Some(ts) if ts > 10_000_000_000 => DateTime::<Utc>::from_timestamp_millis(ts)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default(),
            Some(ts) if ts > 0 => DateTime::<Utc>::from_timestamp(ts, 0)
                .map(|dt| dt.to_rfc3339())
                .unwrap_or_default(),
            _ => String::new(),
        };
        out.push(DiscoveredSession {
            agent: AgentKind::Zcode,
            session_id: sid,
            title,
            cwd,
            updated_at,
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
        });
    }
    out
}

fn pi_session_files(user_home: &Path) -> Vec<(PathBuf, SystemTime)> {
    let root = user_home.join(".pi").join("agent").join("sessions");
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Ok(sub) = fs::read_dir(&p) {
                for f in sub.flatten() {
                    let fp = f.path();
                    if fp.extension().and_then(|e| e.to_str()) == Some("jsonl") && fp.is_file() {
                        let mtime = fs::metadata(&fp)
                            .and_then(|m| m.modified())
                            .unwrap_or(UNIX_EPOCH);
                        files.push((fp, mtime));
                    }
                }
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") && p.is_file() {
            let mtime = fs::metadata(&p)
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            files.push((p, mtime));
        }
    }
    files.sort_by(|a, b| b.1.cmp(&a.1));
    files
}

fn parse_pi_session_file(path: &Path, mtime: SystemTime) -> Option<DiscoveredSession> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    let mut sid: Option<String> = None;
    let mut cwd = String::new();
    let mut title = String::new();
    let mut steps: i64 = 0;

    for (idx, line) in reader.lines().enumerate() {
        if idx >= 120 {
            break;
        }
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "session" {
            if sid.is_none() {
                if let Some(id) = val.get("id").and_then(Value::as_str) {
                    if let Ok(valid) = validate_session_id(id) {
                        sid = Some(valid);
                    }
                }
            }
            if cwd.is_empty() {
                if let Some(c) = val.get("cwd").and_then(Value::as_str) {
                    cwd = c.trim().to_string();
                }
            }
        } else if kind == "message" {
            steps += 1;
            if title.is_empty() {
                let role = val
                    .get("message")
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if role == "user" {
                    let content = val.get("message").and_then(|m| m.get("content"));
                    let text = match content {
                        Some(Value::String(s)) => Some(s.as_str()),
                        Some(Value::Array(arr)) => arr.iter().find_map(|item| {
                            (item.get("type").and_then(Value::as_str) == Some("text"))
                                .then(|| item.get("text").and_then(Value::as_str))
                                .flatten()
                        }),
                        _ => None,
                    };
                    if let Some(t) = text {
                        let clean = truncate_snippet(t, 100);
                        if !clean.is_empty() {
                            title = clean;
                        }
                    }
                }
            }
        }
    }

    if sid.is_none() {
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            if let Some((_, tail)) = stem.rsplit_once('_') {
                if let Ok(valid) = validate_session_id(tail) {
                    sid = Some(valid);
                }
            }
        }
    }

    let session_id = sid?;
    if title.is_empty() {
        title = session_id.clone();
    }
    let updated_at = DateTime::<Utc>::from(mtime).to_rfc3339();
    Some(DiscoveredSession {
        agent: AgentKind::Pi,
        session_id,
        title,
        cwd,
        updated_at,
        step_count: (steps > 0).then_some(steps),
        running_instance_name: None,
        running_instance_address: None,
        project_active: false,
        lifecycle: None,
    })
}

fn discover_pi_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let mut out = Vec::new();
    for (path, mtime) in pi_session_files(user_home).into_iter().take(limit.saturating_mul(2).max(20)) {
        if let Some(sess) = parse_pi_session_file(&path, mtime) {
            out.push(sess);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Kimi Code v2 millisecond epoch (accepts seconds-level values below 10^12).
fn kimi_timestamp_to_rfc3339(ts: i64) -> Option<String> {
    if ts >= 1_000_000_000_000 {
        DateTime::<Utc>::from_timestamp_millis(ts).map(|dt| dt.to_rfc3339())
    } else if ts > 0 {
        DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
    } else {
        None
    }
}

/// Read-only discovery of Kimi Code v2 sessions under `<home>/.kimi-code`:
/// - `<sessions>/<wd_dir>/<session_dir>/state.json` (size-guarded, `wire.jsonl` is never read);
/// - `session_index.jsonl` entries whose `sessionDir` exists but was not covered by the walk.
fn discover_kimi_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let kimi_root = user_home.join(".kimi-code");
    let sessions_root = kimi_root.join("sessions");

    // (a) Two-level walk `<sessions>/<wd_dir>/<session_dir>`.
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(wd_entries) = fs::read_dir(&sessions_root) {
        for wd in wd_entries.flatten() {
            let wd_path = wd.path();
            if !wd_path.is_dir() {
                continue;
            }
            if let Ok(sess_entries) = fs::read_dir(&wd_path) {
                for sess in sess_entries.flatten() {
                    let sess_path = sess.path();
                    if !sess_path.is_dir() {
                        continue;
                    }
                    seen_dirs.push(normalize_path_for_match(&sess_path));
                    candidates.push(sess_path);
                }
            }
        }
    }

    // (b) session_index.jsonl: normalized sessionDir -> (sessionId, workDir); relative and
    // tilde `sessionDir` values are resolved, absolute ones are taken as-is.
    let mut index_by_dir: HashMap<PathBuf, (String, String)> = HashMap::new();
    let index_path = kimi_root.join("session_index.jsonl");
    if let Ok(file) = File::open(&index_path) {
        for line in BufReader::new(file).lines().flatten() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(dir_raw) = val.get("sessionDir").and_then(Value::as_str) else {
                continue;
            };
            let expanded = expand_tilde_path(dir_raw, user_home);
            let resolved = if expanded.is_absolute() {
                expanded
            } else {
                sessions_root.join(expanded)
            };
            if !resolved.is_dir() {
                continue;
            }
            let norm = normalize_path_for_match(&resolved);
            let session_id = val
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let work_dir = val
                .get("workDir")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            if !seen_dirs.contains(&norm) {
                seen_dirs.push(norm.clone());
                candidates.push(resolved);
            }
            index_by_dir.insert(norm, (session_id, work_dir));
        }
    }

    let mut by_id: HashMap<String, DiscoveredSession> = HashMap::new();
    for dir in candidates {
        let index_fields = index_by_dir.get(&normalize_path_for_match(&dir));
        let state_path = dir.join("state.json");
        // Size guard: skip reading oversized state.json; wire.jsonl contents are never read.
        let state = fs::metadata(&state_path)
            .ok()
            .filter(|meta| meta.is_file() && meta.len() <= 2 * 1024 * 1024)
            .and_then(|_| fs::read(&state_path).ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());

        let mut session_id = state
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .and_then(|s| validate_session_id(s).ok());
        if session_id.is_none() {
            if let Some((idx_sid, _)) = index_fields {
                session_id = validate_session_id(idx_sid).ok();
            }
        }
        if session_id.is_none() {
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                session_id = validate_session_id(name).ok();
            }
        }
        let Some(session_id) = session_id else {
            continue;
        };

        let mut cwd = state
            .as_ref()
            .and_then(|v| v.get("cwd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if cwd.is_empty() {
            if let Some((_, idx_wd)) = index_fields {
                cwd = idx_wd.trim().to_string();
            }
        }

        let state_title = state
            .as_ref()
            .and_then(|v| v.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let last_prompt = state
            .as_ref()
            .and_then(|v| v.get("lastPrompt"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let title = if state_title.is_empty() {
            let snippet = truncate_snippet(last_prompt, 80);
            if snippet.is_empty() {
                session_id.clone()
            } else {
                snippet
            }
        } else {
            state_title.to_string()
        };

        let updated_ms = state
            .as_ref()
            .and_then(|v| v.get("updatedAt"))
            .and_then(Value::as_i64);
        let created_ms = state
            .as_ref()
            .and_then(|v| v.get("createdAt"))
            .and_then(Value::as_i64);
        let updated_at = updated_ms
            .and_then(kimi_timestamp_to_rfc3339)
            .or_else(|| created_ms.and_then(kimi_timestamp_to_rfc3339))
            .unwrap_or_else(|| {
                // mtime fallback chain: state.json -> agents/main/wire.jsonl (mtime only) -> dir.
                let wire_path = dir.join("agents").join("main").join("wire.jsonl");
                let state_mtime = fs::metadata(&state_path).and_then(|m| m.modified()).ok();
                let wire_mtime = fs::metadata(&wire_path).and_then(|m| m.modified()).ok();
                let dir_mtime = fs::metadata(&dir).and_then(|m| m.modified()).ok();
                system_time_to_rfc3339(
                    state_mtime
                        .or(wire_mtime)
                        .or(dir_mtime)
                        .unwrap_or(UNIX_EPOCH),
                )
            });

        let sess = DiscoveredSession {
            agent: AgentKind::Kimi,
            session_id: session_id.clone(),
            title,
            cwd,
            updated_at,
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
        };
        // Dedupe by session_id, keeping the entry with the newer updated_at.
        let replace = match by_id.get(&session_id) {
            None => true,
            Some(existing) => {
                compare_timestamps_desc(&sess.updated_at, &existing.updated_at)
                    == std::cmp::Ordering::Less
            }
        };
        if replace {
            by_id.insert(session_id, sess);
        }
    }

    let mut out: Vec<DiscoveredSession> = by_id.into_values().collect();
    out.sort_by(|a, b| compare_timestamps_desc(&a.updated_at, &b.updated_at));
    out.truncate(limit);
    out
}

fn delete_pi_session(user_home: &Path, sid: &str) -> Result<usize> {
    let mut removed = 0usize;
    for (path, mtime) in pi_session_files(user_home) {
        let name_matches = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains(sid));
        let header_matches = !name_matches
            && parse_pi_session_file(&path, mtime)
                .is_some_and(|s| s.session_id == sid);
        if (name_matches || header_matches) && remove_file_if_exists(&path)? {
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_file_if_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                return Ok(false);
            }
            fs::remove_file(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn remove_real_dir_if_exists(path: &Path, expected_parent: &Path) -> Result<bool> {
    if !path.starts_with(expected_parent) || path == expected_parent {
        return Ok(false);
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Ok(false);
            }
            fs::remove_dir_all(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

// Canonicalized path of `path` only when it is a real directory (never a
// symlink), and — with `strictly_within` — when its real path is a strict
// descendant of the given canonical root.
fn canonical_real_dir_within(path: &Path, strictly_within: Option<&Path>) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    if let Some(within) = strictly_within {
        if !canon.starts_with(within) || canon == within {
            return None;
        }
    }
    Some(canon)
}

// Same gate as `canonical_real_dir_within` but for real regular files.
fn canonical_real_file_within(path: &Path, strictly_within: Option<&Path>) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let canon = fs::canonicalize(path).ok()?;
    if let Some(within) = strictly_within {
        if !canon.starts_with(within) || canon == within {
            return None;
        }
    }
    Some(canon)
}

// Removes `path` only when it is a real directory (not a symlink) whose real
// path is a strict descendant of every root in `strictly_within`.
fn remove_real_dir_within(path: &Path, strictly_within: &[&Path]) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Ok(false);
            }
            let canon = fs::canonicalize(path)?;
            if !strictly_within
                .iter()
                .all(|within| canon.starts_with(*within) && canon != *within)
            {
                return Ok(false);
            }
            fs::remove_dir_all(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

// Removes `path` only when it is a real regular file (not a symlink) whose
// real path is a strict descendant of `strictly_within`.
fn remove_real_file_within(path: &Path, strictly_within: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Ok(false);
            }
            let canon = fs::canonicalize(path)?;
            if !canon.starts_with(strictly_within) || canon == strictly_within {
                return Ok(false);
            }
            fs::remove_file(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn open_sqlite_readwrite(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));
    Ok(conn)
}

fn sqlite_table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        params![table_name],
        |_| Ok(()),
    )
    .is_ok()
}

fn sqlite_table_has_column(conn: &Connection, table_name: &str, column_name: &str) -> bool {
    let sql = format!("PRAGMA table_info(\"{}\")", table_name.replace('"', "\"\""));
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let found = rows.flatten().any(|col| col == column_name);
    found
}

fn delete_antigravity_session(user_home: &Path, sid: &str) -> Result<usize> {
    let app_dir = user_home.join(".gemini").join("antigravity-cli");
    let conv_dir = app_dir.join("conversations");
    let brain_dir = app_dir.join("brain");
    let ann_dir = app_dir.join("annotations");
    let presence_dir = app_dir.join("presence");

    let mut removed = 0usize;
    for suffix in ["db", "db-wal", "db-shm"] {
        if remove_file_if_exists(&conv_dir.join(format!("{sid}.{suffix}")))? {
            removed += 1;
        }
    }
    if remove_real_dir_if_exists(&brain_dir.join(sid), &brain_dir)? {
        removed += 1;
    }
    if remove_file_if_exists(&ann_dir.join(format!("{sid}.pbtxt")))? {
        removed += 1;
    }
    if remove_file_if_exists(&presence_dir.join(format!("{sid}.lock")))? {
        removed += 1;
    }

    let summaries_db = app_dir.join("conversation_summaries.db");
    if summaries_db.is_file() {
        let conn = open_sqlite_readwrite(&summaries_db)?;
        if sqlite_table_exists(&conn, "conversation_summaries") {
            removed += conn.execute(
                "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                params![sid],
            )?;
        }
        if sqlite_table_exists(&conn, "conversations_fts") {
            removed += conn.execute(
                "DELETE FROM conversations_fts WHERE conversation_id = ?1",
                params![sid],
            )?;
        }
        if sqlite_table_exists(&conn, "conversation_parents") {
            let sql = if sqlite_table_has_column(&conn, "conversation_parents", "parent_id") {
                "DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_id = ?1"
            } else if sqlite_table_has_column(
                &conn,
                "conversation_parents",
                "parent_conversation_id",
            ) {
                "DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_conversation_id = ?1"
            } else {
                "DELETE FROM conversation_parents WHERE conversation_id = ?1"
            };
            removed += conn.execute(sql, params![sid])?;
        }
    }

    Ok(removed)
}

fn claude_jsonl_matches_sid(path: &Path, sid: &str) -> bool {
    if path.file_stem().and_then(|s| s.to_str()) == Some(sid) {
        return true;
    }
    let Ok(file) = File::open(path) else {
        return false;
    };
    for line in BufReader::new(file).lines().take(30).flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("sessionId").and_then(Value::as_str).map(str::trim) == Some(sid) {
                return true;
            }
        }
    }
    false
}

fn delete_claude_session(user_home: &Path, sid: &str) -> Result<usize> {
    let claude_dir = user_home.join(".claude");
    let projects_dir = claude_dir.join("projects");
    let mut removed = 0usize;

    if let Ok(project_entries) = fs::read_dir(&projects_dir) {
        for proj_entry in project_entries.flatten() {
            let proj_path = proj_entry.path();
            if !proj_path.is_dir() {
                continue;
            }
            if let Ok(entries) = fs::read_dir(&proj_path) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file()
                        && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                        && claude_jsonl_matches_sid(&path, sid)
                    {
                        if remove_file_if_exists(&path)? {
                            removed += 1;
                        }
                    }
                }
            }
            if remove_real_dir_if_exists(&proj_path.join(sid), &proj_path)? {
                removed += 1;
            }
        }
    }

    let sessions_dir = claude_dir.join("sessions");
    if let Ok(entries) = fs::read_dir(&sessions_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(bytes) = fs::read(&path) {
                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                    if val.get("sessionId").and_then(Value::as_str).map(str::trim) == Some(sid)
                        && remove_file_if_exists(&path)?
                    {
                        removed += 1;
                    }
                }
            }
        }
    }

    let file_history_dir = claude_dir.join("file-history");
    if remove_real_dir_if_exists(&file_history_dir.join(sid), &file_history_dir)? {
        removed += 1;
    }

    Ok(removed)
}

fn delete_codex_session(user_home: &Path, sid: &str) -> Result<usize> {
    let sessions_dir = user_home.join(".codex").join("sessions");
    if !sessions_dir.is_dir() {
        return Ok(0);
    }
    let mut files = Vec::new();
    collect_codex_rollouts(&sessions_dir, &mut files);
    let mut removed = 0usize;

    for (path, _) in files {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let Some(Ok(first_line)) = BufReader::new(file).lines().next() else {
            continue;
        };
        let Ok(first_val) = serde_json::from_str::<Value>(first_line.trim()) else {
            continue;
        };
        if first_val.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let payload = first_val.get("payload").unwrap_or(&first_val);
        let matches_id = payload
            .get("id")
            .or_else(|| payload.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            == Some(sid);
        let matches_parent = payload
            .get("parent_thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            == Some(sid);
        if (matches_id || matches_parent) && remove_file_if_exists(&path)? {
            removed += 1;
        }
    }

    Ok(removed)
}

fn delete_zcode_session(user_home: &Path, sid: &str) -> Result<usize> {
    let db_path = user_home.join(".zcode").join("cli").join("db").join("db.sqlite");
    if !db_path.is_file() {
        return Ok(0);
    }
    let conn = open_sqlite_readwrite(&db_path)?;
    let _ = conn.execute_batch("PRAGMA foreign_keys = ON;");
    let mut removed = 0usize;
    if sqlite_table_exists(&conn, "session") {
        removed += conn.execute(
            "DELETE FROM session WHERE id = ?1 OR parent_id = ?1",
            params![sid],
        )?;
    }
    Ok(removed)
}

fn delete_kimi_session(user_home: &Path, sid: &str) -> Result<usize> {
    let kimi_root = user_home.join(".kimi-code");
    let sessions_root = kimi_root.join("sessions");
    let locks_dir = kimi_root.join("locks").join("sessions");
    let index_path = kimi_root.join("session_index.jsonl");
    let mut removed = 0usize;

    // AT1.1: refuse a missing, symlinked, or non-directory kimi root outright.
    let Some(canon_kimi_root) = canonical_real_dir_within(&kimi_root, None) else {
        return Ok(0);
    };

    // AT1.2: only traverse a real non-symlink sessions root strictly inside the
    // kimi root; a symlinked sessions root escapes and must not be entered.
    if let Some(canon_sessions_root) =
        canonical_real_dir_within(&sessions_root, Some(&canon_kimi_root))
    {
        if let Ok(wd_entries) = fs::read_dir(&sessions_root) {
            for wd in wd_entries.flatten() {
                let wd_path = wd.path();
                // AT1.3: each wd dir must be a real non-symlink dir strictly
                // inside the sessions root; symlinked wd dirs are skipped.
                let Some(canon_wd) =
                    canonical_real_dir_within(&wd_path, Some(&canon_sessions_root))
                else {
                    continue;
                };
                // Only a real directory named `sid` under `<sessions>/<wd_dir>` is removed;
                // symlinks and anything outside the wd dir are refused.
                if remove_real_dir_within(
                    &wd_path.join(sid),
                    &[&canon_wd, &canon_sessions_root],
                )? {
                    removed += 1;
                }
            }
        }
    }

    // AT1.5: locks and locks/sessions must be real non-symlink dirs inside the
    // kimi root, and the lock file itself a real regular file; symlinked lock
    // files and their targets survive untouched.
    let canon_locks_dir =
        canonical_real_dir_within(&kimi_root.join("locks"), Some(&canon_kimi_root)).and_then(
            |canon_locks| canonical_real_dir_within(&locks_dir, Some(&canon_locks)),
        );
    if let Some(canon_locks_dir) = canon_locks_dir {
        if remove_real_file_within(&locks_dir.join(format!("{sid}.lock")), &canon_locks_dir)? {
            removed += 1;
        }
    }

    // AT1.6: the index must be a real regular file strictly inside the kimi
    // root before it is read/rewritten; symlinked indexes never escape.
    if let Some(canon_index) = canonical_real_file_within(&index_path, Some(&canon_kimi_root)) {
        if let Ok(content) = fs::read_to_string(&canon_index) {
            let mut kept_lines: Vec<&str> = Vec::new();
            let mut matched = 0usize;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let is_match = serde_json::from_str::<Value>(trimmed)
                    .ok()
                    .and_then(|val| {
                        val.get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .map(|v| v == sid)
                    })
                    .unwrap_or(false);
                if is_match {
                    matched += 1;
                } else {
                    kept_lines.push(line);
                }
            }
            if matched > 0 {
                // Rewrite only when something was removed; keep other lines verbatim,
                // one trailing newline at EOF, no blank-line pollution.
                let mut rewritten = kept_lines.join("\n");
                if !rewritten.is_empty() {
                    rewritten.push('\n');
                }
                fs::write(&canon_index, rewritten)?;
                removed += matched;
            }
        }
    }

    Ok(removed)
}

pub fn delete_session_on_disk(
    user_home: &Path,
    agent: AgentKind,
    session_id: &str,
) -> Result<usize> {
    if !supports_session_resume(agent) {
        bail!("平台 {agent} 暂不支持历史会话删除");
    }
    let sid = validate_session_id(session_id)?;
    match agent {
        AgentKind::Antigravity => delete_antigravity_session(user_home, &sid),
        AgentKind::Claude => delete_claude_session(user_home, &sid),
        AgentKind::Codex => delete_codex_session(user_home, &sid),
        AgentKind::Zcode => delete_zcode_session(user_home, &sid),
        AgentKind::Kimi => delete_kimi_session(user_home, &sid),
        AgentKind::Pi => delete_pi_session(user_home, &sid),
        _ => bail!("平台 {agent} 暂不支持历史会话删除"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    #[test]
    fn session_id_validation_and_resume_argv_work() {
        assert!(supports_session_resume(AgentKind::Antigravity));
        assert!(supports_session_resume(AgentKind::Claude));
        assert!(supports_session_resume(AgentKind::Codex));
        assert!(supports_session_resume(AgentKind::Zcode));
        assert!(supports_session_resume(AgentKind::Pi));
        assert!(!supports_session_resume(AgentKind::Gemini));

        assert_eq!(validate_session_id("  abc_123-def.456  ").unwrap(), "abc_123-def.456");
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id("../etc").is_err());
        assert!(validate_session_id("bad id").is_err());
        assert!(validate_session_id(&"a".repeat(129)).is_err());

        assert_eq!(
            build_resume_argv(AgentKind::Antigravity, "conv-1", true, &["--foo".into()]).unwrap(),
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                "conv-1",
                "--foo"
            ]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Claude, "ses-1", false, &[]).unwrap(),
            vec!["claude", "--resume", "ses-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Codex, "thr-1", true, &[]).unwrap(),
            vec![
                "codex",
                "resume",
                "--dangerously-bypass-approvals-and-sandbox",
                "thr-1"
            ]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Zcode, "zc-1", true, &[]).unwrap(),
            vec!["zcode", "--mode", "yolo", "--resume", "zc-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Pi, "pi-ses-1", true, &[]).unwrap(),
            vec!["pi", "--approve", "--session", "pi-ses-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Pi, "pi-ses-1", false, &[]).unwrap(),
            vec!["pi", "--session", "pi-ses-1"]
        );
        assert!(build_resume_argv(AgentKind::Gemini, "g-1", false, &[]).is_err());
    }

    #[test]
    fn extract_session_id_from_argv_handles_all_formats() {
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Antigravity,
                &["agy".into(), "--conversation".into(), "c-123".into()]
            ),
            Some("c-123".into())
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Antigravity,
                &["agy".into(), "--conversation=c-456".into()]
            ),
            Some("c-456".into())
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude".into(), "-r".into(), "cl-1".into()]
            ),
            Some("cl-1".into())
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Zcode,
                &["zcode".into(), "--resume=zc-9".into()]
            ),
            Some("zc-9".into())
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &[
                    "codex".into(),
                    "resume".into(),
                    "--dangerously-bypass-approvals-and-sandbox".into(),
                    "-m".into(),
                    "gpt-5".into(),
                    "019a-thread".into()
                ]
            ),
            Some("019a-thread".into())
        );
    }

    #[test]
    fn discover_sessions_reads_all_four_platforms_readonly() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();

        // 1. Antigravity
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::write(agy_dir.join("conversations/agy-1.db"), b"conv").unwrap();
        let agy_conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        agy_conn
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    workspace_uris TEXT,
                    last_modified_time TEXT,
                    step_count INTEGER,
                    parent_conversation_id TEXT
                );
                INSERT INTO conversation_summaries VALUES
                  ('agy-1', '', 'First line preview\nSecond line', '[\"file:///tmp/my%20proj\"]', '2026-11-24 10:00:00.123+00:00', 12, ''),
                  ('agy-sub', 'Subagent', 'Ignore me', '[]', '2026-11-24 11:00:00+00:00', 1, 'agy-1'),
                  ('agy-missing', 'Missing DB', 'Ignore me', '[]', '2026-11-24 12:00:00+00:00', 2, '');",
            )
            .unwrap();
        drop(agy_conn);

        // 2. Claude
        let claude_proj = home.join(".claude/projects/-tmp-claudeproj");
        fs::create_dir_all(&claude_proj).unwrap();
        fs::write(
            claude_proj.join("agent-sub.jsonl"),
            r#"{"sessionId":"sub","type":"user","message":{"content":"skip"}}"#,
        )
        .unwrap();
        fs::write(
            claude_proj.join("claude-1.jsonl"),
            concat!(
                r#"{"sessionId":"claude-1","cwd":"/tmp/claude","type":"user","message":{"content":[{"type":"text","text":"Fix the bug"}]}}"#,
                "\n",
                r#"{"sessionId":"claude-1","type":"ai-title","aiTitle":"Claude AI Title"}"#,
                "\n"
            ),
        )
        .unwrap();

        // 3. Codex
        let codex_day = home.join(".codex/sessions/2026/11/24");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-11-24-codex-1.jsonl"),
            concat!(
                r#"{"timestamp":"2026-11-24T09:00:00Z","type":"session_meta","payload":{"id":"codex-1","cwd":"/tmp/codex"}}"#,
                "\n",
                r#"{"timestamp":"2026-11-24T09:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"Build feature X"}}"#,
                "\n"
            ),
        )
        .unwrap();
        fs::write(
            codex_day.join("rollout-2026-11-24-codex-sub.jsonl"),
            r#"{"timestamp":"2026-11-24T09:05:00Z","type":"session_meta","payload":{"id":"codex-sub","parent_thread_id":"codex-1","cwd":"/tmp/codex"}}"#,
        )
        .unwrap();

        // 4. ZCode
        let zcode_db_dir = home.join(".zcode/cli/db");
        fs::create_dir_all(&zcode_db_dir).unwrap();
        let z_conn = Connection::open(zcode_db_dir.join("db.sqlite")).unwrap();
        z_conn
            .execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY,
                    directory TEXT,
                    title TEXT,
                    time_updated INTEGER,
                    time_deleted INTEGER,
                    parent_id TEXT,
                    task_type TEXT
                );
                CREATE TABLE session_runtime_presence (
                    session_id TEXT NOT NULL,
                    owner_id TEXT NOT NULL,
                    process_id INTEGER NOT NULL,
                    PRIMARY KEY(session_id, owner_id)
                );
                INSERT INTO session VALUES
                  ('zc-1', '/tmp/zcode', 'ZCode Task', 1795510000000, NULL, NULL, 'interactive'),
                  ('zc-sub', '/tmp/zcode', 'Sub', 1795520000000, NULL, 'zc-1', 'subagent');
                INSERT INTO session_runtime_presence VALUES ('zc-1', 'owner-1', 7777);",
            )
            .unwrap();
        drop(z_conn);

        let all = discover_sessions(home, None, 20);
        assert_eq!(all.len(), 4);

        let agy = all.iter().find(|s| s.agent == AgentKind::Antigravity).unwrap();
        assert_eq!(agy.session_id, "agy-1");
        assert_eq!(agy.title, "First line preview");
        assert_eq!(agy.cwd, "/tmp/my proj");
        assert_eq!(agy.step_count, Some(12));
        assert!(agy.updated_at.contains('T'));

        let cl = all.iter().find(|s| s.agent == AgentKind::Claude).unwrap();
        assert_eq!(cl.session_id, "claude-1");
        assert_eq!(cl.title, "Claude AI Title");
        assert_eq!(cl.cwd, "/tmp/claude");

        let cx = all.iter().find(|s| s.agent == AgentKind::Codex).unwrap();
        assert_eq!(cx.session_id, "codex-1");
        assert_eq!(cx.title, "Build feature X");
        assert_eq!(cx.cwd, "/tmp/codex");

        let zc = all.iter().find(|s| s.agent == AgentKind::Zcode).unwrap();
        assert_eq!(zc.session_id, "zc-1");
        assert_eq!(zc.title, "ZCode Task");
        assert_eq!(zc.cwd, "/tmp/zcode");

        // Test lookup_session_id_for_terminal via ZCode foreground pid & Claude sessions/<pid>.json & cwd fallback
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::write(
            home.join(".claude/sessions/5555.json"),
            r#"{"pid":5555,"sessionId":"claude-from-pid"}"#,
        )
        .unwrap();

        let cl_term = HerdrTerminal {
            address: "t1".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["claude".into()],
            agent: None,
            cwd: "/tmp/other".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: Some(json!({ "pid": 5555, "argv": ["claude"] })),
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Claude, &cl_term),
            Some("claude-from-pid".into())
        );

        let zc_term = HerdrTerminal {
            address: "t2".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["zcode".into()],
            agent: None,
            cwd: "/tmp/other".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: Some(json!({ "pid": 7777 })),
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Zcode, &zc_term),
            Some("zc-1".into())
        );

        let cwd_term = HerdrTerminal {
            address: "t3".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["codex".into()],
            agent: None,
            cwd: "/tmp/codex".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: None,
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Codex, &cwd_term),
            Some("codex-1".into())
        );
    }

    #[test]
    fn active_projects_registry_parsing_and_matching_works() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj_a = tmp.path().join("project").join("agent_panel");
        let proj_a_sub = proj_a.join("web");
        let proj_similar = tmp.path().join("project").join("agent_panel_backup");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&proj_a_sub).unwrap();
        fs::create_dir_all(&proj_similar).unwrap();

        let reg_file = tmp.path().join("projects.json");
        assert!(read_active_project_dirs_from_file(&reg_file, &home).is_empty());

        let payload = json!({
            "projects": [
                { "dir": proj_a.display().to_string(), "time": "2026-11-24T12:00:00Z" },
                { "dir": format!("{}/", proj_a.display()), "time": "2026-11-24T12:01:00Z" }
            ]
        });
        fs::write(&reg_file, serde_json::to_string_pretty(&payload).unwrap()).unwrap();

        let dirs = read_active_project_dirs_from_file(&reg_file, &home);
        assert_eq!(dirs.len(), 1);
        assert!(is_cwd_in_active_projects(&proj_a.display().to_string(), &dirs));
        assert!(is_cwd_in_active_projects(
            &proj_a_sub.display().to_string(),
            &dirs
        ));
        // Similar prefix directory must NOT falsely match
        assert!(!is_cwd_in_active_projects(
            &proj_similar.display().to_string(),
            &dirs
        ));
        assert!(!is_cwd_in_active_projects("", &dirs));
    }

    #[test]
    fn delete_session_on_disk_removes_all_four_platforms_cleanly() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");

        // 1. Antigravity: target + sibling
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/agy-del/scratch")).unwrap();
        fs::create_dir_all(agy_dir.join("brain/agy-keep")).unwrap();
        fs::create_dir_all(agy_dir.join("annotations")).unwrap();
        fs::create_dir_all(agy_dir.join("presence")).unwrap();
        fs::write(agy_dir.join("conversations/agy-del.db"), b"del").unwrap();
        fs::write(agy_dir.join("conversations/agy-del.db-wal"), b"wal").unwrap();
        fs::write(agy_dir.join("conversations/agy-keep.db"), b"keep").unwrap();
        fs::write(agy_dir.join("brain/agy-del/scratch/a.txt"), b"x").unwrap();
        fs::write(agy_dir.join("annotations/agy-del.pbtxt"), b"ann").unwrap();
        fs::write(agy_dir.join("presence/agy-del.lock"), b"lk").unwrap();
        {
            let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT);
                 CREATE TABLE conversations_fts (conversation_id TEXT, title TEXT);
                 CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;",
            )
            .unwrap();
            conn.execute("INSERT INTO conversation_summaries VALUES ('agy-del', 'Del')", []).unwrap();
            conn.execute("INSERT INTO conversation_summaries VALUES ('agy-keep', 'Keep')", []).unwrap();
            conn.execute("INSERT INTO conversations_fts VALUES ('agy-del', 'Del')", []).unwrap();
            conn.execute("INSERT INTO conversation_parents VALUES ('child-1', 'agy-del')", []).unwrap();
        }
        let n = delete_session_on_disk(&home, AgentKind::Antigravity, "agy-del").unwrap();
        assert!(n >= 6);
        assert!(!agy_dir.join("conversations/agy-del.db").exists());
        assert!(!agy_dir.join("conversations/agy-del.db-wal").exists());
        assert!(!agy_dir.join("brain/agy-del").exists());
        assert!(!agy_dir.join("annotations/agy-del.pbtxt").exists());
        assert!(!agy_dir.join("presence/agy-del.lock").exists());
        assert!(agy_dir.join("conversations/agy-keep.db").exists());
        assert!(agy_dir.join("brain/agy-keep").exists());
        {
            let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
            let cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = 'agy-del'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cnt, 0);
            let keep_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM conversation_summaries WHERE conversation_id = 'agy-keep'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(keep_cnt, 1);
        }

        // 2. Claude: target + sibling
        let cl_proj = home.join(".claude/projects/-tmp-work");
        fs::create_dir_all(cl_proj.join("cl-del")).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::create_dir_all(home.join(".claude/file-history/cl-del")).unwrap();
        fs::write(
            cl_proj.join("cl-del.jsonl"),
            "{\"sessionId\":\"cl-del\",\"type\":\"user\"}\n",
        )
        .unwrap();
        fs::write(
            cl_proj.join("cl-keep.jsonl"),
            "{\"sessionId\":\"cl-keep\",\"type\":\"user\"}\n",
        )
        .unwrap();
        fs::write(
            home.join(".claude/sessions/1234.json"),
            "{\"pid\":1234,\"sessionId\":\"cl-del\"}",
        )
        .unwrap();
        let n = delete_session_on_disk(&home, AgentKind::Claude, "cl-del").unwrap();
        assert!(n >= 4);
        assert!(!cl_proj.join("cl-del.jsonl").exists());
        assert!(!cl_proj.join("cl-del").exists());
        assert!(!home.join(".claude/sessions/1234.json").exists());
        assert!(!home.join(".claude/file-history/cl-del").exists());
        assert!(cl_proj.join("cl-keep.jsonl").exists());

        // 3. Codex: target + child + sibling
        let cx_dir = home.join(".codex/sessions/2026/11/25");
        fs::create_dir_all(&cx_dir).unwrap();
        fs::write(
            cx_dir.join("rollout-del.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-del\",\"cwd\":\"/tmp\"}}\n",
        )
        .unwrap();
        fs::write(
            cx_dir.join("rollout-child.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-sub\",\"parent_thread_id\":\"cx-del\"}}\n",
        )
        .unwrap();
        fs::write(
            cx_dir.join("rollout-keep.jsonl"),
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"cx-keep\",\"cwd\":\"/tmp\"}}\n",
        )
        .unwrap();
        let n = delete_session_on_disk(&home, AgentKind::Codex, "cx-del").unwrap();
        assert_eq!(n, 2);
        assert!(!cx_dir.join("rollout-del.jsonl").exists());
        assert!(!cx_dir.join("rollout-child.jsonl").exists());
        assert!(cx_dir.join("rollout-keep.jsonl").exists());

        // 4. ZCode: target + sibling
        let zc_dir = home.join(".zcode/cli/db");
        fs::create_dir_all(&zc_dir).unwrap();
        {
            let conn = Connection::open(zc_dir.join("db.sqlite")).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT);
                 CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT REFERENCES session(id) ON DELETE CASCADE);",
            )
            .unwrap();
            conn.execute("INSERT INTO session VALUES ('zc-del', NULL, 'Del')", []).unwrap();
            conn.execute("INSERT INTO session VALUES ('zc-keep', NULL, 'Keep')", []).unwrap();
            conn.execute("INSERT INTO message VALUES ('m1', 'zc-del')", []).unwrap();
            conn.execute("INSERT INTO message VALUES ('m2', 'zc-keep')", []).unwrap();
        }
        let n = delete_session_on_disk(&home, AgentKind::Zcode, "zc-del").unwrap();
        assert_eq!(n, 1);
        {
            let conn = Connection::open(zc_dir.join("db.sqlite")).unwrap();
            let del_msgs: i64 = conn
                .query_row("SELECT COUNT(*) FROM message WHERE session_id = 'zc-del'", [], |r| r.get(0))
                .unwrap();
            let keep_msgs: i64 = conn
                .query_row("SELECT COUNT(*) FROM message WHERE session_id = 'zc-keep'", [], |r| r.get(0))
                .unwrap();
            assert_eq!(del_msgs, 0);
            assert_eq!(keep_msgs, 1);
        }

        // Invalid path traversal rejected
        assert!(delete_session_on_disk(&home, AgentKind::Antigravity, "../etc").is_err());
        assert!(delete_session_on_disk(&home, AgentKind::Gemini, "g1").is_err());
    }

    #[test]
    fn discover_antigravity_excludes_agent_name_and_nested_subagents() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_dir.join("conversations")).unwrap();
        for id in ["top-1", "orphan-self", "nested-1", "child-1"] {
            fs::write(agy_dir.join("conversations").join(format!("{id}.db")), b"conv").unwrap();
        }
        let conn = Connection::open(agy_dir.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT,
                preview TEXT,
                workspace_uris TEXT,
                last_modified_time TEXT,
                step_count INTEGER,
                parent_conversation_id TEXT,
                nesting_depth INTEGER,
                agent_name TEXT
            );
            INSERT INTO conversation_summaries VALUES
              ('top-1', 'Real Session', 'hello', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:00:00+00:00', 10, '', 0, ''),
              ('orphan-self', 'Subagent without parent', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:01:00+00:00', 5, '', 0, 'self'),
              ('nested-1', 'Nested subagent', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:02:00+00:00', 3, '', 1, ''),
              ('child-1', 'Normal child', 'dup', '[\"file:///tmp/zcode_cli\"]', '2026-11-25 06:03:00+00:00', 4, 'top-1', 1, 'coder');",
        )
        .unwrap();
        drop(conn);

        let sessions = discover_antigravity_sessions(home, 20);
        let ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, vec!["top-1"]);
    }

    #[test]
    fn read_active_project_dirs_prefers_codinghub_and_falls_back_to_multi_cli() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let legacy_dir = home.join(".config/multi-cli");
        fs::create_dir_all(&legacy_dir).unwrap();
        fs::write(
            legacy_dir.join("projects.json"),
            r#"{"projects":[{"dir":"/tmp/legacy-proj"}]}"#,
        )
        .unwrap();

        // When only legacy exists, fallback reads multi-cli/projects.json
        assert_eq!(
            read_active_project_dirs(home),
            vec![PathBuf::from("/tmp/legacy-proj")]
        );

        // When codinghub/projects.json exists, it takes precedence
        let ch_dir = home.join(".config/codinghub");
        fs::create_dir_all(&ch_dir).unwrap();
        fs::write(
            ch_dir.join("projects.json"),
            r#"{"projects":[{"dir":"/tmp/ch-proj"}]}"#,
        )
        .unwrap();
        assert_eq!(
            read_active_project_dirs(home),
            vec![PathBuf::from("/tmp/ch-proj")]
        );
    }

    #[test]
    fn kimi_resume_argv_and_short_flag_extraction_work() {
        assert!(supports_session_resume(AgentKind::Kimi));
        assert_eq!(
            build_resume_argv(AgentKind::Kimi, "kimi-s-1", true, &["--foo".into()]).unwrap(),
            vec!["kimi", "--auto", "--session", "kimi-s-1", "--foo"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Kimi, "kimi-s-1", false, &[]).unwrap(),
            vec!["kimi", "--session", "kimi-s-1"]
        );

        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Kimi,
                &["kimi".into(), "-S".into(), "kid-1".into()]
            ),
            Some("kid-1".into())
        );
        assert_eq!(
            extract_session_id_from_argv(AgentKind::Kimi, &["kimi".into(), "-S=kid-2".into()]),
            Some("kid-2".into())
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Kimi,
                &["kimi".into(), "--session".into(), "kid-3".into()]
            ),
            Some("kid-3".into())
        );
        assert_eq!(
            extract_session_id_from_argv(AgentKind::Kimi, &["kimi".into(), "--session=kid-4".into()]),
            Some("kid-4".into())
        );
        // `-S` parsing must stay Kimi-only so other platforms keep their old behavior.
        assert_eq!(
            extract_session_id_from_argv(AgentKind::Codex, &["codex".into(), "-S=cx-1".into()]),
            None
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &["codex".into(), "-S".into(), "cx-1".into()]
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude".into(), "-S".into(), "cl-1".into()]
            ),
            None
        );
    }

    #[test]
    fn discover_kimi_sessions_reads_state_json_and_index_with_dedup() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();

        // Real v2 layout: ~/.kimi-code/sessions/<wd_dir>/<session_dir>/state.json
        let wd_a = home.join(".kimi-code/sessions/wd_hash_a");
        let sess_alpha = wd_a.join("session_alpha");
        fs::create_dir_all(&sess_alpha).unwrap();
        fs::write(
            sess_alpha.join("state.json"),
            json!({
                "id": "alpha-1",
                "cwd": "/tmp/kimi-proj",
                "title": "Kimi Main Title",
                "createdAt": 1795509940000i64,
                "updatedAt": 1795510000000i64
            })
            .to_string(),
        )
        .unwrap();

        // Beta: state.json without id/cwd/title -> index sessionId/workDir + lastPrompt title.
        let sess_beta = wd_a.join("session_beta");
        fs::create_dir_all(&sess_beta).unwrap();
        fs::write(
            sess_beta.join("state.json"),
            json!({
                "lastPrompt": format!("{}\nsecond line", "b".repeat(100)),
                "createdAt": 1795520000i64
            })
            .to_string(),
        )
        .unwrap();

        // Gamma: not in index, state.json without usable fields -> dir-name fallbacks + mtime.
        let sess_gamma = home.join(".kimi-code/sessions/wd_gamma/gamma-3");
        fs::create_dir_all(&sess_gamma).unwrap();
        fs::write(sess_gamma.join("state.json"), r#"{"version":3}"#).unwrap();

        // Dedup: same id in two wd dirs -> keep the newer updatedAt.
        let sess_dup_old = home.join(".kimi-code/sessions/wd_hash_b/session_dup");
        fs::create_dir_all(&sess_dup_old).unwrap();
        fs::write(
            sess_dup_old.join("state.json"),
            json!({"id": "dup-1", "cwd": "/tmp/dup", "updatedAt": 1700000000000i64}).to_string(),
        )
        .unwrap();
        let sess_dup_new = home.join(".kimi-code/sessions/wd_hash_c/session_dup2");
        fs::create_dir_all(&sess_dup_new).unwrap();
        fs::write(
            sess_dup_new.join("state.json"),
            json!({"id": "dup-1", "cwd": "/tmp/dup", "updatedAt": 1700000900000i64}).to_string(),
        )
        .unwrap();

        // Oversized state.json (> 2 MiB) must not be read.
        let sess_big = home.join(".kimi-code/sessions/wd_hash_b/session_big");
        fs::create_dir_all(&sess_big).unwrap();
        fs::write(
            sess_big.join("state.json"),
            json!({"id": "big-1", "cwd": "/tmp/big", "pad": "x".repeat(2 * 1024 * 1024)})
                .to_string(),
        )
        .unwrap();

        // Index-only dirs outside the walk: absolute and tilde sessionDir forms.
        let sess_delta = tmp.path().join("elsewhere/session_delta");
        fs::create_dir_all(&sess_delta).unwrap();
        fs::write(
            sess_delta.join("state.json"),
            json!({"id": "delta-4", "cwd": "/tmp/delta-state", "updatedAt": 1795530000000i64})
                .to_string(),
        )
        .unwrap();
        let sess_eps = home.join("elsewhere/session_eps");
        fs::create_dir_all(&sess_eps).unwrap();
        fs::write(
            sess_eps.join("state.json"),
            json!({"id": "eps-5", "cwd": "/tmp/eps", "updatedAt": 1795540000000i64}).to_string(),
        )
        .unwrap();

        let sessions_root_abs = home.join(".kimi-code/sessions");
        let index_body = format!(
            concat!(
                "{{\"sessionId\":\"beta-2\",\"sessionDir\":\"wd_hash_a/session_beta\",\"workDir\":\"/tmp/kimi-workdir\"}}\n",
                "{{\"sessionId\":\"alpha-1\",\"sessionDir\":\"{alpha_abs}\",\"workDir\":\"/tmp/unused\"}}\n",
                "{{\"sessionId\":\"delta-4\",\"sessionDir\":\"{delta_abs}\",\"workDir\":\"/tmp/delta-work\"}}\n",
                "{{\"sessionId\":\"eps-5\",\"sessionDir\":\"~/elsewhere/session_eps\",\"workDir\":\"\"}}\n",
                "corrupt-not-json\n",
                "\n"
            ),
            alpha_abs = sessions_root_abs.join("wd_hash_a/session_alpha").display(),
            delta_abs = sess_delta.display(),
        );
        fs::write(home.join(".kimi-code/session_index.jsonl"), index_body).unwrap();

        let sessions = discover_kimi_sessions(home, 50);
        let mut ids: Vec<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec![
                "alpha-1", "beta-2", "delta-4", "dup-1", "eps-5", "gamma-3", "session_big"
            ]
        );

        let find = |id: &str| sessions.iter().find(|s| s.session_id == id).unwrap();
        let alpha = find("alpha-1");
        assert_eq!(alpha.title, "Kimi Main Title");
        assert_eq!(alpha.cwd, "/tmp/kimi-proj");
        assert_eq!(alpha.step_count, None);
        assert_eq!(
            alpha.updated_at,
            DateTime::<Utc>::from_timestamp_millis(1795510000000)
                .unwrap()
                .to_rfc3339()
        );

        let beta = find("beta-2");
        assert_eq!(beta.cwd, "/tmp/kimi-workdir");
        assert_eq!(format!("{}\u{2026}", "b".repeat(79)), beta.title);
        assert_eq!(
            beta.updated_at,
            DateTime::<Utc>::from_timestamp(1795520000, 0)
                .unwrap()
                .to_rfc3339()
        );

        let gamma = find("gamma-3");
        assert_eq!(gamma.title, "gamma-3");
        assert_eq!(gamma.cwd, "");
        assert!(gamma.updated_at.contains('T'));

        let dup = find("dup-1");
        assert_eq!(dup.cwd, "/tmp/dup");
        assert_eq!(
            dup.updated_at,
            DateTime::<Utc>::from_timestamp_millis(1700000900000)
                .unwrap()
                .to_rfc3339()
        );

        let delta = find("delta-4");
        assert_eq!(delta.cwd, "/tmp/delta-state");
        assert_eq!(delta.title, "delta-4");
        assert_eq!(
            delta.updated_at,
            DateTime::<Utc>::from_timestamp_millis(1795530000000)
                .unwrap()
                .to_rfc3339()
        );

        let eps = find("eps-5");
        assert_eq!(eps.cwd, "/tmp/eps");
        assert_eq!(eps.title, "eps-5");

        // Sorted desc by updated_at (stable sort permits equal neighbors); limit truncates
        // the sorted prefix.
        for pair in sessions.windows(2) {
            assert_ne!(
                compare_timestamps_desc(&pair[0].updated_at, &pair[1].updated_at),
                std::cmp::Ordering::Greater
            );
        }
        let top2 = discover_kimi_sessions(home, 2);
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].session_id, sessions[0].session_id);
        assert_eq!(top2[1].session_id, sessions[1].session_id);

        // Wired into discover_sessions for both filtered and unfiltered scans.
        let via_filter = discover_sessions(home, Some(AgentKind::Kimi), 50);
        assert_eq!(via_filter.len(), sessions.len());
        let unfiltered = discover_sessions(home, None, 50);
        assert_eq!(
            unfiltered
                .iter()
                .filter(|s| s.agent == AgentKind::Kimi)
                .count(),
            sessions.len()
        );
    }

    #[test]
    fn kimi_lookup_matches_lock_pid_then_cwd_fallback() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let sess = home.join(".kimi-code/sessions/wd_1/kim-1");
        fs::create_dir_all(&sess).unwrap();
        fs::write(
            sess.join("state.json"),
            json!({"id": "kim-1", "cwd": "/tmp/kimi-cwd", "updatedAt": 1795510000000i64})
                .to_string(),
        )
        .unwrap();
        let locks = home.join(".kimi-code/locks/sessions");
        fs::create_dir_all(&locks).unwrap();
        // Real lock layout: only `pid` is consulted; other keys are ignored.
        fs::write(
            locks.join("kim-1.lock"),
            json!({
                "pid": 4242,
                "token": "tok",
                "hostname": "h",
                "startedAt": 1795510000000i64,
                "clientIdentity": "ci",
                "clientDisplayName": "cd",
                "version": 2
            })
            .to_string(),
        )
        .unwrap();
        fs::write(locks.join("other-9.lock"), json!({"pid": 1111}).to_string()).unwrap();

        let lock_term = HerdrTerminal {
            address: "k1".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["kimi".into()],
            agent: None,
            cwd: "/nowhere".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: Some(json!({"pid": 4242, "argv": ["kimi", "--auto"]})),
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Kimi, &lock_term),
            Some("kim-1".into())
        );

        let cwd_term = HerdrTerminal {
            address: "k2".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["kimi".into()],
            agent: None,
            cwd: "/tmp/kimi-cwd".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: Some(json!({"pid": 9999})),
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Kimi, &cwd_term),
            Some("kim-1".into())
        );

        let miss_term = HerdrTerminal {
            address: "k3".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["kimi".into()],
            agent: None,
            cwd: "/unrelated".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: Some(json!({"pid": 9999})),
        };
        assert_eq!(
            lookup_session_id_for_terminal(home, AgentKind::Kimi, &miss_term),
            None
        );
    }

    #[test]
    fn delete_kimi_session_removes_dir_lock_and_filters_index() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let wd_a = home.join(".kimi-code/sessions/wd_a");
        fs::create_dir_all(wd_a.join("kim-del/agents/main")).unwrap();
        fs::write(wd_a.join("kim-del/state.json"), b"{}").unwrap();
        fs::write(wd_a.join("kim-del/agents/main/wire.jsonl"), b"line\n").unwrap();
        fs::create_dir_all(wd_a.join("kim-keep")).unwrap();
        fs::write(wd_a.join("kim-keep/state.json"), b"{}").unwrap();

        // Symlink named like the session must be refused, target untouched.
        let outside = tmp.path().join("outside-real");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"data").unwrap();
        let wd_c = home.join(".kimi-code/sessions/wd_c");
        fs::create_dir_all(&wd_c).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, wd_c.join("kim-del")).unwrap();

        let locks = home.join(".kimi-code/locks/sessions");
        fs::create_dir_all(&locks).unwrap();
        fs::write(locks.join("kim-del.lock"), json!({"pid": 1}).to_string()).unwrap();
        fs::write(locks.join("kim-keep.lock"), json!({"pid": 2}).to_string()).unwrap();

        let index = home.join(".kimi-code/session_index.jsonl");
        fs::write(
            &index,
            concat!(
                "{\"sessionId\":\"kim-del\",\"sessionDir\":\"x\",\"workDir\":\"y\"}\n",
                "\n",
                "{\"sessionId\":\"kim-keep\",\"sessionDir\":\"a\",\"workDir\":\"b\"}\n",
                "corrupt-not-json\n",
                "{\"sessionId\":\"kim-del\",\"sessionDir\":\"z\",\"workDir\":\"w\"}\n"
            ),
        )
        .unwrap();

        let n = delete_session_on_disk(home, AgentKind::Kimi, "kim-del").unwrap();
        // 1 session dir + 1 lock + 2 index lines.
        assert_eq!(n, 4);
        assert!(!wd_a.join("kim-del").exists());
        assert!(wd_a.join("kim-keep").exists());
        assert!(!locks.join("kim-del.lock").exists());
        assert!(locks.join("kim-keep.lock").exists());
        assert_eq!(
            fs::read_to_string(&index).unwrap(),
            "{\"sessionId\":\"kim-keep\",\"sessionDir\":\"a\",\"workDir\":\"b\"}\ncorrupt-not-json\n"
        );
        #[cfg(unix)]
        {
            assert!(wd_c.join("kim-del").exists());
            assert!(outside.join("keep.txt").exists());
        }

        // Out-of-bounds removal is refused outright.
        assert_eq!(
            remove_real_dir_if_exists(&outside, &wd_c).unwrap(),
            false
        );
        assert!(outside.join("keep.txt").exists());

        assert!(delete_session_on_disk(home, AgentKind::Kimi, "../evil").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn delete_kimi_session_refuses_symlinked_wd_dir_and_sessions_root() {
        let outside = tempdir().unwrap();
        let victim = outside.path().join("kim-escape");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("state.json"), b"{}").unwrap();

        // AT2.1: wd dir is a symlink escaping the sessions root — refuse, victim intact.
        let home = tempdir().unwrap();
        let kimi = home.path().join(".kimi-code");
        let sessions = kimi.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        std::os::unix::fs::symlink(outside.path(), sessions.join("wd_link")).unwrap();

        let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
        assert_eq!(removed, 0);
        assert!(victim.join("state.json").exists());
        assert!(sessions.join("wd_link").exists());

        // AT2.1: the sessions root itself is a symlink to an outside tree — refuse too.
        let outside_sessions = tempdir().unwrap();
        let escaped = outside_sessions.path().join("wd_real").join("kim-escape");
        fs::create_dir_all(&escaped).unwrap();
        fs::write(escaped.join("state.json"), b"{}").unwrap();

        let home2 = tempdir().unwrap();
        let kimi2 = home2.path().join(".kimi-code");
        fs::create_dir_all(&kimi2).unwrap();
        std::os::unix::fs::symlink(outside_sessions.path(), kimi2.join("sessions")).unwrap();

        let removed2 = delete_session_on_disk(home2.path(), AgentKind::Kimi, "kim-escape").unwrap();
        assert_eq!(removed2, 0);
        assert!(escaped.join("state.json").exists());
        assert!(kimi2.join("sessions").exists());
    }

    #[test]
    #[cfg(unix)]
    fn delete_kimi_session_refuses_symlinked_lock_chain_and_index() {
        let outside = tempdir().unwrap();
        let outside_locks = outside.path().join("outside_locks");
        fs::create_dir_all(&outside_locks).unwrap();
        fs::write(outside_locks.join("kim-escape.lock"), b"lock").unwrap();
        let outside_index = outside.path().join("index.jsonl");
        let index_bytes = b"{\"sessionId\":\"kim-escape\",\"sessionDir\":\"x\",\"workDir\":\"y\"}\n".to_vec();
        fs::write(&outside_index, &index_bytes).unwrap();

        // AT2.2: locks/sessions and the index are symlinks escaping the kimi root.
        let home = tempdir().unwrap();
        let kimi = home.path().join(".kimi-code");
        let locks = kimi.join("locks");
        fs::create_dir_all(&locks).unwrap();
        std::os::unix::fs::symlink(&outside_locks, locks.join("sessions")).unwrap();
        std::os::unix::fs::symlink(&outside_index, kimi.join("session_index.jsonl")).unwrap();

        let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
        assert_eq!(removed, 0);
        assert!(locks.join("sessions").exists());
        assert!(outside_locks.join("kim-escape.lock").exists());
        assert_eq!(fs::read(&outside_index).unwrap(), index_bytes);

        // AT2.2: a real lock file that is itself a symlink must survive with its target.
        let home2 = tempdir().unwrap();
        let real_locks = home2.path().join(".kimi-code/locks/sessions");
        fs::create_dir_all(&real_locks).unwrap();
        let target_lock = outside.path().join("kim-target.lock");
        fs::write(&target_lock, b"target").unwrap();
        std::os::unix::fs::symlink(&target_lock, real_locks.join("kim-escape.lock")).unwrap();

        let removed2 = delete_session_on_disk(home2.path(), AgentKind::Kimi, "kim-escape").unwrap();
        assert_eq!(removed2, 0);
        assert!(real_locks.join("kim-escape.lock").exists());
        assert_eq!(fs::read(&target_lock).unwrap(), b"target".to_vec());
    }

    #[test]
    #[cfg(unix)]
    fn delete_kimi_session_refuses_symlinked_kimi_root() {
        let outside = tempdir().unwrap();
        let kimi_root = outside.path().join(".kimi-code");
        let wd = kimi_root.join("sessions/wd_real");
        fs::create_dir_all(wd.join("kim-escape")).unwrap();
        fs::write(wd.join("kim-escape/state.json"), b"{}").unwrap();
        fs::create_dir_all(kimi_root.join("locks/sessions")).unwrap();
        fs::write(kimi_root.join("locks/sessions/kim-escape.lock"), b"lock").unwrap();
        let index_line = b"{\"sessionId\":\"kim-escape\"}\n".to_vec();
        fs::write(kimi_root.join("session_index.jsonl"), &index_line).unwrap();

        // AT1.1: the kimi root itself must not be followed through a symlink.
        let home = tempdir().unwrap();
        std::os::unix::fs::symlink(&kimi_root, home.path().join(".kimi-code")).unwrap();

        let removed = delete_session_on_disk(home.path(), AgentKind::Kimi, "kim-escape").unwrap();
        assert_eq!(removed, 0);
        assert!(wd.join("kim-escape/state.json").exists());
        assert!(kimi_root.join("locks/sessions/kim-escape.lock").exists());
        assert_eq!(fs::read(kimi_root.join("session_index.jsonl")).unwrap(), index_line);
    }
}
