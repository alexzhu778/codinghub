use super::*;

pub(crate) fn discover_zcode_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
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
            profile_name: None,
            profile_id: None,
            resumable: true,
            unresumable_reason: None,
            resume_uses_native_account: false,
        });
    }
    out
}

pub(crate) fn delete_zcode_session(user_home: &Path, sid: &str) -> Result<usize> {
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

/// 导出 Zcode 会话及全部关联表行（按行身份 rowid / 主键去重，绝不按整行内容合并同值行；按外键父先于子顺序导出）。
pub(crate) fn export_zcode_session_rows(conn: &Connection, sid: &str) -> Result<Option<SqliteDumpPayload>> {
    if !sqlite_table_exists(conn, "session") {
        return Ok(None);
    }

    // 1. 按 BFS 收集主会话及所有子会话（保证父会话排在子会话之前）
    let has_parent_col = sqlite_table_has_column(conn, "session", "parent_id");
    let mut session_ids: Vec<String> = Vec::new();
    let mut seen_sids: HashSet<String> = HashSet::new();

    {
        let mut stmt = conn.prepare("SELECT id FROM session WHERE id = ?1")?;
        for r in stmt.query_map(params![sid], |row| row.get::<_, String>(0))? {
            let id = r?;
            if seen_sids.insert(id.clone()) {
                session_ids.push(id);
            }
        }
    }
    if has_parent_col {
        let mut stmt = conn.prepare("SELECT id FROM session WHERE parent_id = ?1")?;
        for r in stmt.query_map(params![sid], |row| row.get::<_, String>(0))? {
            let id = r?;
            if seen_sids.insert(id.clone()) {
                session_ids.push(id);
            }
        }
        let mut cursor = 0usize;
        while cursor < session_ids.len() {
            let parent = session_ids[cursor].clone();
            cursor += 1;
            let mut stmt = conn.prepare("SELECT id FROM session WHERE parent_id = ?1")?;
            for r in stmt.query_map(params![&parent], |row| row.get::<_, String>(0))? {
                let child = r?;
                if seen_sids.insert(child.clone()) {
                    session_ids.push(child);
                }
            }
        }
    }
    if session_ids.is_empty() {
        return Ok(None);
    }

    // 2. 导出 session 表行（带 rowid / 主键身份）
    let session_schema = inspect_sqlite_table_schema(conn, "session")?;
    let mut session_rows: Vec<ExportedSqliteRow> = Vec::new();
    {
        let col_list = session_schema
            .columns
            .iter()
            .map(|c| sql_quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = if session_schema.has_rowid {
            format!("SELECT rowid, {col_list} FROM \"session\" WHERE \"id\" = ?1")
        } else {
            format!("SELECT {col_list} FROM \"session\" WHERE \"id\" = ?1")
        };
        let mut stmt = conn.prepare(&sql)?;
        for target_id in &session_ids {
            let mut rows = stmt.query(params![target_id])?;
            while let Some(row) = rows.next()? {
                let (rowid, offset) = if session_schema.has_rowid {
                    (Some(row.get::<_, i64>(0)?), 1usize)
                } else {
                    (None, 0usize)
                };
                let mut cells = Vec::with_capacity(session_schema.columns.len());
                for i in 0..session_schema.columns.len() {
                    cells.push(sqlite_val_ref_to_cell(row.get_ref(i + offset)?));
                }
                session_rows.push(ExportedSqliteRow { rowid, cells });
            }
        }
    }

    let mut exported_order: Vec<String> = vec!["session".to_string()];
    let mut exported_map: HashMap<String, ExportedSqliteTable> = HashMap::new();
    exported_map.insert(
        "session".to_string(),
        ExportedSqliteTable {
            table: "session".to_string(),
            columns: session_schema.columns.clone(),
            has_rowid: session_schema.has_rowid,
            has_explicit_rowid_col: session_schema.has_explicit_rowid_col,
            is_virtual: session_schema.is_virtual,
            pk_columns: session_schema.pk_columns.clone(),
            rows: session_rows,
        },
    );

    // 3. 动态发现全部引用 session 或子表的外键/关联表
    let other_tables: Vec<String> = sqlite_user_tables(conn)?
        .into_iter()
        .filter(|t| t != "session")
        .collect();
    let mut table_schemas: HashMap<String, SqliteTableSchema> = HashMap::new();
    let mut table_edges: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    for tbl in &other_tables {
        let schema = inspect_sqlite_table_schema(conn, tbl)?;
        let mut edges: Vec<(String, String, String)> = Vec::new();
        let fk_pragma = format!("PRAGMA foreign_key_list({})", sql_quote_ident(tbl));
        if let Ok(mut stmt) = conn.prepare(&fk_pragma) {
            if let Ok(rows) = stmt.query_map([], |row| {
                let ref_table: String = row.get(2)?;
                let from_col: String = row.get(3)?;
                let to_col: Option<String> = row.get(4)?;
                Ok((from_col, ref_table, to_col.unwrap_or_else(|| "id".to_string())))
            }) {
                for edge in rows.flatten() {
                    if !edges.contains(&edge) {
                        edges.push(edge);
                    }
                }
            }
        }
        if schema.columns.iter().any(|c| c == "session_id")
            && !edges
                .iter()
                .any(|(from, ref_t, _)| from == "session_id" && ref_t == "session")
        {
            edges.push((
                "session_id".to_string(),
                "session".to_string(),
                "id".to_string(),
            ));
        }
        table_schemas.insert(tbl.clone(), schema);
        table_edges.insert(tbl.clone(), edges);
    }

    let mut seen_row_keys: HashMap<String, HashSet<String>> = HashMap::new();

    for _pass in 0..=other_tables.len() {
        let mut added_any = false;
        for tbl in &other_tables {
            let Some(schema) = table_schemas.get(tbl) else {
                continue;
            };
            let Some(edges) = table_edges.get(tbl) else {
                continue;
            };
            if schema.columns.is_empty() || edges.is_empty() {
                continue;
            }
            let col_list = schema
                .columns
                .iter()
                .map(|c| sql_quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");

            for (from_col, ref_table, to_col) in edges {
                let ref_values: Vec<SqliteCell> = {
                    let Some(parent_tbl) = exported_map.get(ref_table) else {
                        continue;
                    };
                    let Some(col_idx) = parent_tbl.columns.iter().position(|c| c == to_col) else {
                        continue;
                    };
                    parent_tbl
                        .rows
                        .iter()
                        .filter_map(|r| r.cells.get(col_idx))
                        .filter(|c| !matches!(c, SqliteCell::Null))
                        .cloned()
                        .collect()
                };
                if ref_values.is_empty() {
                    continue;
                }

                let sql = if schema.has_rowid {
                    format!(
                        "SELECT rowid, {col_list} FROM {} WHERE {} = ?1",
                        sql_quote_ident(tbl),
                        sql_quote_ident(from_col)
                    )
                } else {
                    format!(
                        "SELECT {col_list} FROM {} WHERE {} = ?1",
                        sql_quote_ident(tbl),
                        sql_quote_ident(from_col)
                    )
                };
                let mut stmt = conn.prepare(&sql)?;
                for ref_cell in &ref_values {
                    let param_val = cell_to_sqlite_value(ref_cell)?;
                    let mut rows = stmt.query(rusqlite::params![param_val])?;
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
                        // C556 §1：按行身份（rowid / 主键）去重，绝不折叠同值独立行
                        let key = sqlite_row_identity_key(schema, rowid, &cells)?;
                        if seen_row_keys
                            .entry(tbl.clone())
                            .or_default()
                            .insert(key)
                        {
                            if !exported_map.contains_key(tbl) {
                                exported_order.push(tbl.clone());
                                exported_map.insert(
                                    tbl.clone(),
                                    ExportedSqliteTable {
                                        table: tbl.clone(),
                                        columns: schema.columns.clone(),
                                        has_rowid: schema.has_rowid,
                                        has_explicit_rowid_col: schema.has_explicit_rowid_col,
                                        is_virtual: schema.is_virtual,
                                        pk_columns: schema.pk_columns.clone(),
                                        rows: Vec::new(),
                                    },
                                );
                            }
                            exported_map
                                .get_mut(tbl)
                                .unwrap()
                                .rows
                                .push(ExportedSqliteRow { rowid, cells });
                            added_any = true;
                        }
                    }
                }
            }
        }
        if !added_any {
            break;
        }
    }

    let tables: Vec<ExportedSqliteTable> = exported_order
        .into_iter()
        .filter_map(|name| exported_map.remove(&name))
        .collect();
    Ok(Some(SqliteDumpPayload {
        session_ids,
        tables,
    }))
}

pub(crate) fn delete_zcode_exported_rows(
    conn: &mut Connection,
    payload: &SqliteDumpPayload,
) -> Result<usize> {
    let expected_total: usize = payload.tables.iter().map(|t| t.rows.len()).sum();
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let changes_before = tx.total_changes();
    let mut removed = 0usize;

    // 逆序（子表先于父表、子会话先于父会话）按行身份（rowid / 主键）逐行删除
    for tbl in payload.tables.iter().rev() {
        if tbl.rows.is_empty() {
            continue;
        }
        if tbl.has_rowid && tbl.rows.iter().all(|r| r.rowid.is_some()) {
            let sql = format!("DELETE FROM {} WHERE rowid = ?1", sql_quote_ident(&tbl.table));
            let mut stmt = tx.prepare(&sql)?;
            for row in tbl.rows.iter().rev() {
                if let Some(rid) = row.rowid {
                    removed += stmt.execute(params![rid])?;
                }
            }
        } else if !tbl.pk_columns.is_empty() {
            let where_clause = tbl
                .pk_columns
                .iter()
                .enumerate()
                .map(|(i, col)| format!("{} = ?{}", sql_quote_ident(col), i + 1))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "DELETE FROM {} WHERE {where_clause}",
                sql_quote_ident(&tbl.table)
            );
            let mut stmt = tx.prepare(&sql)?;
            for row in tbl.rows.iter().rev() {
                let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(tbl.pk_columns.len());
                for pk_col in &tbl.pk_columns {
                    let Some(idx) = tbl.columns.iter().position(|c| c == pk_col) else {
                        bail!("表 {} 缺少主键列 {}", tbl.table, pk_col);
                    };
                    vals.push(cell_to_sqlite_value(&row.cells[idx])?);
                }
                removed += stmt.execute(rusqlite::params_from_iter(vals.iter()))?;
            }
        } else {
            bail!(
                "表 {} 既无 rowid 又无主键，无法安全按行身份删除",
                tbl.table
            );
        }
    }

    let actual_deleted = (tx.total_changes().saturating_sub(changes_before)) as usize;
    // C556 §1 自检：manifest 导出行数必须与实际删除行数严格相等，不等则回滚并拒绝删除
    if actual_deleted != expected_total || removed != expected_total {
        bail!(
            "Zcode 删除行数自检不一致（导出 {expected_total} 行，实际删除 {actual_deleted} 行 / 语句计数 {removed} 行），已回滚并拒绝删除"
        );
    }

    tx.commit()?;
    Ok(actual_deleted)
}

pub(crate) fn check_zcode_sqlite_restore_conflict(
    db_path: &Path,
    dump_path: &Path,
) -> std::result::Result<SqliteDumpPayload, TrashRestoreError> {
    let raw = fs::read_to_string(dump_path)
        .map_err(|e| TrashRestoreError::Internal(anyhow::anyhow!("读取 SQLite 备份载荷失败: {e}")))?;
    let payload: SqliteDumpPayload = serde_json::from_str(&raw)
        .map_err(|e| TrashRestoreError::Internal(anyhow::anyhow!("解析 SQLite 备份载荷失败: {e}")))?;
    let conn = open_sqlite_readwrite(db_path).map_err(TrashRestoreError::Internal)?;
    if sqlite_table_exists(&conn, "session") {
        let mut stmt = conn
            .prepare("SELECT 1 FROM \"session\" WHERE \"id\" = ?1 LIMIT 1")
            .map_err(|e| TrashRestoreError::Internal(e.into()))?;
        for sid in &payload.session_ids {
            let exists = stmt.query_row(params![sid], |_| Ok(())).is_ok();
            if exists {
                return Err(TrashRestoreError::Conflict(format!(
                    "Zcode 数据库中已存在同 ID 会话，已拒绝恢复: {sid}"
                )));
            }
        }
    }
    Ok(payload)
}

pub(crate) fn insert_exported_row(
    tx: &rusqlite::Transaction<'_>,
    tbl: &ExportedSqliteTable,
    row: &ExportedSqliteRow,
    allow_rowid_fallback: bool,
) -> Result<()> {
    let use_rowid = tbl.has_rowid && !tbl.has_explicit_rowid_col && row.rowid.is_some();
    let run_insert = |with_rowid: bool| -> rusqlite::Result<usize> {
        let mut cols: Vec<String> = Vec::with_capacity(tbl.columns.len() + usize::from(with_rowid));
        let mut vals: Vec<rusqlite::types::Value> =
            Vec::with_capacity(row.cells.len() + usize::from(with_rowid));
        if with_rowid {
            cols.push("\"rowid\"".to_string());
            vals.push(rusqlite::types::Value::Integer(row.rowid.unwrap()));
        }
        for c in &tbl.columns {
            cols.push(sql_quote_ident(c));
        }
        for cell in &row.cells {
            let v = cell_to_sqlite_value(cell).map_err(|_| rusqlite::Error::InvalidQuery)?;
            vals.push(v);
        }
        let col_list = cols.join(", ");
        let placeholders = (1..=cols.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "INSERT INTO {} ({col_list}) VALUES ({placeholders})",
            sql_quote_ident(&tbl.table)
        );
        let mut stmt = tx.prepare(&sql)?;
        stmt.execute(rusqlite::params_from_iter(vals.iter()))
    };

    match run_insert(use_rowid) {
        Ok(_) => Ok(()),
        Err(err) if use_rowid && allow_rowid_fallback => {
            run_insert(false)?;
            let _ = err;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn restore_zcode_sqlite_payload(
    db_path: &Path,
    payload: &SqliteDumpPayload,
) -> std::result::Result<(), TrashRestoreError> {
    let mut conn = open_sqlite_readwrite(db_path).map_err(TrashRestoreError::Internal)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|e| TrashRestoreError::Internal(e.into()))?;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| TrashRestoreError::Internal(e.into()))?;
    for tbl in &payload.tables {
        if tbl.columns.is_empty() || tbl.rows.is_empty() {
            continue;
        }
        for row in &tbl.rows {
            insert_exported_row(&tx, tbl, row, false).map_err(TrashRestoreError::Internal)?;
        }
    }
    tx.commit()
        .map_err(|e| TrashRestoreError::Internal(e.into()))?;
    Ok(())
}
