use super::*;

pub(crate) fn parse_antigravity_workspace_uris(raw: Option<&str>) -> String {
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

pub(crate) fn discover_antigravity_sessions_with_accounts(
    user_home: &Path,
    lookup: &AccountLookupIndex,
    limit: usize,
) -> Vec<DiscoveredSession> {
    let mut all = Vec::new();
    let host_gemini = user_home.join(".gemini");
    let host_app = host_gemini.join("antigravity-cli");
    all.extend(discover_antigravity_sessions_at(
        &host_app,
        limit,
        false,
        &|db_file| {
            lookup.resolve_host_profile_and_id(
                AgentKind::Antigravity,
                &host_gemini,
                &host_app,
                db_file,
                &[],
                false,
            )
        },
    ));
    for iso in lookup.isolated_for(AgentKind::Antigravity) {
        let app_dir = iso.account_dir.join(".gemini").join("antigravity-cli");
        all.extend(discover_antigravity_sessions_at(
            &app_dir,
            limit,
            true,
            &|_| (iso.ownership.as_option(), iso.profile_id_if_unique()),
        ));
    }
    let mut merged = merge_agent_sessions(all, limit);
    attribute_antigravity_sessions_from_logs(user_home, lookup, &mut merged);
    merged
}

#[cfg(test)]
pub(crate) fn discover_antigravity_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let app_dir = user_home.join(".gemini").join("antigravity-cli");
    discover_antigravity_sessions_at(&app_dir, limit, false, &|_| (None, None))
}

