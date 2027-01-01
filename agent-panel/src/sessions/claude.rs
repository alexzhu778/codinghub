use super::*;

pub(crate) fn load_claude_sessions_cwd_map(claude_dir: &Path, is_isolated: bool) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let sessions_dir = claude_dir.join("sessions");
    if is_isolated {
        let ok = fs::symlink_metadata(&sessions_dir)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if !ok {
            return map;
        }
    }
    let Ok(entries) = fs::read_dir(&sessions_dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_ok = if is_isolated {
            fs::symlink_metadata(&path)
                .map(|m| m.is_file() && !m.file_type().is_symlink())
                .unwrap_or(false)
        } else {
            path.is_file()
        };
        if !file_ok || path.extension().and_then(|s| s.to_str()) != Some("json") {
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

pub(crate) fn extract_claude_user_text(val: &Value) -> Option<String> {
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

pub(crate) fn decode_claude_project_dir_name(dir_name: &str) -> Option<String> {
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

pub(crate) fn discover_claude_sessions_with_accounts(
    user_home: &Path,
    lookup: &AccountLookupIndex,
    limit: usize,
) -> Vec<DiscoveredSession> {
    let mut all = Vec::new();
    let host_claude = user_home.join(".claude");
    all.extend(discover_claude_sessions_at(
        &host_claude,
        limit,
        false,
        &|path| {
            lookup.resolve_host_profile_and_id(
                AgentKind::Claude,
                &host_claude,
                &host_claude,
                path,
                &[],
                false,
            )
        },
    ));
    for iso in lookup.isolated_for(AgentKind::Claude) {
        all.extend(discover_claude_sessions_at(
            &iso.account_dir,
            limit,
            true,
            &|_| (iso.ownership.as_option(), iso.profile_id_if_unique()),
        ));
    }
    merge_agent_sessions(all, limit)
}

pub(crate) fn discover_claude_sessions_at(
    claude_dir: &Path,
    limit: usize,
    is_isolated: bool,
    resolve_profile: &dyn Fn(&Path) -> (Option<String>, Option<String>),
) -> Vec<DiscoveredSession> {
    let projects_dir = claude_dir.join("projects");
    if is_isolated {
        let dir_ok = fs::symlink_metadata(&projects_dir)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if !dir_ok {
            return Vec::new();
        }
    }
    let Ok(project_entries) = fs::read_dir(&projects_dir) else {
        return Vec::new();
    };

    let mut files: Vec<(PathBuf, SystemTime)> = Vec::new();
    for proj_entry in project_entries.flatten() {
        let proj_path = proj_entry.path();
        let proj_ok = if is_isolated {
            fs::symlink_metadata(&proj_path)
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
        } else {
            proj_path.is_dir()
        };
        if !proj_ok {
            continue;
        }
        let Ok(file_entries) = fs::read_dir(&proj_path) else {
            continue;
        };
        for file_entry in file_entries.flatten() {
            let path = file_entry.path();
            let file_ok = if is_isolated {
                fs::symlink_metadata(&path)
                    .map(|m| m.is_file() && !m.file_type().is_symlink())
                    .unwrap_or(false)
            } else {
                path.is_file()
            };
            if !file_ok {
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
    let session_cwd_map = load_claude_sessions_cwd_map(claude_dir, is_isolated);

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
        let (profile_name, profile_id) = resolve_profile(&path);
        let resume_uses_native_account = claude_transcript_tail_uses_third_party_model(&path);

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
            profile_name,
            profile_id,
            resumable: true,
            unresumable_reason: None,
            resume_uses_native_account,
        });
        if out.len() >= limit {
            break;
        }
    }

    out
}

pub(crate) fn claude_jsonl_matches_sid(path: &Path, sid: &str) -> bool {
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

/// Deletes one Claude session inside a single claude config dir (`~/.claude`,
/// `~/.config/claude`, a zero-copy secondary account dir, or an isolated
/// instance dir). Symlinked roots/projects/files are refused outright.
pub(crate) fn delete_claude_session_in_dir(claude_dir: &Path, sid: &str) -> Result<usize> {
    if !is_real_dir_no_symlink(claude_dir) {
        return Ok(0);
    }
    let projects_dir = claude_dir.join("projects");
    let mut removed = 0usize;

    if is_real_dir_no_symlink(&projects_dir) {
        if let Ok(project_entries) = fs::read_dir(&projects_dir) {
            for proj_entry in project_entries.flatten() {
                let proj_path = proj_entry.path();
                if !is_real_dir_no_symlink(&proj_path) {
                    continue;
                }
                if let Ok(entries) = fs::read_dir(&proj_path) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let is_real_file = fs::symlink_metadata(&path)
                            .map(|m| m.is_file() && !m.file_type().is_symlink())
                            .unwrap_or(false);
                        if is_real_file
                            && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                            && claude_jsonl_matches_sid(&path, sid)
                            && remove_real_regular_file_if_exists(&path)?
                        {
                            removed += 1;
                        }
                    }
                }
                if remove_real_dir_if_exists(&proj_path.join(sid), &proj_path)? {
                    removed += 1;
                }
            }
        }
    }

    let sessions_dir = claude_dir.join("sessions");
    if is_real_dir_no_symlink(&sessions_dir) {
        if let Ok(entries) = fs::read_dir(&sessions_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let is_real_file = fs::symlink_metadata(&path)
                    .map(|m| m.is_file() && !m.file_type().is_symlink())
                    .unwrap_or(false);
                if !is_real_file || path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if val.get("sessionId").and_then(Value::as_str).map(str::trim) == Some(sid)
                            && remove_real_regular_file_if_exists(&path)?
                        {
                            removed += 1;
                        }
                    }
                }
            }
        }
    }

    let file_history_dir = claude_dir.join("file-history");
    if is_real_dir_no_symlink(&file_history_dir)
        && remove_real_dir_if_exists(&file_history_dir.join(sid), &file_history_dir)?
    {
        removed += 1;
    }

    Ok(removed)
}

/// D-112 (D-103 修订)：有界读取 Claude 会话 JSONL 尾部（最多 64 KiB），检查最后一条
/// 真实 assistant 消息的 `message.model`：若非空、不等于 `<synthetic>` 且不以 `claude`
/// 开头，则判定该历史会话曾使用第三方 API，恢复前需提醒用户将改用原生账号额度。
pub(crate) fn claude_transcript_tail_uses_third_party_model(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const MAX_TAIL_BYTES: u64 = 64 * 1024;
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut buf = Vec::with_capacity((len - start) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        // 丢弃可能截断的首行片段
        let _ = lines.next();
    }
    for line in lines.rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let is_assistant = val.get("type").and_then(Value::as_str) == Some("assistant")
            || val.pointer("/message/role").and_then(Value::as_str) == Some("assistant");
        if !is_assistant {
            continue;
        }
        let Some(model) = val
            .pointer("/message/model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("<synthetic>"))
        else {
            continue;
        };
        return !model.to_ascii_lowercase().starts_with("claude");
    }
    false
}
