use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountOwnership {
    Unique(String),
    Ambiguous,
}

impl AccountOwnership {
    pub(crate) fn as_option(&self) -> Option<String> {
        match self {
            AccountOwnership::Unique(name) => Some(name.clone()),
            AccountOwnership::Ambiguous => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct IsolatedAccountEntry {
    pub(crate) account_dir: PathBuf,
    pub(crate) norm_dir: PathBuf,
    pub(crate) ownership: AccountOwnership,
    /// Owning profile id (only meaningful for `Unique` ownership).
    pub(crate) profile_id: Option<String>,
}

impl IsolatedAccountEntry {
    pub(crate) fn profile_id_if_unique(&self) -> Option<String> {
        match &self.ownership {
            AccountOwnership::Unique(_) => self.profile_id.clone(),
            AccountOwnership::Ambiguous => None,
        }
    }
}

pub(crate) enum CanonicalIsolatedMatch {
    NotMatched,
    Unambiguous(String),
    Ambiguous,
}

pub(crate) struct CanonicalIsolatedMatchWithId {
    pub(crate) matched: CanonicalIsolatedMatch,
    /// Owning profile id when the match is unambiguous and every root claiming
    /// the directory agrees on the same id; otherwise `None`.
    pub(crate) profile_id: Option<String>,
}

pub(crate) struct AccountLookupIndex {
    pub(crate) has_host_default: HashMap<AgentKind, bool>,
    pub(crate) isolated_by_agent: HashMap<AgentKind, Vec<IsolatedAccountEntry>>,
}

pub(crate) fn is_zero_copy_session_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Antigravity | AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi
    )
}

pub(crate) fn host_default_normalized_roots(user_home: &Path, agent: AgentKind) -> Vec<PathBuf> {
    match agent {
        AgentKind::Antigravity => vec![normalize_path_for_match(user_home)],
        AgentKind::Claude => vec![normalize_path_for_match(&user_home.join(".claude"))],
        AgentKind::Codex => vec![normalize_path_for_match(&user_home.join(".codex"))],
        AgentKind::Kimi => vec![
            normalize_path_for_match(&user_home.join(".kimi-code")),
            normalize_path_for_match(&user_home.join(".kimi")),
        ],
        _ => Vec::new(),
    }
}

impl AccountLookupIndex {
    pub(crate) fn build(user_home: &Path, account_roots: &[ZeroCopyAccountRoot]) -> Self {
        let mut has_host_default: HashMap<AgentKind, bool> = HashMap::new();
        // (account_dir, ownership, agreed profile_id, profile_id_conflicted)
        let mut grouped: BTreeMap<
            (AgentKind, PathBuf),
            (PathBuf, AccountOwnership, Option<String>, bool),
        > = BTreeMap::new();
        let agy_host_gemini = normalize_path_for_match(&user_home.join(".gemini"));

        for root in account_roots {
            if !is_zero_copy_session_agent(root.agent) {
                continue;
            }
            if root.is_host_default {
                has_host_default.insert(root.agent, true);
                continue;
            }
            let norm_dir = normalize_path_for_match(&root.account_dir);
            if host_default_normalized_roots(user_home, root.agent).contains(&norm_dir) {
                continue;
            }
            if root.agent == AgentKind::Antigravity && norm_dir.starts_with(&agy_host_gemini) {
                continue;
            }
            let name = root.profile_name.trim();
            let incoming = if name.is_empty() {
                AccountOwnership::Ambiguous
            } else {
                AccountOwnership::Unique(name.to_string())
            };
            let incoming_id = root
                .profile_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            grouped
                .entry((root.agent, norm_dir))
                .and_modify(|(_, existing, agreed_id, id_conflicted)| {
                    match (&*existing, &incoming) {
                        (AccountOwnership::Unique(a), AccountOwnership::Unique(b)) if a == b => {}
                        _ => *existing = AccountOwnership::Ambiguous,
                    }
                    match (&*agreed_id, &incoming_id) {
                        (Some(a), Some(b)) if a != b => *id_conflicted = true,
                        (None, Some(_)) if !*id_conflicted => *agreed_id = incoming_id.clone(),
                        _ => {}
                    }
                    if incoming_id.is_none() {
                        *id_conflicted = true;
                    }
                })
                .or_insert_with(|| {
                    (
                        root.account_dir.clone(),
                        incoming,
                        incoming_id.clone(),
                        incoming_id.is_none(),
                    )
                });
        }

        let mut isolated_by_agent: HashMap<AgentKind, Vec<IsolatedAccountEntry>> = HashMap::new();
        for ((agent, norm_dir), (account_dir, ownership, agreed_id, id_conflicted)) in grouped {
            let profile_id = if id_conflicted { None } else { agreed_id };
            isolated_by_agent
                .entry(agent)
                .or_default()
                .push(IsolatedAccountEntry {
                    account_dir,
                    norm_dir,
                    ownership,
                    profile_id,
                });
        }

        Self {
            has_host_default,
            isolated_by_agent,
        }
    }