pub(crate) fn discover_antigravity_sessions_at(
    app_dir: &Path,
    limit: usize,
    is_isolated: bool,
    resolve_profile: &dyn Fn(&Path) -> (Option<String>, Option<String>),
) -> Vec<DiscoveredSession> {
    let conv_dir = app_dir.join("conversations");
    let summaries_db = app_dir.join("conversation_summaries.db");

    if is_isolated {
        let gemini_ok = app_dir.parent().is_some_and(|g| {
            fs::symlink_metadata(g)
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
        });
        let app_ok = fs::symlink_metadata(app_dir)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        let conv_ok = fs::symlink_metadata(&conv_dir)
            .map(|m| m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false);
        let summaries_is_symlink = fs::symlink_metadata(&summaries_db)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if !gemini_ok || !app_ok || !conv_ok || summaries_is_symlink {
            return Vec::new();
        }
    }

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
                    let db_file = conv_dir.join(format!("{conv_id}.db"));
                    let db_ok = if is_isolated {
                        fs::symlink_metadata(&db_file)
                            .map(|m| m.is_file() && !m.file_type().is_symlink())
                            .unwrap_or(false)
                    } else {
                        db_file.is_file()
                    };
                    if !db_ok {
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
                    let updated_at = newer_timestamp(
                        &normalize_timestamp(modified_opt.as_deref()),
                        &system_time_to_rfc3339(file_mtime(&db_file)),
                    );
                    let (profile_name, profile_id) = resolve_profile(&db_file);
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
                        profile_name,
                        profile_id,
                        resumable: true,
                        unresumable_reason: None,
                        resume_uses_native_account: false,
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
        .map(|(path, mtime, sid)| {
            let (profile_name, profile_id) = resolve_profile(&path);
            DiscoveredSession {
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
                profile_name,
                profile_id,
                resumable: true,
                unresumable_reason: None,
                resume_uses_native_account: false,
            }
        })
        .collect()
}

/// Deletes one Antigravity session inside a single `antigravity-cli` app dir.
/// Refuses a symlinked app dir outright and skips every symlinked subdir /
/// file, so an out-of-bounds symlink can never redirect deletion outside.
pub(crate) fn delete_antigravity_session_in_app_dir(app_dir: &Path, sid: &str) -> Result<usize> {
    if !is_real_dir_no_symlink(app_dir) {
        return Ok(0);
    }
    let conv_dir = app_dir.join("conversations");
    let brain_dir = app_dir.join("brain");
    let ann_dir = app_dir.join("annotations");
    let presence_dir = app_dir.join("presence");

    let mut removed = 0usize;
    if is_real_dir_no_symlink(&conv_dir) {
        for suffix in ["db", "db-wal", "db-shm"] {
            if remove_real_regular_file_if_exists(&conv_dir.join(format!("{sid}.{suffix}")))? {
                removed += 1;
            }
        }
    }
    if is_real_dir_no_symlink(&brain_dir)
        && remove_real_dir_if_exists(&brain_dir.join(sid), &brain_dir)?
    {
        removed += 1;
    }
    if is_real_dir_no_symlink(&ann_dir)
        && remove_real_regular_file_if_exists(&ann_dir.join(format!("{sid}.pbtxt")))?
    {
        removed += 1;
    }
    if is_real_dir_no_symlink(&presence_dir)
        && remove_real_regular_file_if_exists(&presence_dir.join(format!("{sid}.lock")))?
    {
        removed += 1;
    }

    let summaries_db = app_dir.join("conversation_summaries.db");
    let summaries_is_real_file = fs::symlink_metadata(&summaries_db)
        .map(|m| m.is_file() && !m.file_type().is_symlink())
        .unwrap_or(false);
    if summaries_is_real_file {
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

/// C556 §2：导出单个 Antigravity `conversation_summaries.db` 中属于 `sid` 的全部摘要/FTS/父子索引行。
pub(crate) fn export_agy_summary_rows(db_path: &Path, sid: &str) -> Result<SqliteDumpPayload> {
    let mut conn = open_sqlite_readwrite(db_path)?;
    // 用 Immediate 事务校验库头合法性与可写性（损坏/只读库在此立即暴露）
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut tables: Vec<ExportedSqliteTable> = Vec::new();

    let export_table = |tx: &rusqlite::Transaction<'_>,
                        table_name: &str,
                        where_sql: &str,
                        sid: &str|
     -> Result<Option<ExportedSqliteTable>> {
        if !sqlite_table_exists(tx, table_name) {
            return Ok(None);
        }
        let schema = inspect_sqlite_table_schema(tx, table_name)?;
        if schema.columns.is_empty() {
            return Ok(None);
        }
        let col_list = schema
            .columns
            .iter()
            .map(|c| sql_quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if schema.has_rowid {
            format!(
                "SELECT rowid, {col_list} FROM {} WHERE {where_sql}",
                sql_quote_ident(table_name)
            )
        } else {
            format!(
                "SELECT {col_list} FROM {} WHERE {where_sql}",
                sql_quote_ident(table_name)
            )
        };
        let mut stmt = tx.prepare(&sql)?;
        let mut rows_out: Vec<ExportedSqliteRow> = Vec::new();
        let mut rows = stmt.query(params![sid])?;
        while let Some(row) = rows.next()? {
            let (rowid, offset) = if schema.has_rowid {
                (Some(row.get::<_, i64>(0)?), 1usize)
            } else {
                (None, 0usize)
            };
            let mut cells = Vec::with_capacity(schema.columns.len());
            for i in 0..schema.columns.len() {
                cells.push(sqlite_val_ref_to_cell(row.get_ref(i + offset)?));
            }
            rows_out.push(ExportedSqliteRow { rowid, cells });
        }
        if rows_out.is_empty() {
            return Ok(None);
        }
        Ok(Some(ExportedSqliteTable {
            table: table_name.to_string(),
            columns: schema.columns,
            has_rowid: schema.has_rowid,
            has_explicit_rowid_col: schema.has_explicit_rowid_col,
            is_virtual: schema.is_virtual,
            pk_columns: schema.pk_columns,
            rows: rows_out,
        }))
    };

    if let Some(t) = export_table(&tx, "conversation_summaries", "conversation_id = ?1", sid)? {
        tables.push(t);
    }
    if let Some(t) = export_table(&tx, "conversations_fts", "conversation_id = ?1", sid)? {
        tables.push(t);
    }
    if sqlite_table_exists(&tx, "conversation_parents") {
        let where_sql = if sqlite_table_has_column(&tx, "conversation_parents", "parent_id") {
            "conversation_id = ?1 OR parent_id = ?1"
        } else if sqlite_table_has_column(&tx, "conversation_parents", "parent_conversation_id") {
            "conversation_id = ?1 OR parent_conversation_id = ?1"
        } else {
            "conversation_id = ?1"
        };
        if let Some(t) = export_table(&tx, "conversation_parents", where_sql, sid)? {
            tables.push(t);
        }
    }

    tx.rollback()?;
    Ok(SqliteDumpPayload {
        session_ids: vec![sid.to_string()],
        tables,
    })
}

/// C556 §2：将导出的 Antigravity 摘要行写回原摘要库（同 conversation_id 行已存在时跳过并记录，写回失败返回 Err）。
pub(crate) fn restore_agy_summary_payload(
    db_path: &Path,
    payload: &SqliteDumpPayload,
) -> std::result::Result<Vec<String>, TrashRestoreError> {
    let mut conn = open_sqlite_readwrite(db_path).map_err(TrashRestoreError::Internal)?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| TrashRestoreError::Internal(e.into()))?;
    let mut skipped: Vec<String> = Vec::new();

    for tbl in &payload.tables {
        if tbl.columns.is_empty() || tbl.rows.is_empty() {
            continue;
        }
        if !sqlite_table_exists(&tx, &tbl.table) {
            return Err(TrashRestoreError::Internal(anyhow::anyhow!(
                "摘要库 {} 缺少表 {}",
                db_path.display(),
                tbl.table
            )));
        }
        let conv_col_idx = tbl.columns.iter().position(|c| c == "conversation_id");
        for row in &tbl.rows {
            // 若同 conversation_id 行已存在（例如外部重建或触发器已填充 FTS），跳过并记录
            if let Some(idx) = conv_col_idx {
                if let Some(SqliteCell::Text(cid)) = row.cells.get(idx) {
                    let check_sql = format!(
                        "SELECT 1 FROM {} WHERE \"conversation_id\" = ?1 LIMIT 1",
                        sql_quote_ident(&tbl.table)
                    );
                    let already_exists = tx
                        .query_row(&check_sql, params![cid], |_| Ok(()))
                        .is_ok();
                    if already_exists {
                        skipped.push(format!("{}:{}({})", db_path.display(), tbl.table, cid));
                        continue;
                    }
                }
            }
            insert_exported_row(&tx, tbl, row, true).map_err(TrashRestoreError::Internal)?;
        }
    }
    tx.commit()
        .map_err(|e| TrashRestoreError::Internal(e.into()))?;
    Ok(skipped)
}

pub(crate) const AGY_LOG_MAX_FILES: usize = 120;
pub(crate) const AGY_LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const AGY_LOG_MARKERS: &[&str] = &[
    "Resuming conversation ",
    "Streaming conversation ",
    "Starting conversation update stream for ",
    "GetConversationDetail: found conversation ",
    "Full redraw completed (RerenderAll) for conversation ",
    "Created conversation ",
    "Started conversation ",
    "for conversation ",
];

pub(crate) struct AgyLogOwner {
    pub(crate) log_dir: PathBuf,
    pub(crate) ownership: AccountOwnership,
    pub(crate) profile_id: Option<String>,
}

#[derive(Clone)]
pub(crate) struct AgyLogHit {
    pub(crate) mtime: SystemTime,
    pub(crate) file_name: String,
    pub(crate) ownership: AccountOwnership,
    pub(crate) profile_id: Option<String>,
}

pub(crate) fn is_real_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

pub(crate) fn antigravity_log_owners(user_home: &Path, lookup: &AccountLookupIndex) -> Vec<AgyLogOwner> {
    let mut out = Vec::new();
    if lookup.has_host_default(AgentKind::Antigravity) {
        let log_dir = user_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("log");
        if is_real_non_symlink_dir(&log_dir) {
            out.push(AgyLogOwner {
                log_dir,
                ownership: AccountOwnership::Unique(HOST_DEFAULT_PROFILE_NAME.to_string()),
                profile_id: None,
            });
        }
    }
    for iso in lookup.isolated_for(AgentKind::Antigravity) {
        let gemini = iso.account_dir.join(".gemini");
        let app = gemini.join("antigravity-cli");
        let log_dir = app.join("log");
        if is_real_non_symlink_dir(&gemini)
            && is_real_non_symlink_dir(&app)
            && is_real_non_symlink_dir(&log_dir)
        {
            out.push(AgyLogOwner {
                log_dir,
                ownership: iso.ownership.clone(),
                profile_id: iso.profile_id_if_unique(),
            });
        }
    }
    out
}

pub(crate) fn list_antigravity_log_files(log_dir: &Path) -> Vec<(PathBuf, SystemTime, String)> {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("cli-") || !name.ends_with(".log") {
            continue;
        }
        let name = name.to_string();
        files.push((path, meta.modified().unwrap_or(UNIX_EPOCH), name));
    }
    files.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    files.truncate(AGY_LOG_MAX_FILES);
    files
}

pub(crate) fn antigravity_log_conversation_ids(
    line: &str,
    target_sids: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for marker in AGY_LOG_MARKERS {
        let Some(pos) = line.find(marker) else {
            continue;
        };
        let rest = &line[pos + marker.len()..];
        let Some(token) = rest.split_whitespace().next() else {
            continue;
        };
        let trimmed = token.trim_matches(|c: char| {
            !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        });
        let Ok(sid) = validate_session_id(trimmed) else {
            continue;
        };
        if target_sids.contains(&sid) && !out.contains(&sid) {
            out.push(sid);
        }
    }
    out
}

/// I-181: attribute finished Antigravity sessions that live in the shared (host)
/// `conversations/` symlink store by reading per-account activity logs. When no log
/// evidence exists the pre-existing `resolve_host_profile` decision is preserved.
pub(crate) fn attribute_antigravity_sessions_from_logs(
    user_home: &Path,
    lookup: &AccountLookupIndex,
    sessions: &mut [DiscoveredSession],
) {
    if sessions.is_empty() {
        return;
    }
    let owners = antigravity_log_owners(user_home, lookup);
    if owners.is_empty() {
        return;
    }
    let target_sids: HashSet<String> = sessions
        .iter()
        .map(|s| s.session_id.clone())
        .collect();
    let mut best: HashMap<String, AgyLogHit> = HashMap::new();

    for owner in owners {
        for (path, mtime, file_name) in list_antigravity_log_files(&owner.log_dir) {
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if meta.len() > AGY_LOG_MAX_BYTES {
                continue;
            }
            let Ok(file) = File::open(&path) else {
                continue;
            };
            for line in BufReader::new(file).lines() {
                let Ok(line) = line else {
                    break;
                };
                if !line.contains("conversation") {
                    continue;
                }
                for sid in antigravity_log_conversation_ids(&line, &target_sids) {
                    let incoming = AgyLogHit {
                        mtime,
                        file_name: file_name.clone(),
                        ownership: owner.ownership.clone(),
                        profile_id: owner.profile_id.clone(),
                    };
                    match best.get_mut(&sid) {
                        None => {
                            best.insert(sid, incoming);
                        }
                        Some(current) => {
                            let ord = incoming
                                .mtime
                                .cmp(&current.mtime)
                                .then_with(|| incoming.file_name.cmp(&current.file_name));
                            match ord {
                                std::cmp::Ordering::Greater => {
                                    *current = incoming;
                                }
                                std::cmp::Ordering::Equal
                                    if current.ownership != incoming.ownership
                                        || current.profile_id != incoming.profile_id =>
                                {
                                    current.ownership = AccountOwnership::Ambiguous;
                                    current.profile_id = None;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }
    }

    for session in sessions.iter_mut() {
        let Some(hit) = best.get(&session.session_id) else {
            continue;
        };
        if let AccountOwnership::Unique(name) = &hit.ownership {
            session.profile_name = Some(name.clone());
            session.profile_id = hit.profile_id.clone();
        }
    }
}
