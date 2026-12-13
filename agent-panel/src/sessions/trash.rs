use super::*;

// ---------------- 阶段 134 S2b：历史会话回收站（I-275 ④） ----------------

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashMovedItem {
    pub original_path: String,
    pub relative_payload: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashIndexBackup {
    pub index_path: String,
    pub lines: Vec<String>,
}

pub(crate) fn default_sqlite_dump_kind() -> String {
    "zcode".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashSqliteDump {
    pub db_path: String,
    pub relative_payload: String,
    pub row_count: usize,
    /// `"zcode"` 或 `"antigravity_summary"`（旧清单反序列化默认 `"zcode"`）。
    #[serde(default = "default_sqlite_dump_kind")]
    pub kind: String,
}

pub(crate) fn default_trash_status() -> String {
    "complete".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashEntryManifest {
    pub trash_id: String,
    pub agent: AgentKind,
    pub session_id: String,
    pub title: String,
    pub cwd: String,
    pub deleted_at: String,
    pub expires_at: String,
    pub retention_tier: String,
    pub liveness_basis: String,
    /// `"pending"`（移入中断且需人工处理）或 `"complete"`（完整可恢复）。
    #[serde(default = "default_trash_status")]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_detail: Option<String>,
    pub items: Vec<TrashMovedItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub index_lines: Vec<TrashIndexBackup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sqlite_dumps: Vec<TrashSqliteDump>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "t", content = "v")]
pub(crate) enum SqliteCell {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(String),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExportedSqliteRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rowid: Option<i64>,
    pub(crate) cells: Vec<SqliteCell>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExportedSqliteTable {
    pub(crate) table: String,
    pub(crate) columns: Vec<String>,
    #[serde(default)]
    pub(crate) has_rowid: bool,
    #[serde(default)]
    pub(crate) has_explicit_rowid_col: bool,
    #[serde(default)]
    pub(crate) is_virtual: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pk_columns: Vec<String>,
    pub(crate) rows: Vec<ExportedSqliteRow>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SqliteDumpPayload {
    pub(crate) session_ids: Vec<String>,
    pub(crate) tables: Vec<ExportedSqliteTable>,
}

pub(crate) fn sql_quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        bail!("SQLite BLOB 十六进制编码长度非法");
    }
    let hex_val = |b: u8| -> Result<u8> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => bail!("SQLite BLOB 十六进制编码含非法字符"),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((hex_val(pair[0])? << 4) | hex_val(pair[1])?);
    }
    Ok(out)
}

pub(crate) fn sqlite_val_ref_to_cell(v: rusqlite::types::ValueRef<'_>) -> SqliteCell {
    match v {
        rusqlite::types::ValueRef::Null => SqliteCell::Null,
        rusqlite::types::ValueRef::Integer(i) => SqliteCell::Int(i),
        rusqlite::types::ValueRef::Real(f) => SqliteCell::Real(f),
        rusqlite::types::ValueRef::Text(t) => {
            SqliteCell::Text(String::from_utf8_lossy(t).into_owned())
        }
        rusqlite::types::ValueRef::Blob(b) => SqliteCell::Blob(encode_hex(b)),
    }
}

pub(crate) fn cell_to_sqlite_value(c: &SqliteCell) -> Result<rusqlite::types::Value> {
    Ok(match c {
        SqliteCell::Null => rusqlite::types::Value::Null,
        SqliteCell::Int(i) => rusqlite::types::Value::Integer(*i),
        SqliteCell::Real(f) => rusqlite::types::Value::Real(*f),
        SqliteCell::Text(s) => rusqlite::types::Value::Text(s.clone()),
        SqliteCell::Blob(hex) => rusqlite::types::Value::Blob(decode_hex(hex)?),
    })
}

#[derive(Debug, Clone)]
pub(crate) struct SqliteTableSchema {
    pub(crate) columns: Vec<String>,
    pub(crate) pk_columns: Vec<String>,
    pub(crate) has_rowid: bool,
    pub(crate) has_explicit_rowid_col: bool,
    pub(crate) is_virtual: bool,
}

pub(crate) fn inspect_sqlite_table_schema(conn: &Connection, table: &str) -> Result<SqliteTableSchema> {
    let pragma = format!("PRAGMA table_info({})", sql_quote_ident(table));
    let mut stmt = conn.prepare(&pragma)?;
    let mut columns: Vec<String> = Vec::new();
    let mut pk_entries: Vec<(i64, String, String)> = Vec::new();
    let mut has_named_rowid = false;
    let rows = stmt.query_map([], |row| {
        let name: String = row.get(1)?;
        let col_type: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        let pk: i64 = row.get(5)?;
        Ok((name, col_type, pk))
    })?;
    for item in rows {
        let (name, col_type, pk) = item?;
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "rowid" | "_rowid_" | "oid"
        ) {
            has_named_rowid = true;
        }
        if pk > 0 {
            pk_entries.push((pk, name.clone(), col_type));
        }
        columns.push(name);
    }
    pk_entries.sort_by_key(|(pk, _, _)| *pk);
    let has_integer_pk = pk_entries.len() == 1
        && pk_entries[0].2.trim().eq_ignore_ascii_case("INTEGER");
    let pk_columns: Vec<String> = pk_entries.into_iter().map(|(_, n, _)| n).collect();

    let is_virtual = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            params![table],
            |r| r.get::<_, Option<String>>(0),
        )
        .ok()
        .flatten()
        .map(|sql| sql.trim_start().to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE"))
        .unwrap_or(false);

    let has_rowid = !is_virtual
        && conn
            .prepare(&format!("SELECT rowid FROM {} LIMIT 0", sql_quote_ident(table)))
            .is_ok();

    Ok(SqliteTableSchema {
        columns,
        pk_columns,
        has_rowid,
        has_explicit_rowid_col: has_named_rowid || has_integer_pk,
        is_virtual,
    })
}

