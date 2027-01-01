use super::*;

pub(crate) fn collect_codex_rollouts(dir: &Path, out: &mut Vec<(PathBuf, SystemTime)>) {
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

pub(crate) fn collect_codex_rollouts_host(
    dir: &Path,
    out: &mut Vec<(PathBuf, SystemTime)>,
    visited_dirs: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    let canon_dir = normalize_path_for_match(dir);
    if !visited_dirs.insert(canon_dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if path.is_dir() {
                collect_codex_rollouts_host(&path, out, visited_dirs, depth + 1);
            } else if path.is_file() {
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                    out.push((path.clone(), file_mtime(&path)));
                }
            }
            continue;
        }
        if meta.is_dir() {
            collect_codex_rollouts_host(&path, out, visited_dirs, depth + 1);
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

pub(crate) fn extract_codex_response_user_text(payload: &Value) -> Option<String> {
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

pub(crate) fn discover_codex_sessions_with_accounts(
    user_home: &Path,
    lookup: &AccountLookupIndex,
    limit: usize,
) -> Vec<DiscoveredSession> {
    let mut all = Vec::new();
    let host_codex = user_home.join(".codex");
    let host_sessions = host_codex.join("sessions");
    all.extend(discover_codex_sessions_in_dir_with_profile(
        &host_sessions,
        limit,
        false,
        &|path| {
            lookup.resolve_host_profile_and_id(
                AgentKind::Codex,
                &host_codex,
                &host_codex,
                path,
                &[],
                false,
            )
        },
    ));
    for iso in lookup.isolated_for(AgentKind::Codex) {
        let iso_sessions = iso.account_dir.join("sessions");
        all.extend(discover_codex_sessions_in_dir_with_profile(
            &iso_sessions,
            limit,
            true,
            &|_| (iso.ownership.as_option(), iso.profile_id_if_unique()),
        ));
    }
    merge_agent_sessions(all, limit)
}

pub(crate) fn discover_codex_sessions_in_dir(sessions_dir: &Path, limit: usize) -> Vec<DiscoveredSession> {
    discover_codex_sessions_in_dir_with_profile(sessions_dir, limit, true, &|_| (None, None))
}

pub(crate) fn discover_codex_sessions_in_dir_with_profile(
    sessions_dir: &Path,
    limit: usize,
    is_isolated: bool,
    resolve_profile: &dyn Fn(&Path) -> (Option<String>, Option<String>),
) -> Vec<DiscoveredSession> {
    if is_isolated {
        let dir_ok = fs::symlink_metadata(sessions_dir)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        if !dir_ok {
            return Vec::new();
        }
    } else if !sessions_dir.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    if is_isolated {
        collect_codex_rollouts(sessions_dir, &mut files);
    } else {
        collect_codex_rollouts_host(sessions_dir, &mut files, &mut HashSet::new(), 0);
    }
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
        let (profile_name, profile_id) = resolve_profile(&path);

        let rollout_provider = payload
            .get("model_provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                let parent = sessions_dir.parent()?;
                read_codex_thread_provider_from_sqlite(parent, &sid)
            });
        let is_third_party_codex = rollout_provider
            .as_deref()
            .is_some_and(|p| !p.eq_ignore_ascii_case("openai"));
        let (resumable, unresumable_reason) = if is_third_party_codex {
            (false, Some("Codex 第三方 API 历史会话不支持恢复".to_string()))
        } else {
            (true, None)
        };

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
            profile_name,
            profile_id,
            resumable,
            unresumable_reason,
            resume_uses_native_account: false,
        });
        if out.len() >= limit {
            break;
        }
    }

    out
}

pub(crate) fn delete_codex_session_in_sessions_dir(sessions_dir: &Path, sid: &str) -> Result<usize> {
    if !is_real_dir_no_symlink(sessions_dir) {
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

fn read_codex_thread_provider_from_sqlite(codex_root: &Path, session_id: &str) -> Option<String> {
    let entries = fs::read_dir(codex_root).ok()?;
    for ent in entries.flatten() {
        let p = ent.path();
        let name = ent.file_name();
        let name_s = name.to_string_lossy();
        if p.is_file() && name_s.starts_with("state_") && name_s.ends_with(".sqlite") {
            let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if let Ok(conn) = rusqlite::Connection::open_with_flags(&p, flags) {
                if let Ok(prov) = conn.query_row(
                    "SELECT model_provider FROM threads WHERE id = ?1 LIMIT 1",
                    rusqlite::params![session_id],
                    |r| r.get::<_, String>(0),
                ) {
                    let trimmed = prov.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
        }
    }
    None
}
