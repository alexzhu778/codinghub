use super::*;

pub(crate) fn pi_session_files(user_home: &Path) -> Vec<(PathBuf, SystemTime)> {
    collect_pi_session_files(&user_home.join(".pi").join("agent").join("sessions"))
}

pub(crate) fn collect_pi_session_files(root: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(entries) = fs::read_dir(root) else {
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

pub(crate) fn parse_pi_session_file(path: &Path, mtime: SystemTime) -> Option<DiscoveredSession> {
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
        profile_name: None,
        profile_id: None,
        resumable: true,
        unresumable_reason: None,
        resume_uses_native_account: false,
    })
}

pub(crate) fn discover_pi_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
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

/// Precise Pi session-file match for deletion (B6-01): never substring-match
/// the file name. A file matches only when its first line is a JSON
/// `{"type":"session","id":sid}` header with `id == sid`, or — headless
/// fallback — when the `file_stem` tail after the last `_` (the whole stem
/// when it contains no `_`) strictly equals `sid`. Symlinked files are
/// skipped entirely.
pub(crate) fn pi_session_file_matches_sid(path: &Path, sid: &str) -> bool {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return false;
            }
        }
        Err(_) => return false,
    }
    // Header check: strictly the first line (mirrors `parse_pi_session_file`
    // header semantics without scanning the whole file).
    if let Ok(file) = File::open(path) {
        let mut lines = BufReader::new(file).lines();
        if let Some(Ok(first)) = lines.next() {
            if let Ok(val) = serde_json::from_str::<Value>(first.trim()) {
                if val.get("type").and_then(Value::as_str) == Some("session") {
                    return val.get("id").and_then(Value::as_str) == Some(sid);
                }
            }
        }
    }
    // Headless fallback: strict file_stem tail equality (never substring).
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let tail = stem
        .rsplit_once('_')
        .map(|(_, tail)| tail)
        .unwrap_or(stem);
    tail == sid
}

#[cfg(test)]
pub(crate) fn delete_pi_session(user_home: &Path, sid: &str) -> Result<usize> {
    let sessions_root = user_home.join(".pi").join("agent").join("sessions");
    delete_pi_session_at_sessions_root(&sessions_root, sid)
}

pub(crate) fn delete_pi_session_at_sessions_root(sessions_root: &Path, sid: &str) -> Result<usize> {
    let mut removed = 0usize;
    let mut companions: Vec<(PathBuf, String)> = Vec::new();
    for (path, _mtime) in collect_pi_session_files(sessions_root) {
        if !pi_session_file_matches_sid(&path, sid) {
            continue;
        }
        // Collect the companion directory stem before deleting the .jsonl so a
        // non-standard file name still maps back to its `<stem>/` directory.
        if let (Some(proj_dir), Some(stem)) = (
            path.parent().map(Path::to_path_buf),
            path.file_stem().and_then(|s| s.to_str()),
        ) {
            if is_safe_pi_session_stem(stem) {
                companions.push((proj_dir, stem.to_string()));
            }
        }
        if remove_file_if_exists(&path)? {
            removed += 1;
        }
    }

    for (proj_dir, stem) in companions {
        if remove_real_dir_if_exists(&proj_dir.join(&stem), &proj_dir)? {
            removed += 1;
        }
        removed += remove_pi_session_artifacts(&proj_dir, &stem)?;
    }
    Ok(removed)
}

// A session stem is only usable as a single path component inside its project
// directory: non-empty, no traversal/separators, and never the artifacts dir.
pub(crate) fn is_safe_pi_session_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem != "subagent-artifacts"
        && !stem.contains('/')
        && !stem.contains('\\')
        && !stem.contains("..")
}

// Removes only the `subagent-artifacts/` entries owned by one session stem:
// exact `<stem>` or names starting with `<stem>-`, `<stem>_`, `<stem>.`.
// Symlinks (including the artifacts dir itself) are never followed or removed.
pub(crate) fn remove_pi_session_artifacts(proj_dir: &Path, stem: &str) -> Result<usize> {
    let artifacts_dir = proj_dir.join("subagent-artifacts");
    let Ok(meta) = fs::symlink_metadata(&artifacts_dir) else {
        return Ok(0);
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(0);
    }
    let Ok(entries) = fs::read_dir(&artifacts_dir) else {
        return Ok(0);
    };
    let dash = format!("{stem}-");
    let underscore = format!("{stem}_");
    let dot = format!("{stem}.");
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name != stem
            && !name.starts_with(&dash)
            && !name.starts_with(&underscore)
            && !name.starts_with(&dot)
        {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_file() {
            if remove_file_if_exists(&path)? {
                removed += 1;
            }
        } else if meta.file_type().is_dir() && remove_real_dir_if_exists(&path, &artifacts_dir)? {
            removed += 1;
        }
    }
    Ok(removed)
}