pub(crate) fn sqlite_row_identity_key(
    schema: &SqliteTableSchema,
    rowid: Option<i64>,
    cells: &[SqliteCell],
) -> Result<String> {
    if let Some(rid) = rowid {
        return Ok(format!("rowid:{rid}"));
    }
    if !schema.pk_columns.is_empty() {
        let mut pk_vals: Vec<&SqliteCell> = Vec::with_capacity(schema.pk_columns.len());
        for pk_col in &schema.pk_columns {
            if let Some(idx) = schema.columns.iter().position(|c| c == pk_col) {
                if let Some(cell) = cells.get(idx) {
                    pk_vals.push(cell);
                }
            }
        }
        return Ok(format!("pk:{}", serde_json::to_string(&pk_vals)?));
    }
    Ok(format!("row:{}", serde_json::to_string(cells)?))
}

pub(crate) fn sqlite_user_tables(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let tables = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(tables)
}

/// 解析回收站目录根：
/// 1. `CODINGHUB_TRASH_DIR` 覆盖变量 → `<dir>/sessions`；
/// 2. `data_dir` 非默认 `<user_home>/.local/share/codinghub/agent-panel`（例如测试隔离目录）→ `<data_dir>/trash/sessions`（G-037 零污染）；
/// 3. 默认生产路径：`<user_home>/.local/share/codinghub/trash/sessions`。
pub fn resolve_trash_sessions_root(data_dir: &Path, user_home: &Path) -> PathBuf {
    if let Some(raw) = std::env::var_os("CODINGHUB_TRASH_DIR") {
        let s = raw.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("sessions");
        }
    }
    let default_panel_dir = user_home
        .join(".local")
        .join("share")
        .join("codinghub")
        .join("agent-panel");
    if !data_dir.as_os_str().is_empty() && data_dir != default_panel_dir {
        return data_dir.join("trash").join("sessions");
    }
    user_home
        .join(".local")
        .join("share")
        .join("codinghub")
        .join("trash")
        .join("sessions")
}

