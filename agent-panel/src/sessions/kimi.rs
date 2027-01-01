use super::*;

/// Kimi Code v2 millisecond epoch (accepts seconds-level values below 10^12).
pub(crate) fn kimi_timestamp_to_rfc3339(ts: i64) -> Option<String> {
    if ts >= 1_000_000_000_000 {
        DateTime::<Utc>::from_timestamp_millis(ts).map(|dt| dt.to_rfc3339())
    } else if ts > 0 {
        DateTime::<Utc>::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
    } else {
        None
    }
}

pub(crate) fn discover_kimi_sessions_with_accounts(
    user_home: &Path,
    lookup: &AccountLookupIndex,
    limit: usize,
) -> Vec<DiscoveredSession> {
    let mut all = Vec::new();
    let kimi_primary = user_home.join(".kimi-code");
    let kimi_fallback = user_home.join(".kimi");

    all.extend(discover_kimi_sessions_at_root(
        &kimi_primary,
        user_home,
        limit,
        false,
        &|dir, index_path| {
            let allow_external = !dir.starts_with(&kimi_primary);
            let extra = if allow_external {
                &[index_path][..]
            } else {
                &[]
            };
            lookup.resolve_host_profile_and_id(
                AgentKind::Kimi,
                &kimi_primary,
                &kimi_primary,
                dir,
                extra,
                allow_external,
            )
        },
    ));

    let norm_primary = normalize_path_for_match(&kimi_primary);
    let norm_fallback = normalize_path_for_match(&kimi_fallback);
    let fallback_is_isolated = lookup
        .isolated_for(AgentKind::Kimi)
        .iter()
        .any(|e| e.norm_dir == norm_fallback);
    if kimi_fallback.is_dir() && norm_fallback != norm_primary && !fallback_is_isolated {
        all.extend(discover_kimi_sessions_at_root(
            &kimi_fallback,
            user_home,
            limit,
            false,
            &|dir, index_path| {
                let allow_external = !dir.starts_with(&kimi_fallback);
                let extra = if allow_external {
                    &[index_path][..]
                } else {
                    &[]
                };
                lookup.resolve_host_profile_and_id(
                    AgentKind::Kimi,
                    &kimi_fallback,
                    &kimi_fallback,
                    dir,
                    extra,
                    allow_external,
                )
            },
        ));
    }

    for iso in lookup.isolated_for(AgentKind::Kimi) {
        all.extend(discover_kimi_sessions_at_root(
            &iso.account_dir,
            user_home,
            limit,
            true,
            &|_, _| (iso.ownership.as_option(), iso.profile_id_if_unique()),
        ));
    }

    merge_agent_sessions(all, limit)
}

#[cfg(test)]
pub(crate) fn discover_kimi_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let lookup = AccountLookupIndex::build(user_home, &[]);
    discover_kimi_sessions_with_accounts(user_home, &lookup, limit)
}

/// Read-only discovery of Kimi Code v2 sessions under `<kimi_root>`:
/// - `<sessions>/<wd_dir>/<session_dir>/state.json` (size-guarded, `wire.jsonl` is never read);
/// - `session_index.jsonl` entries whose `sessionDir` exists but was not covered by the walk.
pub(crate) fn discover_kimi_sessions_at_root(
    kimi_root: &Path,
    tilde_home: &Path,
    limit: usize,
    is_isolated: bool,
    resolve_profile: &dyn Fn(&Path, &Path) -> (Option<String>, Option<String>),
) -> Vec<DiscoveredSession> {
    let sessions_root = kimi_root.join("sessions");

    // (a) Two-level walk `<sessions>/<wd_dir>/<session_dir>`.
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut seen_dirs: Vec<PathBuf> = Vec::new();
    let walk_sessions_root = if is_isolated {
        fs::symlink_metadata(&sessions_root)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false)
    } else {
        true
    };
    if walk_sessions_root {
        if let Ok(wd_entries) = fs::read_dir(&sessions_root) {
            for wd in wd_entries.flatten() {
                let wd_path = wd.path();
                let wd_ok = if is_isolated {
                    fs::symlink_metadata(&wd_path)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false)
                } else {
                    wd_path.is_dir()
                };
                if !wd_ok {
                    continue;
                }
                if let Ok(sess_entries) = fs::read_dir(&wd_path) {
                    for sess in sess_entries.flatten() {
                        let sess_path = sess.path();
                        let sess_ok = if is_isolated {
                            fs::symlink_metadata(&sess_path)
                                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                                .unwrap_or(false)
                        } else {
                            sess_path.is_dir()
                        };
                        if !sess_ok {
                            continue;
                        }
                        seen_dirs.push(normalize_path_for_match(&sess_path));
                        candidates.push(sess_path);
                    }
                }
            }
        }
    }

    // (b) session_index.jsonl: normalized sessionDir -> (sessionId, workDir); relative and
    // tilde `sessionDir` values are resolved, absolute ones are taken as-is.
    let mut index_by_dir: HashMap<PathBuf, (String, String)> = HashMap::new();
    let index_path = kimi_root.join("session_index.jsonl");
    let allow_index = if is_isolated {
        fs::symlink_metadata(&index_path)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
    } else {
        true
    };
    if allow_index {
        if let Ok(file) = File::open(&index_path) {
            let canon_kimi_root = is_isolated.then(|| fs::canonicalize(kimi_root).ok()).flatten();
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
                let expanded = expand_tilde_path(dir_raw, tilde_home);
                let resolved = if expanded.is_absolute() {
                    expanded
                } else {
                    sessions_root.join(expanded)
                };
                let dir_ok = if is_isolated {
                    let non_symlink_dir = fs::symlink_metadata(&resolved)
                        .map(|m| m.is_dir() && !m.file_type().is_symlink())
                        .unwrap_or(false);
                    let within_root = match (&canon_kimi_root, fs::canonicalize(&resolved)) {
                        (Some(root), Ok(res)) => res.starts_with(root),
                        _ => false,
                    };
                    non_symlink_dir && within_root
                } else {
                    resolved.is_dir()
                };
                if !dir_ok {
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
    }

    let mut out = Vec::with_capacity(candidates.len());
    for dir in candidates {
        let index_fields = index_by_dir.get(&normalize_path_for_match(&dir));
        let state_path = dir.join("state.json");
        let state_meta_ok = if is_isolated {
            fs::symlink_metadata(&state_path)
                .ok()
                .filter(|meta| !meta.file_type().is_symlink() && meta.is_file() && meta.len() <= 2 * 1024 * 1024)
        } else {
            fs::metadata(&state_path)
                .ok()
                .filter(|meta| meta.is_file() && meta.len() <= 2 * 1024 * 1024)
        };
        // Size guard: skip reading oversized state.json; wire.jsonl contents are never read.
        let state = state_meta_ok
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

        let (profile_name, profile_id) = resolve_profile(&dir, &index_path);
        out.push(DiscoveredSession {
            agent: AgentKind::Kimi,
            session_id,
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
            resumable: true,
            unresumable_reason: None,
            resume_uses_native_account: false,
        });
    }

    let _ = limit;
    out
}

pub(crate) fn delete_kimi_session_in_root(kimi_root: &Path, sid: &str) -> Result<usize> {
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
                crate::backup::atomic_write_file(&canon_index, rewritten.as_bytes(), false)?;
                removed += matched;
            }
        }
    }

    Ok(removed)
}