    pub(crate) fn has_host_default(&self, agent: AgentKind) -> bool {
        self.has_host_default.get(&agent).copied().unwrap_or(false)
    }

    pub(crate) fn isolated_for(&self, agent: AgentKind) -> &[IsolatedAccountEntry] {
        self.isolated_by_agent
            .get(&agent)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn match_canonical_isolated(&self, agent: AgentKind, canon_path: &Path) -> CanonicalIsolatedMatch {
        self.match_canonical_isolated_with_id(agent, canon_path).matched
    }

    pub(crate) fn match_canonical_isolated_with_id(
        &self,
        agent: AgentKind,
        canon_path: &Path,
    ) -> CanonicalIsolatedMatchWithId {
        let mut resolved_name: Option<&str> = None;
        let mut resolved_id: Option<&str> = None;
        let mut id_conflicted = false;
        let mut matched_any = false;
        for entry in self.isolated_for(agent) {
            if canon_path.starts_with(&entry.norm_dir) {
                matched_any = true;
                match &entry.ownership {
                    AccountOwnership::Ambiguous => {
                        return CanonicalIsolatedMatchWithId {
                            matched: CanonicalIsolatedMatch::Ambiguous,
                            profile_id: None,
                        }
                    }
                    AccountOwnership::Unique(name) => match resolved_name {
                        None => {
                            resolved_name = Some(name.as_str());
                            resolved_id = entry.profile_id.as_deref();
                        }
                        Some(prev) if prev == name.as_str() => {
                            match (resolved_id, entry.profile_id.as_deref()) {
                                (Some(a), Some(b)) if a != b => id_conflicted = true,
                                (None, Some(_)) => id_conflicted = true,
                                _ => {}
                            }
                        }
                        Some(_) => {
                            return CanonicalIsolatedMatchWithId {
                                matched: CanonicalIsolatedMatch::Ambiguous,
                                profile_id: None,
                            }
                        }
                    },
                }
            }
        }
        if !matched_any {
            CanonicalIsolatedMatchWithId {
                matched: CanonicalIsolatedMatch::NotMatched,
                profile_id: None,
            }
        } else if let Some(name) = resolved_name {
            CanonicalIsolatedMatchWithId {
                matched: CanonicalIsolatedMatch::Unambiguous(name.to_string()),
                profile_id: if id_conflicted {
                    None
                } else {
                    resolved_id.map(str::to_string)
                },
            }
        } else {
            CanonicalIsolatedMatchWithId {
                matched: CanonicalIsolatedMatch::Ambiguous,
                profile_id: None,
            }
        }
    }

    /// Resolve the owning profile name (and id, for isolated secondaries) for a
    /// host-discovered leaf path; also returns the owning profile id when the
    /// leaf canonically belongs to an isolated secondary account.
    /// Genuine host-default paths return `(Some(HOST_DEFAULT_PROFILE_NAME), None)`.
    pub(crate) fn resolve_host_profile_and_id(
        &self,
        agent: AgentKind,
        host_symlink_anchor: &Path,
        host_session_root: &Path,
        leaf_path: &Path,
        extra_symlink_checks: &[&Path],
        allow_external_real: bool,
    ) -> (Option<String>, Option<String>) {
        let symlinked = has_symlink_between(host_symlink_anchor, leaf_path)
            || extra_symlink_checks.iter().any(|p| {
                fs::symlink_metadata(p)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
            });

        if symlinked {
            let Ok(canon) = fs::canonicalize(leaf_path) else {
                return (None, None);
            };
            let hit = self.match_canonical_isolated_with_id(agent, &canon);
            return match hit.matched {
                CanonicalIsolatedMatch::Unambiguous(name) => (Some(name), hit.profile_id),
                CanonicalIsolatedMatch::Ambiguous | CanonicalIsolatedMatch::NotMatched => {
                    (None, None)
                }
            };
        }

        let canon = fs::canonicalize(leaf_path).unwrap_or_else(|_| normalize_path_for_match(leaf_path));
        let hit = self.match_canonical_isolated_with_id(agent, &canon);
        match hit.matched {
            CanonicalIsolatedMatch::Unambiguous(name) => return (Some(name), hit.profile_id),
            CanonicalIsolatedMatch::Ambiguous => return (None, None),
            CanonicalIsolatedMatch::NotMatched => {}
        }

        let canon_host = normalize_path_for_match(host_session_root);
        if (canon.starts_with(&canon_host) || allow_external_real) && self.has_host_default(agent) {
            (Some(HOST_DEFAULT_PROFILE_NAME.to_string()), None)
        } else {
            (None, None)
        }
    }
}

pub(crate) fn has_symlink_between(root: &Path, leaf: &Path) -> bool {
    if !leaf.starts_with(root) {
        return fs::symlink_metadata(leaf)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
    }
    for anc in leaf.ancestors() {
        if fs::symlink_metadata(anc)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
        if anc == root {
            break;
        }
    }
    false
}

pub(crate) fn normalize_path_for_match(raw: &Path) -> PathBuf {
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

pub(crate) fn expand_tilde_path(raw: &str, user_home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        user_home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        user_home.join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

#[cfg(test)]
pub(crate) static PROJECTS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn resolve_projects_registry_path(user_home: &Path) -> PathBuf {
    std::env::var_os("CODINGHUB_PROJECTS_FILE")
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
        })
}

/// Read active (in-progress) project directories registered by `codinghub` (or legacy `multi_cli`).
/// Resolution order: `CODINGHUB_PROJECTS_FILE` -> `MULTI_CLI_PROJECTS_FILE` ->
/// `~/.config/codinghub/projects.json` (if present) -> `~/.config/multi-cli/projects.json`.
pub fn read_active_project_dirs(user_home: &Path) -> Vec<PathBuf> {
    let reg_path = resolve_projects_registry_path(user_home);
    read_active_project_dirs_from_file(&reg_path, user_home)
}

/// Read active project entries (`path`, optional `name` and `mode`) without mutating the registry.
pub fn read_active_project_entries(user_home: &Path) -> Vec<ActiveProjectEntry> {
    let reg_path = resolve_projects_registry_path(user_home);
    read_active_project_entries_from_file(&reg_path, user_home)
}

pub fn read_active_project_entries_from_file(
    reg_path: &Path,
    user_home: &Path,
) -> Vec<ActiveProjectEntry> {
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

    let mut seen_dirs: Vec<PathBuf> = Vec::new();
    let mut out = Vec::new();
    for item in arr {
        let dir_str = item
            .get("dir")
            .and_then(Value::as_str)
            .or_else(|| item.get("path").and_then(Value::as_str))
            .or_else(|| item.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(d) = dir_str {
            let expanded = expand_tilde_path(d, user_home);
            let norm = normalize_path_for_match(&expanded);
            if !seen_dirs.contains(&norm) {
                seen_dirs.push(norm.clone());
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let mode = item
                    .get("mode")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                out.push(ActiveProjectEntry {
                    path: norm.display().to_string(),
                    name,
                    mode,
                });
            }
        }
    }
    out
}

pub fn read_active_project_dirs_from_file(reg_path: &Path, user_home: &Path) -> Vec<PathBuf> {
    read_active_project_entries_from_file(reg_path, user_home)
        .into_iter()
        .map(|entry| PathBuf::from(entry.path))
        .collect()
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

pub(crate) fn open_sqlite_readonly(path: &Path) -> Result<Connection> {
    if !path.is_file() {
        bail!("sqlite database does not exist: {}", path.display());
    }
    Ok(Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?)
}

pub(crate) fn system_time_to_rfc3339(t: SystemTime) -> String {
    DateTime::<Utc>::from(t).to_rfc3339()
}

pub(crate) fn file_mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH)
}

pub(crate) fn newer_timestamp(a: &str, b: &str) -> String {
    match (
        DateTime::parse_from_rfc3339(a),
        DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(da), Ok(db)) => {
            if db > da {
                b.to_string()
            } else {
                a.to_string()
            }
        }
        (Ok(_), Err(_)) => a.to_string(),
        (Err(_), Ok(_)) => b.to_string(),
        (Err(_), Err(_)) => a.to_string(),
    }
}

pub(crate) fn normalize_timestamp(raw: Option<&str>) -> String {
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

pub(crate) fn compare_timestamps_desc(a: &str, b: &str) -> std::cmp::Ordering {
    match (
        DateTime::parse_from_rfc3339(a),
        DateTime::parse_from_rfc3339(b),
    ) {
        (Ok(da), Ok(db)) => db.cmp(&da),
        _ => b.cmp(a),
    }
}

pub(crate) fn truncate_snippet(raw: &str, max_chars: usize) -> String {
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

pub(crate) fn remove_file_if_exists(path: &Path) -> Result<bool> {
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

/// Strict variant for session deletion: removes only a real regular file;
/// symlinks (and anything outside the expected root via a symlinked parent
/// component checked by callers) are refused and left untouched.
pub(crate) fn remove_real_regular_file_if_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Ok(false);
            }
            fs::remove_file(path)?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// True only for a real (non-symlink) directory.
pub(crate) fn is_real_dir_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

pub(crate) fn remove_real_dir_if_exists(path: &Path, expected_parent: &Path) -> Result<bool> {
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
pub(crate) fn canonical_real_dir_within(path: &Path, strictly_within: Option<&Path>) -> Option<PathBuf> {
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
pub(crate) fn canonical_real_file_within(path: &Path, strictly_within: Option<&Path>) -> Option<PathBuf> {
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
pub(crate) fn remove_real_dir_within(path: &Path, strictly_within: &[&Path]) -> Result<bool> {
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
pub(crate) fn remove_real_file_within(path: &Path, strictly_within: &Path) -> Result<bool> {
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

pub(crate) fn open_sqlite_readwrite(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));
    Ok(conn)
}

pub(crate) fn sqlite_table_exists(conn: &Connection, table_name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        params![table_name],
        |_| Ok(()),
    )
    .is_ok()
}

pub(crate) fn sqlite_table_has_column(conn: &Connection, table_name: &str, column_name: &str) -> bool {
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