pub(crate) fn copy_dir_recursive_no_symlinks(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            copy_dir_recursive_no_symlinks(&src_path, &dst_path)?;
        } else if meta.is_file() {
            fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

pub(crate) fn move_path_safe(src: &Path, dst: &Path, is_dir: bool) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(18) /* EXDEV */ => {
            if is_dir {
                copy_dir_recursive_no_symlinks(src, dst)?;
                fs::remove_dir_all(src)?;
            } else {
                fs::copy(src, dst)?;
                fs::remove_file(src)?;
            }
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn collect_session_trash_candidates(
    user_home: &Path,
    agent: AgentKind,
    sid: &str,
    account_roots: &[ZeroCopyAccountRoot],
    instance_dirs: &[PathBuf],
) -> Result<(Vec<(PathBuf, bool)>, Vec<PathBuf>, Vec<PathBuf>)> {
    let secondary_dirs: Vec<PathBuf> = account_roots
        .iter()
        .filter(|r| r.agent == agent && !r.is_host_default)
        .map(|r| r.account_dir.clone())
        .collect();
    let dedup = |roots: Vec<PathBuf>| -> Vec<PathBuf> {
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut out = Vec::new();
        for root in roots {
            let norm = normalize_path_for_match(&root);
            if seen.contains(&norm) {
                continue;
            }
            seen.push(norm);
            out.push(root);
        }
        out
    };

    let mut items: Vec<(PathBuf, bool)> = Vec::new();
    let mut agy_summary_dbs: Vec<PathBuf> = Vec::new();
    let mut kimi_roots_for_index: Vec<PathBuf> = Vec::new();

    let push_real_file = |items: &mut Vec<(PathBuf, bool)>, path: PathBuf| {
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_file() && !meta.file_type().is_symlink() {
                if !items.iter().any(|(p, _)| p == &path) {
                    items.push((path, false));
                }
            }
        }
    };
    let push_real_dir = |items: &mut Vec<(PathBuf, bool)>, path: PathBuf, expected_parent: &Path| {
        if !path.starts_with(expected_parent) || path == expected_parent {
            return;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                if !items.iter().any(|(p, _)| p == &path) {
                    items.push((path, true));
                }
            }
        }
    };

    match agent {
        AgentKind::Antigravity => {
            let mut candidates = vec![user_home.join(".gemini").join("antigravity-cli")];
            for dir in &secondary_dirs {
                candidates.push(dir.join(".gemini").join("antigravity-cli"));
            }
            for dir in instance_dirs {
                candidates.push(dir.join(".gemini").join("antigravity-cli"));
            }
            for app_dir in dedup(candidates) {
                if !is_real_dir_no_symlink(&app_dir) {
                    continue;
                }
                let conv_dir = app_dir.join("conversations");
                if is_real_dir_no_symlink(&conv_dir) {
                    for suffix in ["db", "db-wal", "db-shm"] {
                        push_real_file(&mut items, conv_dir.join(format!("{sid}.{suffix}")));
                    }
                }
                let brain_dir = app_dir.join("brain");
                if is_real_dir_no_symlink(&brain_dir) {
                    push_real_dir(&mut items, brain_dir.join(sid), &brain_dir);
                }
                let ann_dir = app_dir.join("annotations");
                if is_real_dir_no_symlink(&ann_dir) {
                    push_real_file(&mut items, ann_dir.join(format!("{sid}.pbtxt")));
                }
                let presence_dir = app_dir.join("presence");
                if is_real_dir_no_symlink(&presence_dir) {
                    push_real_file(&mut items, presence_dir.join(format!("{sid}.lock")));
                }
                let summaries_db = app_dir.join("conversation_summaries.db");
                if fs::symlink_metadata(&summaries_db)
                    .map(|m| m.is_file() && !m.file_type().is_symlink())
                    .unwrap_or(false)
                {
                    agy_summary_dbs.push(summaries_db);
                }
            }
        }
        AgentKind::Claude => {
            let mut candidates = vec![
                user_home.join(".claude"),
                user_home.join(".config").join("claude"),
            ];
            candidates.extend(secondary_dirs);
            candidates.extend(instance_dirs.iter().cloned());
            for claude_dir in dedup(candidates) {
                if !is_real_dir_no_symlink(&claude_dir) {
                    continue;
                }
                let projects_dir = claude_dir.join("projects");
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
                                    let is_real = fs::symlink_metadata(&path)
                                        .map(|m| m.is_file() && !m.file_type().is_symlink())
                                        .unwrap_or(false);
                                    if is_real
                                        && path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                                        && claude_jsonl_matches_sid(&path, sid)
                                    {
                                        push_real_file(&mut items, path);
                                    }
                                }
                            }
                            push_real_dir(&mut items, proj_path.join(sid), &proj_path);
                        }
                    }
                }
                let sessions_dir = claude_dir.join("sessions");
                if is_real_dir_no_symlink(&sessions_dir) {
                    if let Ok(entries) = fs::read_dir(&sessions_dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            let is_real = fs::symlink_metadata(&path)
                                .map(|m| m.is_file() && !m.file_type().is_symlink())
                                .unwrap_or(false);
                            if !is_real || path.extension().and_then(|s| s.to_str()) != Some("json")
                            {
                                continue;
                            }
                            if let Ok(bytes) = fs::read(&path) {
                                if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                                    if val
                                        .get("sessionId")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        == Some(sid)
                                    {
                                        push_real_file(&mut items, path);
                                    }
                                }
                            }
                        }
                    }
                }
                let file_history_dir = claude_dir.join("file-history");
                if is_real_dir_no_symlink(&file_history_dir) {
                    push_real_dir(&mut items, file_history_dir.join(sid), &file_history_dir);
                }
            }
        }
        AgentKind::Codex => {
            let mut candidates = vec![user_home.join(".codex").join("sessions")];
            for dir in &secondary_dirs {
                candidates.push(dir.join("sessions"));
            }
            for dir in instance_dirs {
                candidates.push(dir.join("sessions"));
            }
            for sessions_dir in dedup(candidates) {
                if !is_real_dir_no_symlink(&sessions_dir) {
                    continue;
                }
                let mut files = Vec::new();
                collect_codex_rollouts(&sessions_dir, &mut files);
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
                    if matches_id || matches_parent {
                        push_real_file(&mut items, path);
                    }
                }
            }
        }
        AgentKind::Kimi => {
            let mut candidates = vec![user_home.join(".kimi-code"), user_home.join(".kimi")];
            candidates.extend(secondary_dirs);
            candidates.extend(instance_dirs.iter().cloned());
            for kimi_root in dedup(candidates) {
                let Some(canon_kimi_root) = canonical_real_dir_within(&kimi_root, None) else {
                    continue;
                };
                let sessions_root = kimi_root.join("sessions");
                if let Some(canon_sessions_root) =
                    canonical_real_dir_within(&sessions_root, Some(&canon_kimi_root))
                {
                    if let Ok(wd_entries) = fs::read_dir(&sessions_root) {
                        for wd in wd_entries.flatten() {
                            let wd_path = wd.path();
                            let Some(canon_wd) =
                                canonical_real_dir_within(&wd_path, Some(&canon_sessions_root))
                            else {
                                continue;
                            };
                            let target = wd_path.join(sid);
                            if canonical_real_dir_within(&target, Some(&canon_wd)).is_some() {
                                push_real_dir(&mut items, target, &wd_path);
                            }
                        }
                    }
                }
                let locks_dir = kimi_root.join("locks").join("sessions");
                if let Some(canon_locks_dir) =
                    canonical_real_dir_within(&kimi_root.join("locks"), Some(&canon_kimi_root))
                        .and_then(|c| canonical_real_dir_within(&locks_dir, Some(&c)))
                {
                    let lock_file = locks_dir.join(format!("{sid}.lock"));
                    if canonical_real_file_within(&lock_file, Some(&canon_locks_dir)).is_some() {
                        push_real_file(&mut items, lock_file);
                    }
                }
                kimi_roots_for_index.push(kimi_root);
            }
        }
        AgentKind::Pi => {
            let mut candidates = vec![user_home.join(".pi").join("agent").join("sessions")];
            for dir in &secondary_dirs {
                candidates.push(dir.join("sessions"));
            }
            for dir in instance_dirs {
                candidates.push(dir.join("sessions"));
                candidates.push(dir.clone());
            }
            for sessions_root in dedup(candidates) {
                let mut companions: Vec<(PathBuf, String)> = Vec::new();
                for (path, _mtime) in collect_pi_session_files(&sessions_root) {
                    if !pi_session_file_matches_sid(&path, sid) {
                        continue;
                    }
                    if let (Some(proj_dir), Some(stem)) = (
                        path.parent().map(Path::to_path_buf),
                        path.file_stem().and_then(|s| s.to_str()),
                    ) {
                        if is_safe_pi_session_stem(stem) {
                            companions.push((proj_dir, stem.to_string()));
                        }
                    }
                    push_real_file(&mut items, path);
                }
                for (proj_dir, stem) in companions {
                    push_real_dir(&mut items, proj_dir.join(&stem), &proj_dir);
                    let artifacts_dir = proj_dir.join("subagent-artifacts");
                    if is_real_dir_no_symlink(&artifacts_dir) {
                        if let Ok(entries) = fs::read_dir(&artifacts_dir) {
                            let dash = format!("{stem}-");
                            let underscore = format!("{stem}_");
                            let dot = format!("{stem}.");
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
                                let p = entry.path();
                                if let Ok(meta) = fs::symlink_metadata(&p) {
                                    if meta.file_type().is_symlink() {
                                        continue;
                                    }
                                    if meta.is_file() {
                                        push_real_file(&mut items, p);
                                    } else if meta.is_dir() {
                                        push_real_dir(&mut items, p, &artifacts_dir);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        AgentKind::Zcode => {}
        _ => bail!("平台 {agent} 暂不支持历史会话删除"),
    }

    Ok((items, agy_summary_dbs, kimi_roots_for_index))
}

/// 将单条历史会话及其附属文件/数据库行移入回收站 `<trash_root>/<YYYYMMDD>/<agent>/<sid>/`。
/// 采用两阶段清单事务（C554）：
/// 1. 先落盘 `manifest.json`（`status: "pending"`）；
/// 2. 搬移文件/导出并删除数据库行、更新索引；
/// 3. 最后原子更新 `manifest.json` 为 `status: "complete"`。
/// 任一步失败即按清单回滚；若回滚也失败则保留 `pending` 清单供人工处理，且启动清理绝不自动删除。
#[allow(clippy::too_many_arguments)]
pub fn move_session_to_trash_with_roots(
    trash_root: &Path,
    cfg: &crate::liveness::TrashConfig,
    user_home: &Path,
    agent: AgentKind,
    session_id: &str,
    title: &str,
    cwd: &str,
    account_roots: &[ZeroCopyAccountRoot],
    instance_dirs: &[PathBuf],
    now: DateTime<Utc>,
) -> Result<usize> {
    if !supports_session_resume(agent) {
        bail!("平台 {agent} 暂不支持历史会话删除");
    }
    let sid = validate_session_id(session_id)?;

    let date_dir = now.format("%Y%m%d").to_string();
    let agent_dir = agent.as_str().to_string();
    let mut folder_name = sid.clone();
    let mut entry_dir = trash_root.join(&date_dir).join(&agent_dir).join(&folder_name);
    if entry_dir.exists() {
        folder_name = format!("{sid}--{}", now.timestamp_millis());
        entry_dir = trash_root.join(&date_dir).join(&agent_dir).join(&folder_name);
    }
    let trash_id = format!("{date_dir}/{agent_dir}/{folder_name}");
    let (retention_dur, tier) = crate::liveness::retention_duration_for_agent(agent, cfg);
    let make_manifest = |status: &str,
                         error_detail: Option<String>,
                         items: Vec<TrashMovedItem>,
                         index_lines: Vec<TrashIndexBackup>,
                         sqlite_dumps: Vec<TrashSqliteDump>| {
        TrashEntryManifest {
            trash_id: trash_id.clone(),
            agent,
            session_id: sid.clone(),
            title: title.to_string(),
            cwd: cwd.to_string(),
            deleted_at: now.to_rfc3339(),
            expires_at: (now + retention_dur).to_rfc3339(),
            retention_tier: tier.to_string(),
            liveness_basis: crate::liveness::liveness_basis_summary(agent, cfg),
            status: status.to_string(),
            error_detail,
            items,
            index_lines,
            sqlite_dumps,
        }
    };
    let write_manifest = |dir: &Path, manifest: &TrashEntryManifest| -> Result<()> {
        let bytes = serde_json::to_vec_pretty(manifest)?;
        crate::backup::atomic_write_file(&dir.join("manifest.json"), &bytes, true)
    };

    // C554 阻塞 1 & C556 §1：Zcode SQLite 会话按行身份（rowid/主键）导出会话行与全部关联表行入回收站，
    // 事务内按行身份删除并严格校验「导出行数 == 实际删除行数」，不一致即回滚拒删。
    if agent == AgentKind::Zcode {
        let db_path = user_home.join(".zcode").join("cli").join("db").join("db.sqlite");
        if !fs::symlink_metadata(&db_path)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Ok(0);
        }
        let mut conn = open_sqlite_readwrite(&db_path)?;
        let Some(dump_payload) = export_zcode_session_rows(&conn, &sid)? else {
            return Ok(0);
        };
        let total_exported: usize = dump_payload.tables.iter().map(|t| t.rows.len()).sum();
        let rel_dump = "payload/zcode-sqlite.json".to_string();
        let dump_meta = TrashSqliteDump {
            db_path: db_path.to_string_lossy().into_owned(),
            relative_payload: rel_dump.clone(),
            row_count: total_exported,
            kind: "zcode".to_string(),
        };

        // Phase 1：先落盘导出载荷与 pending manifest
        fs::create_dir_all(entry_dir.join("payload"))?;
        let dump_bytes = serde_json::to_vec_pretty(&dump_payload)?;
        crate::backup::atomic_write_file(&entry_dir.join(&rel_dump), &dump_bytes, true)?;
        let pending_manifest =
            make_manifest("pending", None, Vec::new(), Vec::new(), vec![dump_meta.clone()]);
        write_manifest(&entry_dir, &pending_manifest)?;

        // Phase 2：在 SQLite 事务内按行身份删除关联行与主会话行，并校验删除行数 == 导出行数
        let removed_count = match delete_zcode_exported_rows(&mut conn, &dump_payload) {
            Ok(n) => n,
            Err(err) => {
                let _ = fs::remove_dir_all(&entry_dir);
                prune_empty_trash_parents(trash_root, &entry_dir);
                return Err(err);
            }
        };

        // Phase 3：提交 complete manifest；失败则尝试把已删行写回 SQLite，写回也失败则保留 pending 条目
        let complete_manifest =
            make_manifest("complete", None, Vec::new(), Vec::new(), vec![dump_meta.clone()]);
        if let Err(err) = write_manifest(&entry_dir, &complete_manifest) {
            match restore_zcode_sqlite_payload(&db_path, &dump_payload) {
                Ok(()) => {
                    let _ = fs::remove_dir_all(&entry_dir);
                    prune_empty_trash_parents(trash_root, &entry_dir);
                }
                Err(rb_err) => {
                    let detail = format!("提交回收站清单失败且数据库回滚失败（需人工处理）: {err}; rollback: {rb_err:?}");
                    let fallback = make_manifest(
                        "pending",
                        Some(detail),
                        Vec::new(),
                        Vec::new(),
                        vec![dump_meta],
                    );
                    let _ = write_manifest(&entry_dir, &fallback);
                }
            }
            return Err(err);
        }
        return Ok(removed_count);
    }

    let (candidates, agy_summary_dbs, kimi_roots_for_index) =
        collect_session_trash_candidates(user_home, agent, &sid, account_roots, instance_dirs)?;

    // 预检 Kimi 是否有匹配索引行（只读），避免无任何目标时创建空回收站目录
    let mut planned_kimi_updates: Vec<(PathBuf, Vec<u8>, String, Vec<String>)> = Vec::new();
    for kimi_root in kimi_roots_for_index {
        let Some(canon_kimi_root) = canonical_real_dir_within(&kimi_root, None) else {
            continue;
        };
        let index_path = kimi_root.join("session_index.jsonl");
        let Some(canon_index) = canonical_real_file_within(&index_path, Some(&canon_kimi_root))
        else {
            continue;
        };
        if let Ok(orig_bytes) = fs::read(&canon_index) {
            let content = String::from_utf8_lossy(&orig_bytes);
            let mut kept_lines: Vec<&str> = Vec::new();
            let mut matched_lines: Vec<String> = Vec::new();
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
                    matched_lines.push(line.to_string());
                } else {
                    kept_lines.push(line);
                }
            }
            if !matched_lines.is_empty() {
                let mut rewritten = kept_lines.join("\n");
                if !rewritten.is_empty() {
                    rewritten.push('\n');
                }
                planned_kimi_updates.push((canon_index, orig_bytes, rewritten, matched_lines));
            }
        }
    }

    if candidates.is_empty() && agy_summary_dbs.is_empty() && planned_kimi_updates.is_empty() {
        return Ok(0);
    }

    // C556 §2 · Phase 1 前置导出：在移动任何文件前，先从每个 Antigravity 摘要库导出该会话的全部索引行
    let mut planned_agy_exports: Vec<(PathBuf, SqliteDumpPayload, Option<TrashSqliteDump>)> =
        Vec::with_capacity(agy_summary_dbs.len());
    for (db_idx, summaries_db) in agy_summary_dbs.into_iter().enumerate() {
        let payload = export_agy_summary_rows(&summaries_db, &sid)?;
        let row_count: usize = payload.tables.iter().map(|t| t.rows.len()).sum();
        let meta = if row_count > 0 {
            Some(TrashSqliteDump {
                db_path: summaries_db.to_string_lossy().into_owned(),
                relative_payload: format!("payload/agy-summary-{db_idx}.json"),
                row_count,
                kind: "antigravity_summary".to_string(),
            })
        } else {
            None
        };
        planned_agy_exports.push((summaries_db, payload, meta));
    }

    let planned_items: Vec<TrashMovedItem> = candidates
        .iter()
        .enumerate()
        .map(|(idx, (src_path, is_dir))| TrashMovedItem {
            original_path: src_path.to_string_lossy().into_owned(),
            relative_payload: format!("payload/item-{idx}"),
            is_dir: *is_dir,
        })
        .collect();
    let planned_sqlite_dumps: Vec<TrashSqliteDump> = planned_agy_exports
        .iter()
        .filter_map(|(_, _, m)| m.clone())
        .collect();

    // C554 阻塞 2 & C556 §2 · Phase 1：先写导出载荷与 pending manifest，再搬移任何文件/更新索引
    if !planned_items.is_empty() || !planned_sqlite_dumps.is_empty() {
        fs::create_dir_all(entry_dir.join("payload"))?;
    } else {
        fs::create_dir_all(&entry_dir)?;
    }
    for (_, payload, meta_opt) in &planned_agy_exports {
        if let Some(meta) = meta_opt {
            let bytes = serde_json::to_vec_pretty(payload)?;
            crate::backup::atomic_write_file(&entry_dir.join(&meta.relative_payload), &bytes, true)?;
        }
    }
    let pending_manifest = make_manifest(
        "pending",
        None,
        planned_items.clone(),
        Vec::new(),
        planned_sqlite_dumps.clone(),
    );
    write_manifest(&entry_dir, &pending_manifest)?;

    let mut moved_items: Vec<TrashMovedItem> = Vec::new();
    let mut index_backups: Vec<TrashIndexBackup> = Vec::new();
    let mut modified_kimi_originals: Vec<(PathBuf, Vec<u8>, TrashIndexBackup)> = Vec::new();
    let mut modified_agy_dumps: Vec<(PathBuf, SqliteDumpPayload, TrashSqliteDump)> = Vec::new();
    let mut removed_count = 0usize;

    let rollback_on_error = |orig_err: anyhow::Error,
                             moved: &[TrashMovedItem],
                             kimi_mods: &[(PathBuf, Vec<u8>, TrashIndexBackup)],
                             agy_mods: &[(PathBuf, SqliteDumpPayload, TrashSqliteDump)]|
     -> anyhow::Error {
        let mut rollback_errs: Vec<String> = Vec::new();
        let mut remaining_items: Vec<TrashMovedItem> = Vec::new();
        for item in moved.iter().rev() {
            let src_in_trash = entry_dir.join(&item.relative_payload);
            let orig_dst = Path::new(&item.original_path);
            if let Err(e) = move_path_safe(&src_in_trash, orig_dst, item.is_dir) {
                rollback_errs.push(format!("恢复 {} 失败: {e}", item.original_path));
                remaining_items.push(item.clone());
            }
        }
        remaining_items.reverse();

        let mut remaining_index_backups: Vec<TrashIndexBackup> = Vec::new();
        for (idx_path, orig_bytes, bak) in kimi_mods.iter().rev() {
            if let Err(e) = crate::backup::atomic_write_file(idx_path, orig_bytes, false) {
                rollback_errs.push(format!("恢复索引 {} 失败: {e}", idx_path.display()));
                remaining_index_backups.push(bak.clone());
            }
        }
        remaining_index_backups.reverse();

        // C556 §2：多库失败回滚时，逐个把已删除摘要行的库按导出载荷补回
        let mut remaining_sqlite_dumps: Vec<TrashSqliteDump> = Vec::new();
        for (db_path, payload, dump_meta) in agy_mods.iter().rev() {
            if let Err(e) = restore_agy_summary_payload(db_path, payload) {
                rollback_errs.push(format!("恢复摘要库 {} 失败: {e:?}", db_path.display()));
                remaining_sqlite_dumps.push(dump_meta.clone());
            }
        }
        remaining_sqlite_dumps.reverse();

        if rollback_errs.is_empty() {
            let _ = fs::remove_dir_all(&entry_dir);
            prune_empty_trash_parents(trash_root, &entry_dir);
        } else {
            let detail = format!(
                "移入回收站中断且回滚未完成（需人工处理）: {orig_err}; rollback: {}",
                rollback_errs.join("; ")
            );
            let stuck_manifest = make_manifest(
                "pending",
                Some(detail),
                remaining_items,
                remaining_index_backups,
                remaining_sqlite_dumps,
            );
            let _ = write_manifest(&entry_dir, &stuck_manifest);
        }
        orig_err
    };

    // Phase 2：逐项搬移文件/目录
    for (idx, (src_path, is_dir)) in candidates.into_iter().enumerate() {
        let rel = format!("payload/item-{idx}");
        let dst_path = entry_dir.join(&rel);
        if let Err(err) = move_path_safe(&src_path, &dst_path, is_dir) {
            return Err(rollback_on_error(
                err,
                &moved_items,
                &modified_kimi_originals,
                &modified_agy_dumps,
            ));
        }
        moved_items.push(TrashMovedItem {
            original_path: src_path.to_string_lossy().into_owned(),
            relative_payload: rel,
            is_dir,
        });
        removed_count += 1;
    }

    // Phase 3a：Antigravity 清理 conversation_summaries.db 索引行（单库 Immediate 事务；后续任一库失败则回滚全部已删库与文件）
    for (summaries_db, exported_payload, dump_meta_opt) in planned_agy_exports {
        let step_res: Result<usize> = (|| {
            let mut conn = open_sqlite_readwrite(&summaries_db)?;
            let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let mut n = 0usize;
            if sqlite_table_exists(&tx, "conversation_summaries") {
                n += tx.execute(
                    "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                    params![&sid],
                )?;
            }
            if sqlite_table_exists(&tx, "conversations_fts") {
                n += tx.execute(
                    "DELETE FROM conversations_fts WHERE conversation_id = ?1",
                    params![&sid],
                )?;
            }
            if sqlite_table_exists(&tx, "conversation_parents") {
                let sql = if sqlite_table_has_column(&tx, "conversation_parents", "parent_id") {
                    "DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_id = ?1"
                } else if sqlite_table_has_column(
                    &tx,
                    "conversation_parents",
                    "parent_conversation_id",
                ) {
                    "DELETE FROM conversation_parents WHERE conversation_id = ?1 OR parent_conversation_id = ?1"
                } else {
                    "DELETE FROM conversation_parents WHERE conversation_id = ?1"
                };
                n += tx.execute(sql, params![&sid])?;
            }
            tx.commit()?;
            Ok(n)
        })();
        match step_res {
            Ok(n) => {
                removed_count += n;
                if let Some(meta) = dump_meta_opt {
                    if n > 0 {
                        modified_agy_dumps.push((summaries_db, exported_payload, meta));
                    }
                }
            }
            Err(err) => {
                return Err(rollback_on_error(
                    err,
                    &moved_items,
                    &modified_kimi_originals,
                    &modified_agy_dumps,
                ));
            }
        }
    }

    // Phase 3b：Kimi 摘出 session_index.jsonl 匹配行并备份进 manifest
    for (canon_index, orig_bytes, rewritten, matched_lines) in planned_kimi_updates {
        if let Err(err) =
            crate::backup::atomic_write_file(&canon_index, rewritten.as_bytes(), false)
        {
            return Err(rollback_on_error(
                err,
                &moved_items,
                &modified_kimi_originals,
                &modified_agy_dumps,
            ));
        }
        removed_count += matched_lines.len();
        let bak = TrashIndexBackup {
            index_path: canon_index.to_string_lossy().into_owned(),
            lines: matched_lines,
        };
        index_backups.push(bak.clone());
        modified_kimi_originals.push((canon_index, orig_bytes, bak));
    }

    // Phase 4：原子提交 complete manifest
    let final_sqlite_dumps: Vec<TrashSqliteDump> = modified_agy_dumps
        .iter()
        .map(|(_, _, m)| m.clone())
        .collect();
    if moved_items.is_empty() && index_backups.is_empty() && final_sqlite_dumps.is_empty() {
        let _ = fs::remove_dir_all(&entry_dir);
        prune_empty_trash_parents(trash_root, &entry_dir);
        return Ok(removed_count);
    }

    let complete_manifest = make_manifest(
        "complete",
        None,
        moved_items.clone(),
        index_backups.clone(),
        final_sqlite_dumps,
    );
    if let Err(err) = write_manifest(&entry_dir, &complete_manifest) {
        return Err(rollback_on_error(
            err,
            &moved_items,
            &modified_kimi_originals,
            &modified_agy_dumps,
        ));
    }

    Ok(removed_count)
}

pub(crate) fn collect_trash_entry_dirs(trash_root: &Path) -> Vec<(PathBuf, TrashEntryManifest)> {
    let mut out = Vec::new();
    let Ok(date_entries) = fs::read_dir(trash_root) else {
        return out;
    };
    for date_entry in date_entries.flatten() {
        let date_path = date_entry.path();
        if !is_real_dir_no_symlink(&date_path) {
            continue;
        }
        let Ok(agent_entries) = fs::read_dir(&date_path) else {
            continue;
        };
        for agent_entry in agent_entries.flatten() {
            let agent_path = agent_entry.path();
            if !is_real_dir_no_symlink(&agent_path) {
                continue;
            }
            let Ok(item_entries) = fs::read_dir(&agent_path) else {
                continue;
            };
            for item_entry in item_entries.flatten() {
                let item_path = item_entry.path();
                if !is_real_dir_no_symlink(&item_path) {
                    continue;
                }
                let manifest_path = item_path.join("manifest.json");
                let Ok(raw) = fs::read_to_string(&manifest_path) else {
                    continue;
                };
                if let Ok(manifest) = serde_json::from_str::<TrashEntryManifest>(&raw) {
                    out.push((item_path, manifest));
                }
            }
        }
    }
    out
}

pub(crate) fn prune_empty_trash_parents(trash_root: &Path, entry_dir: &Path) {
    let mut cur = entry_dir.parent();
    while let Some(dir) = cur {
        if dir == trash_root || !dir.starts_with(trash_root) {
            break;
        }
        let is_empty = fs::read_dir(dir)
            .map(|mut rd| rd.next().is_none())
            .unwrap_or(false);
        if is_empty {
            let _ = fs::remove_dir(dir);
            cur = dir.parent();
        } else {
            break;
        }
    }
}

pub fn list_trashed_sessions(trash_root: &Path) -> Vec<TrashEntryManifest> {
    let mut list: Vec<TrashEntryManifest> = collect_trash_entry_dirs(trash_root)
        .into_iter()
        .map(|(_, m)| m)
        .collect();
    list.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
    list
}

/// 清理回收站中已过期（`expires_at <= now`）的完整条目；`pending`（需人工处理）条目永不自动清理。
pub fn purge_expired_trash(trash_root: &Path, now: DateTime<Utc>) -> Result<usize> {
    if !trash_root.is_dir() {
        return Ok(0);
    }
    let mut purged = 0usize;
    for (entry_dir, manifest) in collect_trash_entry_dirs(trash_root) {
        if manifest.status != "complete" {
            continue;
        }
        let expired = DateTime::parse_from_rfc3339(&manifest.expires_at)
            .map(|dt| dt.with_timezone(&Utc) <= now)
            .unwrap_or(false);
        if expired {
            if fs::remove_dir_all(&entry_dir).is_ok() {
                prune_empty_trash_parents(trash_root, &entry_dir);
                purged += 1;
            }
        }
    }
    Ok(purged)
}

#[derive(Debug)]
pub enum TrashRestoreError {
    NotFound(String),
    Conflict(String),
    Internal(anyhow::Error),
}

/// 从回收站恢复单条会话；若任何原路径已存在同名文件/目录，立即拒绝（Conflict）且零写入。
pub fn restore_trashed_session(
    trash_root: &Path,
    agent: AgentKind,
    session_id: &str,
    trash_id: Option<&str>,
) -> std::result::Result<TrashEntryManifest, TrashRestoreError> {
    let entries = collect_trash_entry_dirs(trash_root);
    let found = entries.into_iter().find(|(_, m)| {
        if let Some(tid) = trash_id.map(str::trim).filter(|s| !s.is_empty()) {
            m.trash_id == tid && m.agent == agent && m.session_id == session_id
        } else {
            m.agent == agent && m.session_id == session_id
        }
    });
    let Some((entry_dir, manifest)) = found else {
        return Err(TrashRestoreError::NotFound(format!(
            "回收站中未找到会话 {} ({})",
            session_id, agent
        )));
    };

    // 预检：所有原路径不得已存在同名文件/目录，SQLite 备份不得存在同 ID 会话，否则拒绝恢复
    for item in &manifest.items {
        let orig = Path::new(&item.original_path);
        if fs::symlink_metadata(orig).is_ok() {
            return Err(TrashRestoreError::Conflict(format!(
                "原路径已存在同名文件，已拒绝恢复: {}",
                item.original_path
            )));
        }
    }
    let mut prepared_sqlite_restores: Vec<(TrashSqliteDump, PathBuf, SqliteDumpPayload)> = Vec::new();
    for dump in &manifest.sqlite_dumps {
        let dump_path = entry_dir.join(&dump.relative_payload);
        let db_path = PathBuf::from(&dump.db_path);
        let payload = if dump.kind == "antigravity_summary" {
            let raw = fs::read_to_string(&dump_path).map_err(|e| {
                TrashRestoreError::Internal(anyhow::anyhow!("读取摘要 SQLite 备份载荷失败: {e}"))
            })?;
            serde_json::from_str::<SqliteDumpPayload>(&raw).map_err(|e| {
                TrashRestoreError::Internal(anyhow::anyhow!("解析摘要 SQLite 备份载荷失败: {e}"))
            })?
        } else {
            check_zcode_sqlite_restore_conflict(&db_path, &dump_path)?
        };
        prepared_sqlite_restores.push((dump.clone(), db_path, payload));
    }

    for item in &manifest.items {
        let src = entry_dir.join(&item.relative_payload);
        let dst = Path::new(&item.original_path);
        if fs::symlink_metadata(&src).is_err() {
            return Err(TrashRestoreError::Internal(anyhow::anyhow!(
                "回收站载荷缺失: {}",
                src.display()
            )));
        }
        move_path_safe(&src, dst, item.is_dir).map_err(TrashRestoreError::Internal)?;
    }

    // 恢复 Kimi 索引行
    for idx_bak in &manifest.index_lines {
        let idx_path = Path::new(&idx_bak.index_path);
        let mut content = fs::read_to_string(idx_path).unwrap_or_default();
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        for line in &idx_bak.lines {
            content.push_str(line);
            content.push('\n');
        }
        crate::backup::atomic_write_file(idx_path, content.as_bytes(), false)
            .map_err(TrashRestoreError::Internal)?;
    }

    // 恢复 SQLite 载荷（Zcode 主库行 + Antigravity 摘要库行）；任一写回失败时不移除回收站条目
    let mut skipped_summary_notes: Vec<String> = Vec::new();
    for (idx, (dump_meta, db_path, payload)) in prepared_sqlite_restores.iter().enumerate() {
        let step = if dump_meta.kind == "antigravity_summary" {
            restore_agy_summary_payload(db_path, payload).map(|skipped| {
                skipped_summary_notes.extend(skipped);
            })
        } else {
            restore_zcode_sqlite_payload(db_path, payload)
        };
        if let Err(err) = step {
            // 写回失败：绝不移除回收站条目，将剩余未写回的 sqlite_dumps 记为 pending 便于人工处理/重试
            let remaining_dumps: Vec<TrashSqliteDump> = prepared_sqlite_restores[idx..]
                .iter()
                .map(|(m, _, _)| m.clone())
                .collect();
            let mut stuck = manifest.clone();
            stuck.status = "pending".to_string();
            stuck.items = Vec::new();
            stuck.index_lines = Vec::new();
            stuck.sqlite_dumps = remaining_dumps;
            stuck.error_detail = Some(format!("恢复写回数据库失败（需人工处理）: {err:?}"));
            if let Ok(bytes) = serde_json::to_vec_pretty(&stuck) {
                let _ = crate::backup::atomic_write_file(&entry_dir.join("manifest.json"), &bytes, true);
            }
            return Err(err);
        }
    }

    let mut out_manifest = manifest;
    if !skipped_summary_notes.is_empty() {
        out_manifest.error_detail = Some(format!(
            "摘要行已存在，已跳过: {}",
            skipped_summary_notes.join(", ")
        ));
    }

    let _ = fs::remove_dir_all(&entry_dir);
    prune_empty_trash_parents(trash_root, &entry_dir);
    Ok(out_manifest)
}

/// 彻底删除回收站中的指定条目。
pub fn purge_trashed_session(
    trash_root: &Path,
    agent: AgentKind,
    session_id: &str,
    trash_id: Option<&str>,
) -> Result<bool> {
    let entries = collect_trash_entry_dirs(trash_root);
    let found = entries.into_iter().find(|(_, m)| {
        if let Some(tid) = trash_id.map(str::trim).filter(|s| !s.is_empty()) {
            m.trash_id == tid && m.agent == agent && m.session_id == session_id
        } else {
            m.agent == agent && m.session_id == session_id
        }
    });
    let Some((entry_dir, _)) = found else {
        return Ok(false);
    };
    fs::remove_dir_all(&entry_dir)?;
    prune_empty_trash_parents(trash_root, &entry_dir);
    Ok(true)
}
