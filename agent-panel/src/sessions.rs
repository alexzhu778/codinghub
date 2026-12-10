use crate::config::AppConfig;
use crate::herdr::HerdrTerminal;
use crate::models::{ActiveProjectEntry, AgentKind, DiscoveredSession};
use anyhow::{bail, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub fn supports_session_resume(agent: AgentKind) -> bool {
    crate::engines::load_default().supports_session_resume(agent)
}

pub fn supports_session_resume_from_config(config: &AppConfig, agent: AgentKind) -> bool {
    crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .map(|table| table.supports_session_resume(agent))
        .unwrap_or_else(|_| supports_session_resume(agent))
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

#[allow(dead_code)]
pub fn build_launch_argv(
    agent: AgentKind,
    full_access: bool,
    extra_args: &[String],
) -> Vec<String> {
    crate::engines::load_default().build_launch_argv(agent, full_access, extra_args)
}

pub fn build_launch_argv_from_config(
    config: &AppConfig,
    agent: AgentKind,
    full_access: bool,
    extra_args: &[String],
) -> Result<Vec<String>> {
    let table = crate::engines::load_for_paths(&config.data_dir, &config.user_home)?;
    Ok(table.build_launch_argv(agent, full_access, extra_args))
}

#[allow(dead_code)]
pub fn build_resume_argv(
    agent: AgentKind,
    session_id: &str,
    full_access: bool,
    extra_args: &[String],
) -> Result<Vec<String>> {
    crate::engines::load_default().build_resume_argv(agent, session_id, full_access, extra_args)
}

pub fn build_resume_argv_from_config(
    config: &AppConfig,
    agent: AgentKind,
    session_id: &str,
    full_access: bool,
    extra_args: &[String],
) -> Result<Vec<String>> {
    let table = crate::engines::load_for_paths(&config.data_dir, &config.user_home)?;
    table.build_resume_argv(agent, session_id, full_access, extra_args)
}

pub fn wrap_pane_launch_argv_from_config(
    config: &AppConfig,
    agent: AgentKind,
    argv: Vec<String>,
) -> Vec<String> {
    let table = crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .unwrap_or_else(|_| crate::engines::load_default());
    let launcher =
        crate::engines::resolve_pane_launcher_from_paths(&config.data_dir, &config.user_home, agent);
    table.wrap_pane_launch_argv(agent, argv, launcher.as_deref())
}

pub const PANE_FULL_ACCESS_FLAGS_ENV: &str = "CODINGHUB_PANE_FULL_ACCESS_FLAGS";

pub fn codex_pane_env_from_config(config: &AppConfig, agent: AgentKind) -> Vec<(String, String)> {
    let table = crate::engines::load_for_paths(&config.data_dir, &config.user_home)
        .unwrap_or_else(|_| crate::engines::load_default());
    match table.pane_full_access_flags_env(agent) {
        Some(flags) => vec![(PANE_FULL_ACCESS_FLAGS_ENV.to_string(), flags)],
        None => Vec::new(),
    }
}

pub fn extract_session_id_from_argv(agent: AgentKind, argv: &[String]) -> Option<String> {
    crate::engines::load_default().extract_session_id_from_argv(agent, argv)
}

const HOST_DEFAULT_PROFILE_NAME: &str = "宿主默认";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZeroCopyAccountRoot {
    pub agent: AgentKind,
    pub account_dir: PathBuf,
    pub is_host_default: bool,
    pub profile_name: String,
    /// Owning profile (account card) id for secondary roots; `None` when the
    /// caller cannot supply it (discovered sessions then carry no `profile_id`).
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AccountOwnership {
    Unique(String),
    Ambiguous,
}

impl AccountOwnership {
    fn as_option(&self) -> Option<String> {
        match self {
            AccountOwnership::Unique(name) => Some(name.clone()),
            AccountOwnership::Ambiguous => None,
        }
    }
}

#[derive(Debug, Clone)]
struct IsolatedAccountEntry {
    account_dir: PathBuf,
    norm_dir: PathBuf,
    ownership: AccountOwnership,
    /// Owning profile id (only meaningful for `Unique` ownership).
    profile_id: Option<String>,
}

impl IsolatedAccountEntry {
    fn profile_id_if_unique(&self) -> Option<String> {
        match &self.ownership {
            AccountOwnership::Unique(_) => self.profile_id.clone(),
            AccountOwnership::Ambiguous => None,
        }
    }
}

enum CanonicalIsolatedMatch {
    NotMatched,
    Unambiguous(String),
    Ambiguous,
}

struct CanonicalIsolatedMatchWithId {
    matched: CanonicalIsolatedMatch,
    /// Owning profile id when the match is unambiguous and every root claiming
    /// the directory agrees on the same id; otherwise `None`.
    profile_id: Option<String>,
}

struct AccountLookupIndex {
    has_host_default: HashMap<AgentKind, bool>,
    isolated_by_agent: HashMap<AgentKind, Vec<IsolatedAccountEntry>>,
}

fn is_zero_copy_session_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Antigravity | AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi
    )
}

fn host_default_normalized_roots(user_home: &Path, agent: AgentKind) -> Vec<PathBuf> {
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
    fn build(user_home: &Path, account_roots: &[ZeroCopyAccountRoot]) -> Self {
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

    fn has_host_default(&self, agent: AgentKind) -> bool {
        self.has_host_default.get(&agent).copied().unwrap_or(false)
    }

    fn isolated_for(&self, agent: AgentKind) -> &[IsolatedAccountEntry] {
        self.isolated_by_agent
            .get(&agent)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn match_canonical_isolated(&self, agent: AgentKind, canon_path: &Path) -> CanonicalIsolatedMatch {
        self.match_canonical_isolated_with_id(agent, canon_path).matched
    }

    fn match_canonical_isolated_with_id(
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
    fn resolve_host_profile_and_id(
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

fn has_symlink_between(root: &Path, leaf: &Path) -> bool {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProfileMergeState {
    Unknown,
    Single(String),
    Conflicted,
}

impl ProfileMergeState {
    pub(crate) fn from_profile_name(profile_name: Option<&str>) -> Self {
        match profile_name.map(str::trim).filter(|s| !s.is_empty()) {
            Some(name) => Self::Single(name.to_string()),
            None => Self::Unknown,
        }
    }

    pub(crate) fn merge_profile(&mut self, incoming: Option<&str>) {
        let Some(inc) = incoming.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        match self {
            Self::Unknown => *self = Self::Single(inc.to_string()),
            Self::Single(existing) if existing == inc => {}
            Self::Single(_) | Self::Conflicted => *self = Self::Conflicted,
        }
    }

    pub(crate) fn merge_state(&mut self, other: &Self) {
        match other {
            Self::Unknown => {}
            Self::Single(name) => self.merge_profile(Some(name.as_str())),
            Self::Conflicted => *self = Self::Conflicted,
        }
    }

    pub(crate) fn as_profile_name(&self) -> Option<String> {
        match self {
            Self::Single(name) => Some(name.clone()),
            Self::Unknown | Self::Conflicted => None,
        }
    }
}

struct MergedSessionEntry {
    session: DiscoveredSession,
    profile_state: ProfileMergeState,
    profile_id_state: ProfileMergeState,
}

fn merge_agent_sessions(mut all: Vec<DiscoveredSession>, limit: usize) -> Vec<DiscoveredSession> {
    let mut by_id: HashMap<String, MergedSessionEntry> = HashMap::new();
    for mut sess in all.drain(..) {
        let incoming_state = ProfileMergeState::from_profile_name(sess.profile_name.as_deref());
        sess.profile_name = incoming_state.as_profile_name();
        let incoming_id_state =
            ProfileMergeState::from_profile_name(sess.profile_id.as_deref());
        sess.profile_id = incoming_id_state.as_profile_name();
        match by_id.get_mut(&sess.session_id) {
            None => {
                by_id.insert(
                    sess.session_id.clone(),
                    MergedSessionEntry {
                        session: sess,
                        profile_state: incoming_state,
                        profile_id_state: incoming_id_state,
                    },
                );
            }
            Some(entry) => {
                let ord = compare_timestamps_desc(&sess.updated_at, &entry.session.updated_at);
                if ord == std::cmp::Ordering::Less {
                    entry.session = sess;
                    entry.profile_state = incoming_state;
                    entry.profile_id_state = incoming_id_state;
                } else if ord == std::cmp::Ordering::Equal {
                    entry.profile_state.merge_state(&incoming_state);
                    entry.session.profile_name = entry.profile_state.as_profile_name();
                    entry.profile_id_state.merge_state(&incoming_id_state);
                    entry.session.profile_id = entry.profile_id_state.as_profile_name();
                }
            }
        }
    }
    let mut out: Vec<DiscoveredSession> = by_id.into_values().map(|e| e.session).collect();
    out.sort_by(|a, b| compare_timestamps_desc(&a.updated_at, &b.updated_at));
    out.truncate(limit);
    out
}

pub fn discover_sessions(
    user_home: &Path,
    filter_agent: Option<AgentKind>,
    limit: usize,
) -> Vec<DiscoveredSession> {
    discover_sessions_with_accounts(user_home, &[], filter_agent, limit)
}

pub fn discover_sessions_with_accounts(
    user_home: &Path,
    account_roots: &[ZeroCopyAccountRoot],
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

    let lookup = AccountLookupIndex::build(user_home, account_roots);
    let mut sessions = Vec::new();
    let include = |agent: AgentKind| filter_agent.is_none_or(|f| f == agent);

    if include(AgentKind::Antigravity) {
        sessions.extend(discover_antigravity_sessions_with_accounts(
            user_home, &lookup, limit,
        ));
    }
    if include(AgentKind::Claude) {
        sessions.extend(discover_claude_sessions_with_accounts(
            user_home, &lookup, limit,
        ));
    }
    if include(AgentKind::Codex) {
        sessions.extend(discover_codex_sessions_with_accounts(
            user_home, &lookup, limit,
        ));
    }
    if include(AgentKind::Zcode) {
        sessions.extend(discover_zcode_sessions(user_home, limit));
    }
    if include(AgentKind::Pi) {
        sessions.extend(discover_pi_sessions(user_home, limit));
    }
    if include(AgentKind::Kimi) {
        sessions.extend(discover_kimi_sessions_with_accounts(
            user_home, &lookup, limit,
        ));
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

#[cfg(test)]
pub(crate) static PROJECTS_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn resolve_projects_registry_path(user_home: &Path) -> PathBuf {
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

fn is_uuid_36(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn extract_codex_rollout_uuid(path: &Path) -> Option<String> {
    let name = path.file_name().and_then(|s| s.to_str())?;
    if !name.starts_with("rollout-") {
        return None;
    }
    let stem = name.strip_suffix(".jsonl")?;
    if stem.len() < 36 + 8 {
        return None;
    }
    let cand = &stem[stem.len() - 36..];
    if !is_uuid_36(cand) {
        return None;
    }
    validate_session_id(cand).ok()
}

fn extract_codex_lock_uuid(path: &Path) -> Option<String> {
    let parent_name = path.parent()?.file_name()?.to_str()?;
    if parent_name != "thread-writer-locks" {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    if !is_uuid_36(stem) {
        return None;
    }
    validate_session_id(stem).ok()
}

fn is_codex_binary_token(tok: &str) -> bool {
    let base = Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok);
    if base.is_empty() || base.starts_with("codex-pane-launch") {
        return false;
    }
    base == "codex" || base.starts_with("codex-")
}

fn is_codex_managed_daemon_words(words: &[String]) -> bool {
    !words.is_empty()
        && words.iter().any(|w| is_codex_binary_token(w))
        && words.iter().any(|w| w == "app-server")
        && words.iter().any(|w| w == "--managed-daemon")
}

fn is_codex_app_server_words(words: &[String]) -> bool {
    words
        .first()
        .is_some_and(|w| is_codex_binary_token(w))
        && words.iter().skip(1).any(|w| w == "app-server")
        && !words.iter().any(|w| w == "--managed-daemon")
}

fn is_shell_or_launcher_parent(words: &[String], comm: &str) -> bool {
    let c = comm.trim();
    if matches!(c, "sh" | "bash" | "zsh" | "dash" | "fish") || c.starts_with("codex-pane-laun") {
        return true;
    }
    let Some(first) = words.first() else {
        return false;
    };
    let b0 = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first)
        .trim_start_matches('-')
        .to_ascii_lowercase();
    if matches!(b0.as_str(), "sh" | "bash" | "zsh" | "dash" | "fish")
        || b0.starts_with("codex-pane-launch")
    {
        return true;
    }
    if let Some(second) = words.get(1) {
        let b1 = Path::new(second)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(second)
            .to_ascii_lowercase();
        if b1.starts_with("codex-pane-launch") {
            return true;
        }
    }
    false
}

fn normalize_unix_socket_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("unix://")?;
    (!rest.is_empty()).then(|| format!("unix://{rest}"))
}

fn extract_flag_socket_uri(words: &[String], flag_name: &str) -> Option<String> {
    let eq_prefix = format!("{flag_name}=");
    for (idx, tok) in words.iter().enumerate() {
        if tok == flag_name {
            if let Some(val) = words.get(idx + 1) {
                if let Some(uri) = normalize_unix_socket_uri(val) {
                    return Some(uri);
                }
            }
        } else if let Some(val) = tok.strip_prefix(&eq_prefix) {
            if let Some(uri) = normalize_unix_socket_uri(val) {
                return Some(uri);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct ProcEntrySnapshot {
    ppid: Option<u32>,
    comm: String,
    words: Vec<String>,
}

fn read_proc_stat_entry(proc_dir: &Path) -> Option<(bool, Option<u32>, String)> {
    let stat = fs::read_to_string(proc_dir.join("stat")).ok()?;
    let lp = stat.find('(');
    let rp = stat.rfind(')')?;
    let comm = match lp {
        Some(l) if rp > l => stat[l + 1..rp].to_string(),
        _ => String::new(),
    };
    let rest = stat[rp + 1..].trim_start();
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    let alive = !matches!(state, "Z" | "X" | "x");
    let ppid = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&p| p > 0);
    Some((alive, ppid, comm))
}

fn read_proc_cmdline_words(proc_dir: &Path) -> Vec<String> {
    let Ok(raw) = fs::read(proc_dir.join("cmdline")) else {
        return Vec::new();
    };
    raw.split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

fn read_proc_env_var(proc_root: &Path, pid: u32, key: &str) -> Option<String> {
    let raw = fs::read(proc_root.join(pid.to_string()).join("environ")).ok()?;
    let prefix = format!("{key}=");
    for item in raw.split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(item) else {
            continue;
        };
        if let Some(val) = s.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn collect_codex_terminal_pids_in_proc(
    proc_root: &Path,
    term_pid: Option<u32>,
    fg_pid: Option<u32>,
    fg_argv: &[String],
) -> Vec<u32> {
    let mut proc_map: HashMap<u32, ProcEntrySnapshot> = HashMap::new();
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();

    if let Ok(entries) = fs::read_dir(proc_root) {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let proc_dir = entry.path();
            let (alive, ppid, comm) = match read_proc_stat_entry(&proc_dir) {
                Some(info) => info,
                None => {
                    if proc_dir.join("cmdline").is_file() || proc_dir.join("fd").is_dir() {
                        (true, None, String::new())
                    } else {
                        continue;
                    }
                }
            };
            if !alive {
                continue;
            }
            let words = read_proc_cmdline_words(&proc_dir);
            if let Some(parent) = ppid.filter(|&p| p > 1) {
                children_by_ppid.entry(parent).or_default().push(pid);
            }
            proc_map.insert(pid, ProcEntrySnapshot { ppid, comm, words });
        }
    }

    let mut out = Vec::new();
    fn push_codex_pid(
        out: &mut Vec<u32>,
        proc_map: &HashMap<u32, ProcEntrySnapshot>,
        pid_opt: Option<u32>,
    ) {
        let Some(p) = pid_opt else { return };
        if p <= 1 || out.contains(&p) {
            return;
        }
        let Some(entry) = proc_map.get(&p) else {
            return;
        };
        if is_codex_managed_daemon_words(&entry.words) {
            return;
        }
        out.push(p);
    }

    push_codex_pid(&mut out, &proc_map, fg_pid);
    push_codex_pid(&mut out, &proc_map, term_pid);

    if let Some(tp) = term_pid.filter(|&p| p > 1) {
        let mut stack = vec![tp];
        let mut visited = std::collections::HashSet::from([tp]);
        while let Some(cur) = stack.pop() {
            if let Some(kids) = children_by_ppid.get(&cur) {
                for &kid in kids {
                    if kid <= 1 || !visited.insert(kid) {
                        continue;
                    }
                    if let Some(entry) = proc_map.get(&kid) {
                        if is_codex_managed_daemon_words(&entry.words) {
                            continue;
                        }
                    }
                    push_codex_pid(&mut out, &proc_map, Some(kid));
                    stack.push(kid);
                }
            }
        }
    }

    if let Some(fp) = fg_pid.filter(|&p| p > 1) {
        if let Some(ppid) = proc_map.get(&fp).and_then(|e| e.ppid).filter(|&p| p > 1) {
            if let Some(parent) = proc_map.get(&ppid) {
                if is_shell_or_launcher_parent(&parent.words, &parent.comm) {
                    if let Some(sibs) = children_by_ppid.get(&ppid) {
                        for &sib in sibs {
                            if sib <= 1 {
                                continue;
                            }
                            if let Some(entry) = proc_map.get(&sib) {
                                if is_codex_managed_daemon_words(&entry.words) {
                                    continue;
                                }
                            }
                            push_codex_pid(&mut out, &proc_map, Some(sib));
                        }
                    }
                }
            }
        }
    }

    let mut remote_uris: Vec<String> = Vec::new();
    if let Some(uri) = extract_flag_socket_uri(fg_argv, "--remote") {
        remote_uris.push(uri);
    }
    let snapshot_pids = out.clone();
    for &p in &snapshot_pids {
        if let Some(entry) = proc_map.get(&p) {
            if let Some(uri) = extract_flag_socket_uri(&entry.words, "--remote") {
                if !remote_uris.contains(&uri) {
                    remote_uris.push(uri);
                }
            }
        }
    }
    if !remote_uris.is_empty() {
        let mut sorted_pids: Vec<u32> = proc_map.keys().copied().collect();
        sorted_pids.sort_unstable();
        for cand_pid in sorted_pids {
            let Some(entry) = proc_map.get(&cand_pid) else {
                continue;
            };
            if !is_codex_app_server_words(&entry.words) {
                continue;
            }
            if let Some(listen_uri) = extract_flag_socket_uri(&entry.words, "--listen") {
                if remote_uris.contains(&listen_uri) {
                    push_codex_pid(&mut out, &proc_map, Some(cand_pid));
                }
            }
        }
    }

    out
}

fn collect_terminal_process_tree_pids_in_proc(
    proc_root: &Path,
    term_pid: Option<u32>,
    fg_pid: Option<u32>,
) -> Vec<u32> {
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    if let Ok(entries) = fs::read_dir(proc_root) {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            let Some((alive, ppid, _)) = read_proc_stat_entry(&entry.path()) else {
                continue;
            };
            if !alive {
                continue;
            }
            if let Some(parent) = ppid.filter(|&p| p > 1) {
                children_by_ppid.entry(parent).or_default().push(pid);
            }
        }
    }

    let mut out = Vec::new();
    let mut stack = Vec::new();
    let mut visited = HashSet::new();
    for root in [term_pid, fg_pid].into_iter().flatten() {
        if root <= 1 || !visited.insert(root) {
            continue;
        }
        if proc_root.join(root.to_string()).is_dir() {
            out.push(root);
            stack.push(root);
        }
    }
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_by_ppid.get(&cur) {
            for &kid in kids {
                if kid <= 1 || !visited.insert(kid) {
                    continue;
                }
                out.push(kid);
                stack.push(kid);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn extract_antigravity_presence_uuid(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    if !is_uuid_36(stem) {
        return None;
    }
    let presence_dir = path.parent()?;
    if presence_dir.file_name()?.to_str()? != "presence" {
        return None;
    }
    let inside_antigravity_cli = presence_dir
        .ancestors()
        .skip(1)
        .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("antigravity-cli"));
    if !inside_antigravity_cli {
        return None;
    }
    validate_session_id(stem).ok()
}

fn antigravity_presence_uuid_from_fd_target(target: &Path) -> Option<String> {
    if let Some(sid) = extract_antigravity_presence_uuid(target) {
        return Some(sid);
    }
    fs::canonicalize(target)
        .ok()
        .and_then(|canon| extract_antigravity_presence_uuid(&canon))
}

fn extract_claude_session_id_from_fd_target(target: &Path) -> Option<String> {
    if target.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    let name = target.file_name()?.to_str()?;
    if name.starts_with("agent-") {
        return None;
    }
    let sid = validate_session_id(name.strip_suffix(".jsonl")?).ok()?;
    let projects_dir = target.parent()?.parent()?;
    if projects_dir.file_name()?.to_str()? != "projects" {
        return None;
    }
    Some(sid)
}

fn extract_kimi_lock_session_id(target: &Path) -> Option<String> {
    let name = target.file_name()?.to_str()?;
    let sid = validate_session_id(name.strip_suffix(".lock")?).ok()?;
    let sessions_dir = target.parent()?;
    if sessions_dir.file_name()?.to_str()? != "sessions" {
        return None;
    }
    if sessions_dir.parent()?.file_name()?.to_str()? != "locks" {
        return None;
    }
    Some(sid)
}

fn extract_kimi_session_dir_id(target: &Path) -> Option<String> {
    // Real layout: `<kimi_root>/sessions/<wd>/<sid>/agents/main/wire.jsonl`.
    let comps: Vec<&std::ffi::OsStr> = target.components().map(|c| c.as_os_str()).collect();
    for (idx, comp) in comps.iter().enumerate() {
        if *comp == "sessions" {
            let Some(sid_comp) = comps.get(idx + 2) else {
                continue;
            };
            if let Some(name) = sid_comp.to_str() {
                if let Ok(sid) = validate_session_id(name) {
                    return Some(sid);
                }
            }
        }
    }
    None
}

fn extract_pi_session_id_from_fd_target(target: &Path) -> Option<String> {
    if target.extension().and_then(|s| s.to_str()) != Some("jsonl") {
        return None;
    }
    let name = target.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    if let Some((_, tail)) = stem.rsplit_once('_') {
        if let Ok(sid) = validate_session_id(tail) {
            return Some(sid);
        }
    }
    let inside_sessions = target
        .components()
        .any(|c| c.as_os_str() == "sessions");
    if inside_sessions {
        let file = File::open(target).ok()?;
        let first = BufReader::new(file).lines().next()?.ok()?;
        let val = serde_json::from_str::<Value>(first.trim()).ok()?;
        if val.get("type").and_then(Value::as_str) == Some("session") {
            if let Some(sid) = val
                .get("id")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                return Some(sid);
            }
        }
    }
    None
}

pub fn lookup_session_id_for_terminal(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc(user_home, agent, term, Path::new("/proc"))
}

/// Lookup variant whose cwd fallback additionally excludes session ids already
/// occupied by other live terminals (`occupied`).
pub fn lookup_session_id_for_terminal_excluding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    occupied: &HashSet<String>,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc_excluding(
        user_home,
        agent,
        term,
        Path::new("/proc"),
        occupied,
    )
}

pub(crate) fn lookup_session_id_for_terminal_in_proc(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
) -> Option<String> {
    lookup_session_id_for_terminal_in_proc_excluding(
        user_home,
        agent,
        term,
        proc_root,
        &HashSet::new(),
    )
}

/// Normalized host session roots for cwd-fallback host exclusion checks.
fn host_session_roots(user_home: &Path, agent: AgentKind) -> Vec<PathBuf> {
    let mut roots = host_default_normalized_roots(user_home, agent);
    match agent {
        AgentKind::Pi => {
            roots.push(normalize_path_for_match(
                &user_home.join(".pi").join("agent").join("sessions"),
            ));
            roots.push(normalize_path_for_match(
                &user_home.join(".pi").join("agent"),
            ));
        }
        AgentKind::Grok => {
            roots.push(normalize_path_for_match(&user_home.join(".grok")));
        }
        AgentKind::Zcode => {
            roots.push(normalize_path_for_match(&user_home.join(".zcode")));
        }
        _ => {}
    }
    roots
}

/// True when the terminal is explicitly bound to a non-host isolated account
/// location: an `agent_panel.instance_dir` label, a non-host
/// `codinghub.agy_home` / `agent_panel.account_home` label, or an account-dir
/// env var (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, ...) in its live process tree
/// pointing outside the host roots. Such terminals must never fall back to
/// scanning the host `user_home` in the cwd fallback below.
fn term_has_explicit_nonhost_account_binding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
) -> bool {
    let label_nonempty = |key: &str| {
        term.labels
            .get(key)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if label_nonempty("agent_panel.instance_dir").is_some() {
        return true;
    }
    let home_norm = normalize_path_for_match(user_home);
    for key in ["codinghub.agy_home", "agent_panel.account_home"] {
        if let Some(raw) = label_nonempty(key) {
            if normalize_path_for_match(Path::new(&raw)) != home_norm {
                return true;
            }
        }
    }
    if term.foreground_pid().is_none() && term.pid.is_none() {
        return false;
    }
    let env_keys: &[&str] = match agent {
        AgentKind::Claude => &["CLAUDE_CONFIG_DIR"],
        AgentKind::Codex => &["CODEX_HOME"],
        AgentKind::Kimi => &["KIMI_CODE_HOME"],
        AgentKind::Pi => &["PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR"],
        AgentKind::Grok => &["GROK_HOME"],
        AgentKind::Antigravity => &["HOME"],
        AgentKind::Zcode => &["ZCODE_DATA_BASE_DIR", "ZCODE_HOME"],
        _ => &[],
    };
    if env_keys.is_empty() {
        return false;
    }
    let host_roots = host_session_roots(user_home, agent);
    let tree_pids =
        collect_terminal_process_tree_pids_in_proc(proc_root, term.pid, term.foreground_pid());
    for pid in tree_pids {
        for key in env_keys {
            if let Some(val) = read_proc_env_var(proc_root, pid, key) {
                let norm = normalize_path_for_match(Path::new(&val));
                if agent == AgentKind::Antigravity {
                    if norm != home_norm {
                        return true;
                    }
                } else if !host_roots.contains(&norm) {
                    return true;
                }
            }
        }
    }
    false
}

pub(crate) fn lookup_session_id_for_terminal_in_proc_excluding(
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    proc_root: &Path,
    occupied: &HashSet<String>,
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

    let mut codex_env_sessions_dirs: Vec<PathBuf> = Vec::new();
    if agent == AgentKind::Codex && (term.foreground_pid().is_some() || term.pid.is_some()) {
        let fg_argv = term.foreground_argv();
        let combined_fg = if !fg_argv.is_empty() {
            fg_argv
        } else {
            term.argv.clone()
        };
        let codex_pids = collect_codex_terminal_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
            &combined_fg,
        );
        // Priority 1: rollout-...-<uuid>.jsonl open fd across terminal codex process tree
        for &spid in &codex_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            if let Ok(entries) = fs::read_dir(&fd_dir) {
                for entry in entries.flatten() {
                    if let Ok(target) = fs::read_link(entry.path()) {
                        if let Some(sid) = extract_codex_rollout_uuid(&target) {
                            return Some(sid);
                        }
                    }
                }
            }
        }
        // Priority 2: thread-writer-locks/<uuid>.lock open fd (brand new empty session before turn 1)
        for &spid in &codex_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            if let Ok(entries) = fs::read_dir(&fd_dir) {
                for entry in entries.flatten() {
                    if let Ok(target) = fs::read_link(entry.path()) {
                        if let Some(sid) = extract_codex_lock_uuid(&target) {
                            return Some(sid);
                        }
                    }
                }
            }
        }
        // Collect CODEX_HOME/sessions and HOME/.codex/sessions from process tree environ for cwd fallback
        for &spid in &codex_pids {
            if let Some(ch) = read_proc_env_var(proc_root, spid, "CODEX_HOME") {
                let sdir = PathBuf::from(ch).join("sessions");
                if !codex_env_sessions_dirs.contains(&sdir) {
                    codex_env_sessions_dirs.push(sdir);
                }
            }
            if let Some(h) = read_proc_env_var(proc_root, spid, "HOME") {
                let sdir = PathBuf::from(h).join(".codex").join("sessions");
                if !codex_env_sessions_dirs.contains(&sdir) {
                    codex_env_sessions_dirs.push(sdir);
                }
            }
        }
    }

    if agent == AgentKind::Antigravity && (term.foreground_pid().is_some() || term.pid.is_some()) {
        let agy_pids = collect_terminal_process_tree_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
        );
        let mut presence_sids: BTreeSet<String> = BTreeSet::new();
        for &spid in &agy_pids {
            let fd_dir = proc_root.join(spid.to_string()).join("fd");
            let Ok(entries) = fs::read_dir(&fd_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(target) = fs::read_link(entry.path()) else {
                    continue;
                };
                if let Some(sid) = antigravity_presence_uuid_from_fd_target(&target) {
                    presence_sids.insert(sid);
                }
            }
        }
        if presence_sids.len() == 1 {
            return presence_sids.into_iter().next();
        }
    }

    // I-172: precise same-cwd multi-open matching via the terminal's whole live
    // process tree (wrapper scripts included), for the engines that previously only
    // inspected the single foreground pid and hard-coded host directories.
    let mut claude_extra_dirs: Vec<PathBuf> = Vec::new();
    let mut kimi_extra_roots: Vec<PathBuf> = Vec::new();
    let mut pi_extra_roots: Vec<PathBuf> = Vec::new();
    if term.foreground_pid().is_some() || term.pid.is_some() {
        let tree_pids = collect_terminal_process_tree_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
        );
        if !tree_pids.is_empty() {
            match agent {
                AgentKind::Claude => {
                    let (outcome, roots) = claude_tree_lookup(proc_root, user_home, &tree_pids);
                    claude_extra_dirs = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                AgentKind::Kimi => {
                    let (outcome, roots) = kimi_tree_lookup(proc_root, user_home, &tree_pids);
                    kimi_extra_roots = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                AgentKind::Zcode => match zcode_tree_lookup(proc_root, user_home, &tree_pids) {
                    TreeSessionLookup::Found(sid) => return Some(sid),
                    TreeSessionLookup::Ambiguous => return None,
                    TreeSessionLookup::NotFound => {}
                },
                AgentKind::Pi => {
                    let (outcome, roots) = pi_tree_lookup(proc_root, user_home, &tree_pids);
                    pi_extra_roots = roots;
                    match outcome {
                        TreeSessionLookup::Found(sid) => return Some(sid),
                        TreeSessionLookup::Ambiguous => return None,
                        TreeSessionLookup::NotFound => {}
                    }
                }
                _ => {}
            }
        }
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
        // B6-06: a terminal explicitly bound to a non-host isolated account
        // dir must never fall back to scanning host `user_home`; cwd-fallback
        // hits already occupied by other live terminals are excluded.
        let isolated_binding =
            term_has_explicit_nonhost_account_binding(user_home, agent, term, proc_root);
        let host_roots = host_session_roots(user_home, agent);
        let root_is_host = |root: &Path| host_roots.contains(&normalize_path_for_match(root));
        let cwd_hit = |s: &DiscoveredSession| {
            cwd_matches_term(&s.cwd, term_cwd, term_cwd_norm) && !occupied.contains(&s.session_id)
        };
        if agent == AgentKind::Codex {
            for sdir in &codex_env_sessions_dirs {
                if isolated_binding
                    && (root_is_host(sdir)
                        || root_is_host(&sdir.parent().unwrap_or(sdir)))
                {
                    continue;
                }
                let discovered = discover_codex_sessions_in_dir(sdir, 20);
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Claude {
            for root in &claude_extra_dirs {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                let discovered = discover_claude_sessions_at(root, 20, false, &|_| (None, None));
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Kimi {
            for root in &kimi_extra_roots {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                let discovered =
                    discover_kimi_sessions_at_root(root, user_home, 20, false, &|_, _| (None, None));
                if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                    return Some(found.session_id);
                }
            }
        }
        if agent == AgentKind::Pi {
            for root in &pi_extra_roots {
                if isolated_binding && root_is_host(root) {
                    continue;
                }
                for (path, mtime) in collect_pi_session_files(root).into_iter().take(40) {
                    if let Some(found) = parse_pi_session_file(&path, mtime) {
                        if cwd_hit(&found) {
                            return Some(found.session_id);
                        }
                    }
                }
            }
        }
        if !isolated_binding {
            let discovered = discover_sessions(user_home, Some(agent), 20);
            if let Some(found) = discovered.into_iter().find(&cwd_hit) {
                return Some(found.session_id);
            }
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

fn newer_timestamp(a: &str, b: &str) -> String {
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

fn discover_antigravity_sessions_with_accounts(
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
fn discover_antigravity_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let app_dir = user_home.join(".gemini").join("antigravity-cli");
    discover_antigravity_sessions_at(&app_dir, limit, false, &|_| (None, None))
}

fn discover_antigravity_sessions_at(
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
            }
        })
        .collect()
}

fn load_claude_sessions_cwd_map(claude_dir: &Path, is_isolated: bool) -> HashMap<String, String> {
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

fn discover_claude_sessions_with_accounts(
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

fn discover_claude_sessions_at(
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

fn collect_codex_rollouts_host(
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

fn discover_codex_sessions_with_accounts(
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

fn discover_codex_sessions_in_dir(sessions_dir: &Path, limit: usize) -> Vec<DiscoveredSession> {
    discover_codex_sessions_in_dir_with_profile(sessions_dir, limit, true, &|_| (None, None))
}

fn discover_codex_sessions_in_dir_with_profile(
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
            profile_name: None,
            profile_id: None,
        });
    }
    out
}

fn pi_session_files(user_home: &Path) -> Vec<(PathBuf, SystemTime)> {
    collect_pi_session_files(&user_home.join(".pi").join("agent").join("sessions"))
}

fn collect_pi_session_files(root: &Path) -> Vec<(PathBuf, SystemTime)> {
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
        profile_name: None,
        profile_id: None,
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

fn discover_kimi_sessions_with_accounts(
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
fn discover_kimi_sessions(user_home: &Path, limit: usize) -> Vec<DiscoveredSession> {
    let lookup = AccountLookupIndex::build(user_home, &[]);
    discover_kimi_sessions_with_accounts(user_home, &lookup, limit)
}

/// Read-only discovery of Kimi Code v2 sessions under `<kimi_root>`:
/// - `<sessions>/<wd_dir>/<session_dir>/state.json` (size-guarded, `wire.jsonl` is never read);
/// - `session_index.jsonl` entries whose `sessionDir` exists but was not covered by the walk.
fn discover_kimi_sessions_at_root(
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
        });
    }

    let _ = limit;
    out
}

/// Precise Pi session-file match for deletion (B6-01): never substring-match
/// the file name. A file matches only when its first line is a JSON
/// `{"type":"session","id":sid}` header with `id == sid`, or — headless
/// fallback — when the `file_stem` tail after the last `_` (the whole stem
/// when it contains no `_`) strictly equals `sid`. Symlinked files are
/// skipped entirely.
fn pi_session_file_matches_sid(path: &Path, sid: &str) -> bool {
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
fn delete_pi_session(user_home: &Path, sid: &str) -> Result<usize> {
    let sessions_root = user_home.join(".pi").join("agent").join("sessions");
    delete_pi_session_at_sessions_root(&sessions_root, sid)
}

fn delete_pi_session_at_sessions_root(sessions_root: &Path, sid: &str) -> Result<usize> {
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
fn is_safe_pi_session_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem != "subagent-artifacts"
        && !stem.contains('/')
        && !stem.contains('\\')
        && !stem.contains("..")
}

// Removes only the `subagent-artifacts/` entries owned by one session stem:
// exact `<stem>` or names starting with `<stem>-`, `<stem>_`, `<stem>.`.
// Symlinks (including the artifacts dir itself) are never followed or removed.
fn remove_pi_session_artifacts(proj_dir: &Path, stem: &str) -> Result<usize> {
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

/// Strict variant for session deletion: removes only a real regular file;
/// symlinks (and anything outside the expected root via a symlinked parent
/// component checked by callers) are refused and left untouched.
fn remove_real_regular_file_if_exists(path: &Path) -> Result<bool> {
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
fn is_real_dir_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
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

/// Deletes one Antigravity session inside a single `antigravity-cli` app dir.
/// Refuses a symlinked app dir outright and skips every symlinked subdir /
/// file, so an out-of-bounds symlink can never redirect deletion outside.
fn delete_antigravity_session_in_app_dir(app_dir: &Path, sid: &str) -> Result<usize> {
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

/// Deletes one Claude session inside a single claude config dir (`~/.claude`,
/// `~/.config/claude`, a zero-copy secondary account dir, or an isolated
/// instance dir). Symlinked roots/projects/files are refused outright.
fn delete_claude_session_in_dir(claude_dir: &Path, sid: &str) -> Result<usize> {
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

fn delete_codex_session_in_sessions_dir(sessions_dir: &Path, sid: &str) -> Result<usize> {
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

fn delete_kimi_session_in_root(kimi_root: &Path, sid: &str) -> Result<usize> {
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

/// Host-roots-only deletion entrypoint retained for compatibility; the HTTP
/// handler uses [`delete_session_on_disk_with_roots`] so secondary roots and
/// isolated instance dirs are swept as well.
#[cfg_attr(not(test), allow(dead_code))]
pub fn delete_session_on_disk(
    user_home: &Path,
    agent: AgentKind,
    session_id: &str,
) -> Result<usize> {
    delete_session_on_disk_with_roots(user_home, agent, session_id, &[], &[])
}

/// Extended deletion entry point: besides the host roots it also sweeps
/// zero-copy secondary account roots (`account_roots`, host-default roots are
/// skipped because the host pass already covers them) and isolated instance
/// dirs (`instance_dirs`). Candidate roots are de-duplicated by normalized
/// path, and every platform deleter refuses symlinked roots/subdirs/files so
/// deletion can never escape through an out-of-bounds symlink.
pub fn delete_session_on_disk_with_roots(
    user_home: &Path,
    agent: AgentKind,
    session_id: &str,
    account_roots: &[ZeroCopyAccountRoot],
    instance_dirs: &[PathBuf],
) -> Result<usize> {
    if !supports_session_resume(agent) {
        bail!("平台 {agent} 暂不支持历史会话删除");
    }
    let sid = validate_session_id(session_id)?;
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
    let sum = |mut total: usize, step: Result<usize>| -> Result<usize> {
        total += step?;
        Ok(total)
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
            let mut total = 0usize;
            for app_dir in dedup(candidates) {
                total = sum(total, delete_antigravity_session_in_app_dir(&app_dir, &sid))?;
            }
            Ok(total)
        }
        AgentKind::Claude => {
            let mut candidates = vec![
                user_home.join(".claude"),
                user_home.join(".config").join("claude"),
            ];
            candidates.extend(secondary_dirs);
            candidates.extend(instance_dirs.iter().cloned());
            let mut total = 0usize;
            for claude_dir in dedup(candidates) {
                total = sum(total, delete_claude_session_in_dir(&claude_dir, &sid))?;
            }
            Ok(total)
        }
        AgentKind::Codex => {
            let mut candidates = vec![user_home.join(".codex").join("sessions")];
            for dir in &secondary_dirs {
                candidates.push(dir.join("sessions"));
            }
            for dir in instance_dirs {
                candidates.push(dir.join("sessions"));
            }
            let mut total = 0usize;
            for sessions_dir in dedup(candidates) {
                total = sum(total, delete_codex_session_in_sessions_dir(&sessions_dir, &sid))?;
            }
            Ok(total)
        }
        AgentKind::Zcode => delete_zcode_session(user_home, &sid),
        AgentKind::Kimi => {
            let mut candidates = vec![user_home.join(".kimi-code"), user_home.join(".kimi")];
            candidates.extend(secondary_dirs);
            candidates.extend(instance_dirs.iter().cloned());
            let mut total = 0usize;
            for kimi_root in dedup(candidates) {
                total = sum(total, delete_kimi_session_in_root(&kimi_root, &sid))?;
            }
            Ok(total)
        }
        AgentKind::Pi => {
            let mut candidates = vec![user_home
                .join(".pi")
                .join("agent")
                .join("sessions")];
            for dir in &secondary_dirs {
                candidates.push(dir.join("sessions"));
            }
            for dir in instance_dirs {
                candidates.push(dir.join("sessions"));
                candidates.push(dir.clone());
            }
            let mut total = 0usize;
            for sessions_root in dedup(candidates) {
                total = sum(total, delete_pi_session_at_sessions_root(&sessions_root, &sid))?;
            }
            Ok(total)
        }
        _ => bail!("平台 {agent} 暂不支持历史会话删除"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeSessionLookup {
    NotFound,
    Found(String),
    Ambiguous,
}

fn push_unique_path(out: &mut Vec<PathBuf>, path: PathBuf) {
    if !out.contains(&path) {
        out.push(path);
    }
}

fn env_path_if_set(proc_root: &Path, pid: u32, key: &str) -> Option<PathBuf> {
    read_proc_env_var(proc_root, pid, key).map(PathBuf::from)
}

fn merge_tree_candidate_ids(
    saw_ambiguous: &mut bool,
    candidates: &BTreeSet<String>,
) -> Option<String> {
    match candidates.len() {
        0 => None,
        1 => candidates.iter().next().cloned(),
        _ => {
            *saw_ambiguous = true;
            None
        }
    }
}

/// I-181: resolve the owning zero-copy account of a running terminal by inspecting
/// `/proc` environments/process trees instead of relying on panel DB records.
pub fn resolve_running_profile_from_proc(
    proc_root: &Path,
    user_home: &Path,
    agent: AgentKind,
    term: &HerdrTerminal,
    account_roots: &[ZeroCopyAccountRoot],
) -> Option<String> {
    if !is_zero_copy_session_agent(agent) {
        return None;
    }
    let lookup = AccountLookupIndex::build(user_home, account_roots);
    if lookup.isolated_for(agent).is_empty() && !lookup.has_host_default(agent) {
        return None;
    }

    let pids = if agent == AgentKind::Codex {
        let fg_argv = term.foreground_argv();
        let combined_fg = if !fg_argv.is_empty() {
            fg_argv
        } else {
            term.argv.clone()
        };
        collect_codex_terminal_pids_in_proc(
            proc_root,
            term.pid,
            term.foreground_pid(),
            &combined_fg,
        )
    } else {
        collect_terminal_process_tree_pids_in_proc(proc_root, term.pid, term.foreground_pid())
    };

    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    match agent {
        AgentKind::Antigravity => {
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                    push_unique_path(&mut candidate_dirs, home);
                }
            }
            for key in ["agent_panel.account_home", "codinghub.agy_home"] {
                if let Some(raw) = term
                    .labels
                    .get(key)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                {
                    push_unique_path(&mut candidate_dirs, PathBuf::from(raw));
                }
            }
        }
        AgentKind::Claude => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(cfg) = env_path_if_set(proc_root, pid, "CLAUDE_CONFIG_DIR") {
                    push_unique_path(&mut explicit, cfg);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".claude"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        AgentKind::Codex => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "CODEX_HOME") {
                    push_unique_path(&mut explicit, home);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".codex"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        AgentKind::Kimi => {
            let mut explicit: Vec<PathBuf> = Vec::new();
            for &pid in &pids {
                if let Some(home) = env_path_if_set(proc_root, pid, "KIMI_CODE_HOME") {
                    push_unique_path(&mut explicit, home);
                }
            }
            if explicit.is_empty() {
                for &pid in &pids {
                    if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                        push_unique_path(&mut explicit, home.join(".kimi-code"));
                        push_unique_path(&mut explicit, home.join(".kimi"));
                    }
                }
            }
            candidate_dirs = explicit;
        }
        _ => return None,
    }

    let host_roots = host_default_normalized_roots(user_home, agent);
    let mut state = ProfileMergeState::Unknown;
    for candidate in candidate_dirs {
        let norm = normalize_path_for_match(&candidate);
        match lookup.match_canonical_isolated(agent, &norm) {
            CanonicalIsolatedMatch::Unambiguous(name) => state.merge_profile(Some(&name)),
            CanonicalIsolatedMatch::Ambiguous => state = ProfileMergeState::Conflicted,
            CanonicalIsolatedMatch::NotMatched => {
                if host_roots.iter().any(|root| root == &norm)
                    && lookup.has_host_default(agent)
                {
                    state.merge_profile(Some(HOST_DEFAULT_PROFILE_NAME));
                }
            }
        }
    }
    state.as_profile_name()
}

const AGY_LOG_MAX_FILES: usize = 120;
const AGY_LOG_MAX_BYTES: u64 = 32 * 1024 * 1024;
const AGY_LOG_MARKERS: &[&str] = &[
    "Resuming conversation ",
    "Streaming conversation ",
    "Starting conversation update stream for ",
    "GetConversationDetail: found conversation ",
    "Full redraw completed (RerenderAll) for conversation ",
    "Created conversation ",
    "Started conversation ",
    "for conversation ",
];

struct AgyLogOwner {
    log_dir: PathBuf,
    ownership: AccountOwnership,
    profile_id: Option<String>,
}

#[derive(Clone)]
struct AgyLogHit {
    mtime: SystemTime,
    file_name: String,
    ownership: AccountOwnership,
    profile_id: Option<String>,
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn antigravity_log_owners(user_home: &Path, lookup: &AccountLookupIndex) -> Vec<AgyLogOwner> {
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

fn list_antigravity_log_files(log_dir: &Path) -> Vec<(PathBuf, SystemTime, String)> {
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

fn antigravity_log_conversation_ids(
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
fn attribute_antigravity_sessions_from_logs(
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

fn claude_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Claude, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(cfg) = env_path_if_set(proc_root, pid, "CLAUDE_CONFIG_DIR") {
            push_unique_path(&mut roots, cfg);
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
            push_unique_path(&mut roots, home.join(".claude"));
        }
    }
    push_unique_path(&mut roots, user_home.join(".claude"));

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let mut saw_ambiguous = false;
    let mut pid_file_sids: BTreeSet<String> = BTreeSet::new();
    for root in &roots {
        for &pid in tree_pids {
            let path = root.join("sessions").join(format!("{pid}.json"));
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if let Some(sid) = val
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                pid_file_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &pid_file_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_claude_session_id_from_fd_target(&target) {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

fn kimi_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Kimi, &words) {
            cmd_sids.insert(sid);
        }
        match env_path_if_set(proc_root, pid, "KIMI_CODE_HOME") {
            Some(home) => push_unique_path(&mut roots, home),
            None => {
                if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
                    push_unique_path(&mut roots, home.join(".kimi-code"));
                    push_unique_path(&mut roots, home.join(".kimi"));
                }
            }
        }
    }
    push_unique_path(&mut roots, user_home.join(".kimi-code"));
    push_unique_path(&mut roots, user_home.join(".kimi"));

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let tree_pid_set: HashSet<u32> = tree_pids.iter().copied().collect();
    let mut saw_ambiguous = false;
    let mut lock_sids: BTreeSet<String> = BTreeSet::new();
    for root in &roots {
        let locks_dir = root.join("locks").join("sessions");
        let Ok(entries) = fs::read_dir(&locks_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let owner_pid = val
                .get("pid")
                .and_then(Value::as_i64)
                .and_then(|v| u32::try_from(v).ok());
            if !owner_pid.is_some_and(|p| tree_pid_set.contains(&p)) {
                continue;
            }
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(stem) = name.strip_suffix(".lock") {
                    if let Ok(sid) = validate_session_id(stem) {
                        lock_sids.insert(sid);
                    }
                }
            }
            if let Some(sid) = val
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(|s| validate_session_id(s).ok())
            {
                lock_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &lock_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_kimi_lock_session_id(&target)
                .or_else(|| extract_kimi_session_dir_id(&target))
            {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

fn zcode_tree_lookup(proc_root: &Path, user_home: &Path, tree_pids: &[u32]) -> TreeSessionLookup {
    let mut db_paths: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Zcode, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(base) = env_path_if_set(proc_root, pid, "ZCODE_DATA_BASE_DIR") {
            push_unique_path(&mut db_paths, base.join("db").join("db.sqlite"));
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "ZCODE_HOME") {
            push_unique_path(&mut db_paths, home.join("cli").join("db").join("db.sqlite"));
        }
        if let Some(home) = env_path_if_set(proc_root, pid, "HOME") {
            push_unique_path(
                &mut db_paths,
                home.join(".zcode").join("cli").join("db").join("db.sqlite"),
            );
        }
    }
    push_unique_path(
        &mut db_paths,
        user_home
            .join(".zcode")
            .join("cli")
            .join("db")
            .join("db.sqlite"),
    );

    if cmd_sids.len() == 1 {
        return TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap());
    }
    if cmd_sids.len() > 1 {
        return TreeSessionLookup::Ambiguous;
    }

    let mut saw_ambiguous = false;
    let mut db_sids: BTreeSet<String> = BTreeSet::new();
    for db_path in &db_paths {
        let Ok(conn) = open_sqlite_readonly(db_path) else {
            continue;
        };
        for &pid in tree_pids {
            let Ok(raw_sid) = conn.query_row(
                "SELECT session_id FROM session_runtime_presence WHERE process_id = ?1 LIMIT 1",
                params![pid as i64],
                |r| r.get::<_, String>(0),
            ) else {
                continue;
            };
            if let Ok(sid) = validate_session_id(&raw_sid) {
                db_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &db_sids) {
        return TreeSessionLookup::Found(sid);
    }

    if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    }
}

fn pi_tree_lookup(
    proc_root: &Path,
    user_home: &Path,
    tree_pids: &[u32],
) -> (TreeSessionLookup, Vec<PathBuf>) {
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut cmd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let words = read_proc_cmdline_words(&proc_root.join(pid.to_string()));
        if let Some(sid) = extract_session_id_from_argv(AgentKind::Pi, &words) {
            cmd_sids.insert(sid);
        }
        if let Some(dir) = env_path_if_set(proc_root, pid, "PI_CODING_AGENT_SESSION_DIR") {
            push_unique_path(&mut roots, dir);
        }
        if let Some(dir) = env_path_if_set(proc_root, pid, "PI_CODING_AGENT_DIR") {
            push_unique_path(&mut roots, dir.join("sessions"));
        }
    }
    push_unique_path(
        &mut roots,
        user_home.join(".pi").join("agent").join("sessions"),
    );

    if cmd_sids.len() == 1 {
        return (
            TreeSessionLookup::Found(cmd_sids.into_iter().next().unwrap()),
            roots,
        );
    }
    if cmd_sids.len() > 1 {
        return (TreeSessionLookup::Ambiguous, roots);
    }

    let mut saw_ambiguous = false;
    let mut fd_sids: BTreeSet<String> = BTreeSet::new();
    for &pid in tree_pids {
        let fd_dir = proc_root.join(pid.to_string()).join("fd");
        let Ok(entries) = fs::read_dir(&fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(sid) = extract_pi_session_id_from_fd_target(&target) {
                fd_sids.insert(sid);
            }
        }
    }
    if let Some(sid) = merge_tree_candidate_ids(&mut saw_ambiguous, &fd_sids) {
        return (TreeSessionLookup::Found(sid), roots);
    }

    let outcome = if saw_ambiguous {
        TreeSessionLookup::Ambiguous
    } else {
        TreeSessionLookup::NotFound
    };
    (outcome, roots)
}

fn cwd_matches_term(session_cwd: &str, term_cwd: &str, term_cwd_norm: &str) -> bool {
    let sc = session_cwd.trim();
    !sc.is_empty() && (sc == term_cwd || sc.trim_end_matches('/') == term_cwd_norm)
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
        assert!(supports_session_resume(AgentKind::Opencode));
        assert!(supports_session_resume(AgentKind::Omp));
        assert_eq!(
            build_resume_argv(AgentKind::Opencode, "oc-1", true, &[]).unwrap(),
            vec!["opencode", "--auto", "--session", "oc-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Opencode, "oc-1", false, &[]).unwrap(),
            vec!["opencode", "--session", "oc-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Omp, "omp-1", true, &[]).unwrap(),
            vec!["omp", "--auto-approve", "--resume", "omp-1"]
        );
        assert_eq!(
            build_resume_argv(AgentKind::Omp, "omp-1", false, &[]).unwrap(),
            vec!["omp", "--resume", "omp-1"]
        );
        assert!(build_resume_argv(AgentKind::Gemini, "g-1", false, &[]).is_err());

        // Launch argv across all 8 registered engines + unregistered fallback
        assert_eq!(
            build_launch_argv(AgentKind::Claude, true, &["--model".into(), "sonnet".into()]),
            vec!["claude", "--dangerously-skip-permissions", "--model", "sonnet"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Claude, false, &[]),
            vec!["claude"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Codex, true, &[]),
            vec!["codex", "--dangerously-bypass-approvals-and-sandbox"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Antigravity, true, &[]),
            vec!["agy", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Zcode, true, &[]),
            vec!["zcode", "--mode", "yolo"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Pi, true, &[]),
            vec!["pi", "--approve"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Kimi, true, &[]),
            vec!["kimi", "--auto"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Opencode, true, &[]),
            vec!["opencode", "--auto"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Omp, true, &[]),
            vec!["omp", "--auto-approve"]
        );
        assert_eq!(
            build_launch_argv(AgentKind::Gemini, true, &["--foo".into()]),
            vec!["gemini", "--foo"]
        );
    }

    #[test]
    fn launch_and_resume_argv_from_config_follow_temp_engines_json() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();

        let custom = json!({
            "schemaVersion": 1,
            "engines": {
                "pi": {
                    "kind": "herdrNative",
                    "hcAgent": "pi",
                    "binary": "pi-alt",
                    "fullAccessFlags": ["--yolo-flag"],
                    "sessionArg": { "kind": "flag", "flag": "--sid" },
                    "launchCmd": { "standard": "{binary}", "fullAccess": "{binary} {fullAccessFlags}" },
                    "resumeCmd": { "standard": "{binary} --sid {id}", "fullAccess": "{binary} {fullAccessFlags} --sid {id}" }
                }
            }
        });
        fs::write(
            data.join("engines.json"),
            serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        assert_eq!(
            build_launch_argv_from_config(&cfg, AgentKind::Pi, true, &["--bar".into()]).unwrap(),
            vec!["pi-alt", "--yolo-flag", "--bar"]
        );
        assert_eq!(
            build_launch_argv_from_config(&cfg, AgentKind::Pi, false, &[]).unwrap(),
            vec!["pi-alt"]
        );
        assert_eq!(
            build_resume_argv_from_config(&cfg, AgentKind::Pi, "s-42", true, &[]).unwrap(),
            vec!["pi-alt", "--yolo-flag", "--sid", "s-42"]
        );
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
    #[cfg(unix)]
    fn delete_session_on_disk_with_roots_covers_secondary_instance_and_config_roots() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // Claude in ~/.config/claude.
        let cfg_proj = home.join(".config/claude/projects/-tmp-w");
        fs::create_dir_all(&cfg_proj).unwrap();
        fs::write(
            cfg_proj.join("cl-cfg.jsonl"),
            "{\"sessionId\":\"cl-cfg\",\"cwd\":\"/tmp/w\"}\n",
        )
        .unwrap();
        // Claude zero-copy secondary account root.
        let sec = tmp.path().join("accounts/claude-sec");
        fs::create_dir_all(sec.join("projects/-tmp-w")).unwrap();
        fs::write(
            sec.join("projects/-tmp-w/cl-sec.jsonl"),
            "{\"sessionId\":\"cl-sec\",\"cwd\":\"/tmp/w\"}\n",
        )
        .unwrap();
        // Claude isolated instance dir.
        let inst = tmp.path().join("instances/cl-inst");
        fs::create_dir_all(inst.join("projects/-tmp-w")).unwrap();
        fs::write(
            inst.join("projects/-tmp-w/cl-inst.jsonl"),
            "{\"sessionId\":\"cl-inst\",\"cwd\":\"/tmp/w\"}\n",
        )
        .unwrap();
        // Out-of-bounds symlink escape: secondary root whose projects dir is a
        // symlink to an outside dir holding the target session file.
        let outside_proj = tmp.path().join("outside-projects/-tmp-w");
        fs::create_dir_all(&outside_proj).unwrap();
        fs::write(
            outside_proj.join("cl-esc.jsonl"),
            "{\"sessionId\":\"cl-esc\",\"cwd\":\"/tmp/w\"}\n",
        )
        .unwrap();
        let sec_esc = tmp.path().join("accounts/claude-sec-esc");
        fs::create_dir_all(&sec_esc).unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("outside-projects"),
            sec_esc.join("projects"),
        )
        .unwrap();

        let roots = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: sec.clone(),
                is_host_default: false,
                profile_name: "Claude Sec".into(),
                profile_id: Some("pid-sec".into()),
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: sec_esc.clone(),
                is_host_default: false,
                profile_name: "Claude Sec Esc".into(),
                profile_id: Some("pid-sec-esc".into()),
            },
        ];
        let n = delete_session_on_disk_with_roots(
            &home,
            AgentKind::Claude,
            "cl-cfg",
            &roots,
            &[inst.clone()],
        )
        .unwrap();
        assert!(n >= 1, "~/.config/claude session must be deleted");
        assert!(!cfg_proj.join("cl-cfg.jsonl").exists());

        let n = delete_session_on_disk_with_roots(
            &home,
            AgentKind::Claude,
            "cl-sec",
            &roots,
            &[inst.clone()],
        )
        .unwrap();
        assert!(n >= 1, "secondary-root session must be deleted");
        assert!(!sec.join("projects/-tmp-w/cl-sec.jsonl").exists());

        let n = delete_session_on_disk_with_roots(
            &home,
            AgentKind::Claude,
            "cl-inst",
            &roots,
            &[inst.clone()],
        )
        .unwrap();
        assert!(n >= 1, "isolated instance session must be deleted");
        assert!(!inst.join("projects/-tmp-w/cl-inst.jsonl").exists());

        // Symlink escape refused: outside file survives, nothing removed.
        let n = delete_session_on_disk_with_roots(&home, AgentKind::Claude, "cl-esc", &roots, &[])
            .unwrap();
        assert_eq!(n, 0, "symlinked projects root must be refused");
        assert!(outside_proj.join("cl-esc.jsonl").exists());

        // Kimi dual roots (~/.kimi-code + ~/.kimi) plus atomic index rewrite.
        let km_main = home.join(".kimi-code/sessions/wd1/km-both");
        let km_alt = home.join(".kimi/sessions/wd1/km-both");
        fs::create_dir_all(&km_main).unwrap();
        fs::write(km_main.join("state.json"), "{}").unwrap();
        fs::create_dir_all(&km_alt).unwrap();
        fs::write(km_alt.join("state.json"), "{}").unwrap();
        let index = home.join(".kimi-code/session_index.jsonl");
        fs::write(
            &index,
            "{\"sessionId\":\"km-both\",\"sessionDir\":\"x\"}\n{\"sessionId\":\"km-keep\",\"sessionDir\":\"y\"}\n",
        )
        .unwrap();
        let n = delete_session_on_disk_with_roots(&home, AgentKind::Kimi, "km-both", &[], &[])
            .unwrap();
        assert!(n >= 3, "both kimi roots + index line must be removed, n={n}");
        assert!(!km_main.exists());
        assert!(!km_alt.exists());
        let index_after = fs::read_to_string(&index).unwrap();
        assert!(!index_after.contains("km-both"));
        assert!(index_after.contains("km-keep"));
    }

    #[test]
    fn delete_pi_session_cascades_companion_dir_and_subagent_artifacts() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = home.join(".pi/agent/sessions/proj-a");
        let art = proj.join("subagent-artifacts");
        let sid = "pi-del-1";
        let stem = "2026-12-08_pi-del-1";
        fs::create_dir_all(proj.join(stem).join("forks")).unwrap();
        fs::create_dir_all(art.join(format!("{stem}-bundle"))).unwrap();
        fs::write(
            proj.join(format!("{stem}.jsonl")),
            format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
        )
        .unwrap();
        fs::write(proj.join(stem).join("forks/child.jsonl"), b"{}").unwrap();
        fs::write(proj.join(stem).join("notes.txt"), b"note").unwrap();
        fs::write(art.join(format!("{stem}-alpha_meta.json")), b"{}").unwrap();
        fs::write(art.join(format!("{stem}_run.log")), b"log").unwrap();
        fs::write(art.join(format!("{stem}.out")), b"out").unwrap();
        fs::write(art.join(stem), b"exact").unwrap();
        fs::write(art.join(format!("{stem}-bundle/state.json")), b"{}").unwrap();

        let removed = delete_pi_session(&home, sid).unwrap();
        assert!(removed >= 7, "removed = {removed}");
        assert!(!proj.join(format!("{stem}.jsonl")).exists());
        assert!(!proj.join(stem).exists());
        assert!(!art.join(format!("{stem}-alpha_meta.json")).exists());
        assert!(!art.join(format!("{stem}_run.log")).exists());
        assert!(!art.join(format!("{stem}.out")).exists());
        assert!(!art.join(stem).exists());
        assert!(!art.join(format!("{stem}-bundle")).exists());
        assert!(art.is_dir(), "artifacts dir itself must survive");
    }

    #[test]
    fn delete_pi_session_preserves_other_sessions_and_artifacts() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = home.join(".pi/agent/sessions/proj-a");
        let art = proj.join("subagent-artifacts");
        let del_sid = "pi-del-2";
        let del_stem = "2026-12-08_pi-del-2";
        let keep_sid = "pi-keep-2";
        let keep_stem = "2026-12-08_pi-keep-2";
        fs::create_dir_all(proj.join(del_stem)).unwrap();
        fs::create_dir_all(proj.join(keep_stem).join("forks")).unwrap();
        fs::create_dir_all(&art).unwrap();
        for (stem, sid) in [(del_stem, del_sid), (keep_stem, keep_sid)] {
            fs::write(
                proj.join(format!("{stem}.jsonl")),
                format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
            )
            .unwrap();
        }
        fs::write(proj.join(keep_stem).join("forks/child.jsonl"), b"{}").unwrap();
        for entry in [
            format!("{del_stem}-alpha_meta.json"),
            format!("{keep_stem}-alpha_meta.json"),
            format!("{keep_stem}_run.log"),
            format!("{keep_stem}.out"),
            keep_stem.to_string(),
            "other-session_meta.json".to_string(),
        ] {
            fs::write(art.join(&entry), b"keep").unwrap();
        }

        delete_pi_session(&home, del_sid).unwrap();
        assert!(!proj.join(format!("{del_stem}.jsonl")).exists());
        assert!(!proj.join(del_stem).exists());
        assert!(!art.join(format!("{del_stem}-alpha_meta.json")).exists());
        assert!(proj.join(format!("{keep_stem}.jsonl")).exists());
        assert!(proj.join(keep_stem).join("forks/child.jsonl").exists());
        for entry in [
            format!("{keep_stem}-alpha_meta.json"),
            format!("{keep_stem}_run.log"),
            format!("{keep_stem}.out"),
            keep_stem.to_string(),
            "other-session_meta.json".to_string(),
        ] {
            assert!(art.join(&entry).exists(), "{entry} must survive");
        }
        assert!(art.is_dir());
    }

    #[test]
    #[cfg(unix)]
    fn delete_pi_session_refuses_symlinked_companion_and_artifacts() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = home.join(".pi/agent/sessions/proj-a");
        let outside = tmp.path().join("outside");
        let ext_companion = outside.join("companion-target");
        let ext_artifacts = outside.join("artifacts-target");
        let sid = "pi-del-3";
        let stem = "2026-12-08_pi-del-3";
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&ext_companion).unwrap();
        fs::create_dir_all(&ext_artifacts).unwrap();
        fs::write(ext_companion.join("keep.txt"), b"external companion").unwrap();
        fs::write(
            ext_artifacts.join(format!("{stem}-evil_meta.json")),
            b"external artifact",
        )
        .unwrap();
        fs::write(
            proj.join(format!("{stem}.jsonl")),
            format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
        )
        .unwrap();
        symlink(&ext_companion, proj.join(stem)).unwrap();
        symlink(&ext_artifacts, proj.join("subagent-artifacts")).unwrap();

        let removed = delete_pi_session(&home, sid).unwrap();
        assert_eq!(removed, 1, "only the .jsonl may be removed");
        assert!(!proj.join(format!("{stem}.jsonl")).exists());
        assert!(proj.join(stem).is_symlink());
        assert!(proj.join("subagent-artifacts").is_symlink());
        assert!(ext_companion.join("keep.txt").exists());
        assert!(ext_artifacts
            .join(format!("{stem}-evil_meta.json"))
            .exists());
    }

    #[test]
    #[cfg(unix)]
    fn delete_pi_session_skips_symlinked_artifact_entries() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = home.join(".pi/agent/sessions/proj-a");
        let art = proj.join("subagent-artifacts");
        let outside = tmp.path().join("outside");
        let sid = "pi-del-4";
        let stem = "2026-12-08_pi-del-4";
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&art).unwrap();
        fs::create_dir_all(outside.join("ext-dir")).unwrap();
        fs::write(outside.join("ext-dir/keep.txt"), b"external dir").unwrap();
        fs::write(outside.join("ext-file"), b"external file").unwrap();
        fs::write(
            proj.join(format!("{stem}.jsonl")),
            format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/pi"}}"#),
        )
        .unwrap();
        symlink(outside.join("ext-dir"), art.join(format!("{stem}-dir"))).unwrap();
        symlink(outside.join("ext-file"), art.join(format!("{stem}-file"))).unwrap();
        fs::write(art.join(format!("{stem}-real.log")), b"owned").unwrap();

        delete_pi_session(&home, sid).unwrap();
        assert!(!art.join(format!("{stem}-real.log")).exists());
        assert!(art.join(format!("{stem}-dir")).is_symlink());
        assert!(art.join(format!("{stem}-file")).is_symlink());
        assert!(outside.join("ext-dir/keep.txt").exists());
        assert!(outside.join("ext-file").exists());
    }

    #[test]
    #[cfg(unix)]
    fn delete_pi_session_never_substring_matches_and_skips_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let proj = home.join(".pi/agent/sessions/proj-a");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&outside).unwrap();

        // Bystander session that substring probes must never touch.
        let keep = proj.join("2026-01-01_keep-1.jsonl");
        fs::write(
            &keep,
            "{\"type\":\"session\",\"id\":\"keep-1\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        // Header-identified target under a non-standard file name.
        let header_target = proj.join("random-name.jsonl");
        fs::write(
            &header_target,
            "{\"type\":\"session\",\"id\":\"pi-target-1\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        // Headless target: no session header, stem tail carries the id.
        let headless = proj.join("2026-01-02_pi-head-1.jsonl");
        fs::write(&headless, "{\"type\":\"message\",\"message\":{}}\n").unwrap();
        // Symlinked session file pointing outside: must be skipped entirely.
        let outside_file = outside.join("real.jsonl");
        fs::write(
            &outside_file,
            "{\"type\":\"session\",\"id\":\"pi-link-1\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let link = proj.join("2026-01-03_pi-link-1.jsonl");
        symlink(&outside_file, &link).unwrap();

        // Substring / extension / date probes delete nothing.
        for probe in ["jsonl", "2026", "keep"] {
            let removed = delete_pi_session(&home, probe).unwrap();
            assert_eq!(removed, 0, "probe {probe} must not delete anything");
            assert!(keep.exists(), "bystander must survive probe {probe}");
        }

        // Precise header match deletes exactly the header target.
        let removed = delete_pi_session(&home, "pi-target-1").unwrap();
        assert_eq!(removed, 1);
        assert!(!header_target.exists());
        assert!(keep.exists());

        // Headless stem-tail match deletes exactly the headless file.
        let removed = delete_pi_session(&home, "pi-head-1").unwrap();
        assert_eq!(removed, 1);
        assert!(!headless.exists());

        // Symlinked file is skipped: neither link nor target is removed.
        let removed = delete_pi_session(&home, "pi-link-1").unwrap();
        assert_eq!(removed, 0);
        assert!(link.is_symlink());
        assert!(outside_file.exists());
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
        let _env_guard = PROJECTS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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

    #[test]
    #[cfg(unix)]
    fn codex_process_tree_lookup_detects_rollout_lock_codex_home_and_skips_managed_daemon() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let codex_iso_home = tmp.path().join("codex-iso-home");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(codex_iso_home.join("sessions/2026/12/03")).unwrap();

        let sid_rollout = "11111111-2222-3333-4444-555555555555";
        let sid_lock = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let sid_daemon = "99999999-8888-7777-6666-555555555555";
        let sid_env = "77777777-6666-5555-4444-333333333333";

        let rollout_target = tmp
            .path()
            .join(format!("rollout-2026-12-03T10-00-00-{sid_rollout}.jsonl"));
        fs::write(&rollout_target, "{}\n").unwrap();
        let lock_dir = tmp.path().join("thread-writer-locks");
        fs::create_dir_all(&lock_dir).unwrap();
        let lock_target = lock_dir.join(format!("{sid_lock}.lock"));
        fs::write(&lock_target, "").unwrap();
        let daemon_rollout = tmp
            .path()
            .join(format!("rollout-2026-12-03T09-00-00-{sid_daemon}.jsonl"));
        fs::write(&daemon_rollout, "{}\n").unwrap();

        let make_proc = |pid: u32, ppid: u32, comm: &str, argv: &[&str], env: &[(&str, &str)], fds: &[(&str, &Path)]| {
            let pdir = proc_root.join(pid.to_string());
            fs::create_dir_all(&pdir).unwrap();
            fs::write(
                pdir.join("stat"),
                format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"),
            )
            .unwrap();
            let mut cmd = argv.join("\0");
            cmd.push('\0');
            fs::write(pdir.join("cmdline"), cmd).unwrap();
            if !env.is_empty() {
                let mut eb = env
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join("\0");
                eb.push('\0');
                fs::write(pdir.join("environ"), eb).unwrap();
            }
            if !fds.is_empty() {
                let fd_dir = pdir.join("fd");
                fs::create_dir_all(&fd_dir).unwrap();
                for (n, target) in fds {
                    std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
                }
            }
        };

        // Case 1: launcher (5000) -> codex --remote (5002) + private app-server (5003, lock fd)
        // Plus an unrelated --managed-daemon (5999) under ppid 1 holding daemon_rollout (must be skipped!)
        make_proc(
            5000,
            1,
            "codex-pane-laun",
            &["bash", "/opt/scripts/codex-pane-launch.sh", "codex"],
            &[],
            &[],
        );
        make_proc(
            5002,
            5000,
            "codex",
            &["codex", "--remote", "unix:///tmp/codex-pane-a/codex.sock"],
            &[],
            &[],
        );
        make_proc(
            5003,
            5000,
            "codex",
            &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-a/codex.sock"],
            &[("CODEX_HOME", &codex_iso_home.display().to_string())],
            &[("3", &lock_target)],
        );
        make_proc(
            5999,
            5000,
            "codex",
            &["codex", "app-server", "--managed-daemon"],
            &[],
            &[("3", &daemon_rollout)],
        );

        let lock_term = HerdrTerminal {
            address: "t-lock".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("codex".into()),
            cwd: "/nowhere".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(4999),
            foreground: Some(json!({
                "pid": 5002,
                "argv": ["codex", "--remote", "unix:///tmp/codex-pane-a/codex.sock"]
            })),
        };
        let collected = collect_codex_terminal_pids_in_proc(
            &proc_root,
            lock_term.pid,
            lock_term.foreground_pid(),
            &lock_term.foreground_argv(),
        );
        assert!(collected.contains(&5002));
        assert!(collected.contains(&5003));
        assert!(!collected.contains(&5999), "managed-daemon 必须排除");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &lock_term, &proc_root),
            Some(sid_lock.into())
        );

        // Case 2: rollout fd wins over lock fd (Priority 1 > Priority 2) via --remote/--listen match
        make_proc(
            6002,
            1,
            "codex",
            &["codex", "--remote", "unix:///tmp/codex-pane-b/codex.sock"],
            &[],
            &[("4", &lock_target)],
        );
        make_proc(
            6003,
            1,
            "codex",
            &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-b/codex.sock"],
            &[],
            &[("3", &rollout_target)],
        );
        let rollout_term = HerdrTerminal {
            address: "t-rollout".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("codex".into()),
            cwd: "/nowhere".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(6000),
            foreground: Some(json!({
                "pid": 6002,
                "argv": ["codex", "--remote", "unix:///tmp/codex-pane-b/codex.sock"]
            })),
        };
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &rollout_term, &proc_root),
            Some(sid_rollout.into())
        );

        // Case 3: CODEX_HOME env fallback from app-server child when no fd is open
        let proj_cwd = tmp.path().join("proj-env");
        fs::create_dir_all(&proj_cwd).unwrap();
        fs::write(
            codex_iso_home.join(format!("sessions/2026/12/03/rollout-2026-12-03T11-00-00-{sid_env}.jsonl")),
            format!(
                "{{\"timestamp\":\"2026-12-03T11:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{sid_env}\",\"cwd\":\"{}\"}}}}\n",
                proj_cwd.display()
            ),
        )
        .unwrap();
        make_proc(
            7002,
            1,
            "codex",
            &["codex", "--remote", "unix:///tmp/codex-pane-c/codex.sock"],
            &[],
            &[],
        );
        make_proc(
            7003,
            1,
            "codex",
            &["codex", "app-server", "--listen", "unix:///tmp/codex-pane-c/codex.sock"],
            &[("CODEX_HOME", &codex_iso_home.display().to_string())],
            &[],
        );
        let env_term = HerdrTerminal {
            address: "t-env".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("codex".into()),
            cwd: proj_cwd.display().to_string(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(7000),
            foreground: Some(json!({
                "pid": 7002,
                "argv": ["codex", "--remote", "unix:///tmp/codex-pane-c/codex.sock"]
            })),
        };
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Codex, &env_term, &proc_root),
            Some(sid_env.into())
        );
    }

    #[cfg(unix)]
    fn write_fake_proc_entry(
        proc_root: &Path,
        pid: u32,
        ppid: u32,
        comm: &str,
        argv: &[&str],
        fds: &[(&str, &Path)],
    ) {
        let pdir = proc_root.join(pid.to_string());
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("stat"),
            format!(
                "{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"
            ),
        )
        .unwrap();
        let mut cmd = argv.join("\0");
        cmd.push('\0');
        fs::write(pdir.join("cmdline"), cmd).unwrap();
        if !fds.is_empty() {
            let fd_dir = pdir.join("fd");
            fs::create_dir_all(&fd_dir).unwrap();
            for (n, target) in fds {
                std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
            }
        }
    }

    #[cfg(unix)]
    fn agy_terminal(address: &str, pid: u32, fg_pid: u32, cwd: &str) -> HerdrTerminal {
        HerdrTerminal {
            address: address.into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("antigravity".into()),
            cwd: cwd.into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: Some(pid),
            foreground: Some(json!({
                "pid": fg_pid,
                "argv": ["bash", "/opt/codinghub/scripts/run-session.sh"]
            })),
        }
    }

    #[test]
    #[cfg(unix)]
    fn antigravity_presence_lookup_matches_wrapped_agy_process_host_layout() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        fs::create_dir_all(&proc_root).unwrap();
        let presence = home.join(".gemini/antigravity-cli/presence");
        fs::create_dir_all(&presence).unwrap();

        let sid = "9dc54195-1111-4222-8333-444455556666";
        let lock_path = presence.join(format!("{sid}.lock"));
        fs::write(&lock_path, b"").unwrap();

        // run-session.sh wrapping bash is the foreground pid; agy is its child.
        write_fake_proc_entry(&proc_root, 5100, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(
            &proc_root,
            5101,
            5100,
            "bash",
            &["bash", "/opt/codinghub/scripts/run-session.sh"],
            &[],
        );
        write_fake_proc_entry(
            &proc_root,
            5102,
            5101,
            "agy",
            &["agy", "--conversation", sid],
            &[("9", &lock_path)],
        );

        let term = agy_terminal("t-agy-host", 5100, 5101, "/tmp/agy-proj");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &term,
                &proc_root
            ),
            Some(sid.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn antigravity_presence_lookup_disambiguates_two_sessions_sharing_cwd() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let app = home.join(".gemini/antigravity-cli");
        let conv_dir = app.join("conversations");
        let presence = app.join("presence");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&conv_dir).unwrap();
        fs::create_dir_all(&presence).unwrap();

        let sid_old = "11111111-aaaa-4bbb-8ccc-dddddddddddd";
        let sid_new = "22222222-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let db_old = conv_dir.join(format!("{sid_old}.db"));
        let db_new = conv_dir.join(format!("{sid_new}.db"));
        for db in [&db_old, &db_new] {
            fs::write(db, b"agy").unwrap();
        }
        let lock_old = presence.join(format!("{sid_old}.lock"));
        let lock_new = presence.join(format!("{sid_new}.lock"));
        fs::write(&lock_old, b"").unwrap();
        fs::write(&lock_new, b"").unwrap();

        let set_mtime = |path: &Path, secs: u64| {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
                .unwrap();
        };
        set_mtime(&db_old, 1_790_000_000);
        set_mtime(&db_new, 1_795_000_000);

        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(&format!(
            r#"CREATE TABLE conversation_summaries (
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
              ('{sid_old}', 'Old', 'old', '["file:///tmp/agy-shared"]', '2026-11-01 00:00:00+00:00', 1, '', 0, ''),
              ('{sid_new}', 'New', 'new', '["file:///tmp/agy-shared"]', '2026-12-01 00:00:00+00:00', 2, '', 0, '');"#
        ))
        .unwrap();
        drop(conn);

        write_fake_proc_entry(&proc_root, 5200, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5201, 5200, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(&proc_root, 5202, 5201, "agy", &["agy"], &[("7", &lock_old)]);
        write_fake_proc_entry(&proc_root, 5210, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5211, 5210, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(&proc_root, 5212, 5211, "agy", &["agy"], &[("7", &lock_new)]);

        let term_old = agy_terminal("t-agy-old", 5200, 5201, "/tmp/agy-shared");
        let term_new = agy_terminal("t-agy-new", 5210, 5211, "/tmp/agy-shared");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &term_old,
                &proc_root
            ),
            Some(sid_old.into())
        );
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &term_new,
                &proc_root
            ),
            Some(sid_new.into())
        );

        // Sanity: without fd evidence the shared cwd fallback still resolves the newest session.
        let bare = HerdrTerminal {
            address: "t-agy-bare".into(),
            name: None,
            labels: BTreeMap::new(),
            argv: vec!["/bin/bash".into()],
            agent: Some("antigravity".into()),
            cwd: "/tmp/agy-shared".into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid: None,
            foreground: None,
        };
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &bare,
                &proc_root
            ),
            Some(sid_new.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn antigravity_presence_lookup_matches_isolated_real_and_symlinked_layouts() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        fs::create_dir_all(&proc_root).unwrap();

        // Isolated account with a real presence directory.
        let acct_real = tmp.path().join("acct-real");
        let presence_real = acct_real.join(".gemini/antigravity-cli/presence");
        fs::create_dir_all(&presence_real).unwrap();
        let sid_real = "33333333-cccc-4ddd-8eee-ffffffffffff";
        let lock_real = presence_real.join(format!("{sid_real}.lock"));
        fs::write(&lock_real, b"").unwrap();
        write_fake_proc_entry(&proc_root, 5300, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5301, 5300, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(&proc_root, 5302, 5301, "agy", &["agy"], &[("5", &lock_real)]);
        let term_real = agy_terminal("t-agy-iso-real", 5300, 5301, "/tmp/agy-iso");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &tmp.path().join("empty-home"),
                AgentKind::Antigravity,
                &term_real,
                &proc_root
            ),
            Some(sid_real.into())
        );

        // Isolated account whose presence dir is a symlink back to the host presence dir.
        let host_home = tmp.path().join("host-home");
        let host_presence = host_home.join(".gemini/antigravity-cli/presence");
        fs::create_dir_all(&host_presence).unwrap();
        let sid_link = "44444444-dddd-4eee-8fff-aaaaaaaaaaaa";
        fs::write(host_presence.join(format!("{sid_link}.lock")), b"").unwrap();
        let acct_link = tmp.path().join("acct-link");
        let link_app = acct_link.join(".gemini/antigravity-cli");
        fs::create_dir_all(&link_app).unwrap();
        std::os::unix::fs::symlink(&host_presence, link_app.join("presence")).unwrap();
        let link_fd_target = link_app
            .join("presence")
            .join(format!("{sid_link}.lock"));
        write_fake_proc_entry(&proc_root, 5310, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5311, 5310, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(&proc_root, 5312, 5311, "agy", &["agy"], &[("5", &link_fd_target)]);
        let term_link = agy_terminal("t-agy-iso-link", 5310, 5311, "/tmp/agy-iso");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &host_home,
                AgentKind::Antigravity,
                &term_link,
                &proc_root
            ),
            Some(sid_link.into())
        );

        // Alias symlink whose raw name is not `presence`: only canonicalize can match it.
        let alias = tmp.path().join("presence-alias");
        std::os::unix::fs::symlink(&host_presence, &alias).unwrap();
        let alias_fd_target = alias.join(format!("{sid_link}.lock"));
        write_fake_proc_entry(&proc_root, 5320, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5321, 5320, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(&proc_root, 5322, 5321, "agy", &["agy"], &[("5", &alias_fd_target)]);
        let term_alias = agy_terminal("t-agy-iso-alias", 5320, 5321, "/tmp/agy-iso");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &tmp.path().join("empty-home"),
                AgentKind::Antigravity,
                &term_alias,
                &proc_root
            ),
            Some(sid_link.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn antigravity_presence_lookup_ignores_invalid_fd_targets_and_ambiguous_locks() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let app = home.join(".gemini/antigravity-cli");
        let presence = app.join("presence");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&presence).unwrap();

        let uuid_a = "55555555-eeee-4fff-8aaa-bbbbbbbbbbbb";
        let uuid_b = "66666666-ffff-4aaa-8bbb-cccccccccccc";
        let uuid_decoy = "77777777-aaaa-4bbb-8ccc-dddddddddddd";

        let wrong_parent = tmp.path().join("not-presence");
        fs::create_dir_all(&wrong_parent).unwrap();
        let not_presence_lock = wrong_parent.join(format!("{uuid_a}.lock"));
        fs::write(&not_presence_lock, b"").unwrap();
        let other_cli_presence = tmp.path().join("other-cli/presence");
        fs::create_dir_all(&other_cli_presence).unwrap();
        let other_cli_lock = other_cli_presence.join(format!("{uuid_b}.lock"));
        fs::write(&other_cli_lock, b"").unwrap();
        let bad_name = presence.join("abc.lock");
        fs::write(&bad_name, b"").unwrap();
        let tmp_suffix = presence.join(format!("{uuid_decoy}.lock.tmp"));
        fs::write(&tmp_suffix, b"").unwrap();

        write_fake_proc_entry(&proc_root, 5400, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5401, 5400, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(
            &proc_root,
            5402,
            5401,
            "agy",
            &["agy"],
            &[
                ("3", &not_presence_lock),
                ("4", &other_cli_lock),
                ("5", &bad_name),
                ("6", &tmp_suffix),
            ],
        );
        let term_invalid = agy_terminal("t-agy-invalid", 5400, 5401, "");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &term_invalid,
                &proc_root
            ),
            None
        );

        // Two distinct valid UUID locks in one process tree are ambiguous -> cwd fallback.
        let lock_a = presence.join(format!("{uuid_a}.lock"));
        let lock_b = presence.join(format!("{uuid_b}.lock"));
        fs::write(&lock_a, b"").unwrap();
        fs::write(&lock_b, b"").unwrap();

        let conv_dir = app.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();
        let sid_fallback = "88888888-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        fs::write(conv_dir.join(format!("{sid_fallback}.db")), b"agy").unwrap();
        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(&format!(
            r#"CREATE TABLE conversation_summaries (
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
              ('{sid_fallback}', 'Fallback', 'fb', '["file:///tmp/agy-ambiguous"]', '2026-12-01 00:00:00+00:00', 1, '', 0, '');"#
        ))
        .unwrap();
        drop(conn);

        write_fake_proc_entry(&proc_root, 5410, 1, "bash", &["bash"], &[]);
        write_fake_proc_entry(&proc_root, 5411, 5410, "bash", &["bash", "run-session.sh"], &[]);
        write_fake_proc_entry(
            &proc_root,
            5412,
            5411,
            "agy",
            &["agy"],
            &[("3", &lock_a), ("4", &lock_b)],
        );
        let term_ambiguous = agy_terminal("t-agy-ambiguous", 5410, 5411, "/tmp/agy-ambiguous");
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Antigravity,
                &term_ambiguous,
                &proc_root
            ),
            Some(sid_fallback.into()),
            "两个不同 UUID 锁必须视为歧义并回落 cwd，而不是任选一个"
        );
    }

    #[test]
    #[cfg(unix)]
    fn discover_antigravity_updated_at_uses_newer_of_db_mtime_and_index() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();
        let app = home.join(".gemini/antigravity-cli");
        let conv_dir = app.join("conversations");
        fs::create_dir_all(&conv_dir).unwrap();

        let sid_mtime = "99999999-cccc-4ddd-8eee-ffffffffffff";
        let sid_index = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let db_mtime_path = conv_dir.join(format!("{sid_mtime}.db"));
        let db_index_path = conv_dir.join(format!("{sid_index}.db"));
        fs::write(&db_mtime_path, b"agy").unwrap();
        fs::write(&db_index_path, b"agy").unwrap();

        let mtime_newer = UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        let mtime_older = UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        fs::File::options()
            .write(true)
            .open(&db_mtime_path)
            .unwrap()
            .set_modified(mtime_newer)
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&db_index_path)
            .unwrap()
            .set_modified(mtime_older)
            .unwrap();

        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(&format!(
            r#"CREATE TABLE conversation_summaries (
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
              ('{sid_mtime}', 'Db mtime wins', 'm', NULL, '2026-11-01 00:00:00+00:00', 1, '', 0, ''),
              ('{sid_index}', 'Index wins', 'i', NULL, '2027-02-01 00:00:00+00:00', 2, '', 0, '');"#
        ))
        .unwrap();
        drop(conn);

        let sessions = discover_antigravity_sessions(home, 20);
        let find = |sid: &str| sessions.iter().find(|s| s.session_id == sid).unwrap();
        assert_eq!(
            find(sid_mtime).updated_at,
            system_time_to_rfc3339(mtime_newer)
        );
        assert_eq!(
            find(sid_index).updated_at,
            DateTime::parse_from_rfc3339("2027-02-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
                .to_rfc3339()
        );
    }

    #[test]
    #[cfg(unix)]
    fn discover_sessions_with_accounts_attributes_zero_copy_engines_without_guessing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let work = tmp.path().join("work");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();

        // 1. Seed host-default sessions for Antigravity, Claude, Codex, Kimi (.kimi-code)
        let agy_host_app = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_host_app.join("conversations")).unwrap();
        fs::write(agy_host_app.join("conversations/agy-host-1.db"), b"agy").unwrap();

        let cl_host_proj = home.join(".claude/projects/-tmp-work");
        fs::create_dir_all(&cl_host_proj).unwrap();
        fs::write(
            cl_host_proj.join("cl-host-1.jsonl"),
            r#"{"sessionId":"cl-host-1","cwd":"/tmp/work","type":"user","message":{"content":"Host Claude"}}"#,
        )
        .unwrap();

        let cx_host_day = home.join(".codex/sessions/2026/12/03");
        fs::create_dir_all(&cx_host_day).unwrap();
        fs::write(
            cx_host_day.join("rollout-2026-12-03-cx-host-1.jsonl"),
            r#"{"timestamp":"2026-12-03T08:00:00Z","type":"session_meta","payload":{"id":"cx-host-1","cwd":"/tmp/work"}}"#,
        )
        .unwrap();

        let km_host_sess = home.join(".kimi-code/sessions/wd_h/km-host-1");
        fs::create_dir_all(&km_host_sess).unwrap();
        fs::write(
            km_host_sess.join("state.json"),
            r#"{"id":"km-host-1","cwd":"/tmp/work","title":"Host Kimi","updatedAt":1796000000000}"#,
        )
        .unwrap();

        // Seed Pi & Zcode historical sessions (non-zero-copy -> always None)
        let pi_sess_dir = home.join(".pi/agent/sessions/p1");
        fs::create_dir_all(&pi_sess_dir).unwrap();
        fs::write(
            pi_sess_dir.join("2026-12-03_pi-hist-1.jsonl"),
            r#"{"type":"session","id":"pi-hist-1","cwd":"/tmp/work"}"#,
        )
        .unwrap();
        let zc_db_dir = home.join(".zcode/cli/db");
        fs::create_dir_all(&zc_db_dir).unwrap();
        {
            let zconn = Connection::open(zc_db_dir.join("db.sqlite")).unwrap();
            zconn
                .execute_batch(
                    "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_updated INTEGER, time_deleted INTEGER, parent_id TEXT, task_type TEXT);
                     INSERT INTO session VALUES ('zc-hist-1', '/tmp/work', 'ZCode Hist', 1796000001000, NULL, NULL, 'interactive');",
                )
                .unwrap();
        }

        // 2. Seed isolated non-symlink accounts for all 4 zero-copy engines
        //    Antigravity isolated account inside home/.agent-panel/... (verifies nested HOME layout!)
        let agy_iso = home.join(".agent-panel/antigravity-accounts/account-agy1");
        let agy_iso_app = agy_iso.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_iso_app.join("conversations")).unwrap();
        fs::write(agy_iso_app.join("conversations/agy-iso-1.db"), b"iso").unwrap();
        // Also place a symlinked .db inside agy_iso pointing to host -> must be skipped!
        std::os::unix::fs::symlink(
            agy_host_app.join("conversations/agy-host-1.db"),
            agy_iso_app.join("conversations/agy-host-stolen.db"),
        )
        .unwrap();

        // Claude isolated account (CLAUDE_CONFIG_DIR -> projects/ directly under account_dir)
        let cl_iso = tmp.path().join("accounts/claude-iso-1");
        fs::create_dir_all(cl_iso.join("projects/-tmp-work")).unwrap();
        fs::write(
            cl_iso.join("projects/-tmp-work/cl-iso-1.jsonl"),
            r#"{"sessionId":"cl-iso-1","cwd":"/tmp/work","type":"user","message":{"content":"Iso Claude"}}"#,
        )
        .unwrap();
        fs::write(
            cl_iso.join("projects/-tmp-work/cl-iso-linked.jsonl"),
            r#"{"sessionId":"cl-iso-linked","cwd":"/tmp/work","type":"user","message":{"content":"Linked Iso Claude"}}"#,
        )
        .unwrap();
        // Host symlink targeting unambiguous isolated Claude session -> attributed to Claude Iso!
        std::os::unix::fs::symlink(
            cl_iso.join("projects/-tmp-work/cl-iso-linked.jsonl"),
            cl_host_proj.join("cl-iso-linked.jsonl"),
        )
        .unwrap();
        // Host symlink targeting external non-account file -> must NOT guess "宿主默认" (None!)
        let ext_cl = tmp.path().join("outside-cl.jsonl");
        fs::write(
            &ext_cl,
            r#"{"sessionId":"cl-ext-1","cwd":"/tmp/work","type":"user","message":{"content":"External"}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&ext_cl, cl_host_proj.join("cl-ext-1.jsonl")).unwrap();

        // Codex isolated account (CODEX_HOME -> sessions/ directly under account_dir)
        let cx_iso = tmp.path().join("accounts/codex-iso-1");
        fs::create_dir_all(cx_iso.join("sessions/2026/12/03")).unwrap();
        fs::write(
            cx_iso.join("sessions/2026/12/03/rollout-2026-12-03-cx-iso-1.jsonl"),
            r#"{"timestamp":"2026-12-03T09:00:00Z","type":"session_meta","payload":{"id":"cx-iso-1","cwd":"/tmp/work"}}"#,
        )
        .unwrap();

        // Kimi isolated account (KIMI_CODE_HOME -> sessions/ directly under account_dir)
        let km_iso = tmp.path().join("accounts/kimi-iso-1");
        fs::create_dir_all(km_iso.join("sessions/wd_iso/km-iso-1")).unwrap();
        fs::write(
            km_iso.join("sessions/wd_iso/km-iso-1/state.json"),
            r#"{"id":"km-iso-1","cwd":"/tmp/work","title":"Iso Kimi","updatedAt":1796000002000}"#,
        )
        .unwrap();

        // 3. Seed secondary accounts whose shared session stores are SYMLINKS pointing to host!
        //    They MUST NOT steal host sessions.
        let agy_sec = tmp.path().join("accounts/agy-symlink-sec");
        fs::create_dir_all(agy_sec.join(".gemini/antigravity-cli")).unwrap();
        std::os::unix::fs::symlink(
            agy_host_app.join("conversations"),
            agy_sec.join(".gemini/antigravity-cli/conversations"),
        )
        .unwrap();

        let cl_sec = tmp.path().join("accounts/claude-symlink-sec");
        fs::create_dir_all(&cl_sec).unwrap();
        std::os::unix::fs::symlink(home.join(".claude/projects"), cl_sec.join("projects")).unwrap();

        let cx_sec = tmp.path().join("accounts/codex-symlink-sec");
        fs::create_dir_all(&cx_sec).unwrap();
        std::os::unix::fs::symlink(home.join(".codex/sessions"), cx_sec.join("sessions")).unwrap();

        let km_sec = tmp.path().join("accounts/kimi-symlink-sec");
        fs::create_dir_all(&km_sec).unwrap();
        std::os::unix::fs::symlink(home.join(".kimi-code/sessions"), km_sec.join("sessions")).unwrap();
        fs::write(
            home.join(".kimi-code/session_index.jsonl"),
            format!(
                "{{\"sessionId\":\"km-host-1\",\"sessionDir\":\"{}\",\"workDir\":\"/tmp/work\"}}\n",
                km_host_sess.display()
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            home.join(".kimi-code/session_index.jsonl"),
            km_sec.join("session_index.jsonl"),
        )
        .unwrap();

        // 4. Seed ambiguous directory claimed by 2 profiles with different names
        let cl_ambig = tmp.path().join("accounts/claude-ambig");
        fs::create_dir_all(cl_ambig.join("projects/-tmp-a")).unwrap();
        fs::write(
            cl_ambig.join("projects/-tmp-a/cl-ambig-1.jsonl"),
            r#"{"sessionId":"cl-ambig-1","cwd":"/tmp/work","type":"user","message":{"content":"Ambiguous"}}"#,
        )
        .unwrap();

        // Case A: Full accounts including host-default -> host = "宿主默认", isolated = profile, symlinks don't steal, ambig/Pi/Zcode/ext-symlink = None
        let roots_with_host = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: home.clone(),
                is_host_default: true,
                profile_name: "Agy Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: home.join(".claude"),
                is_host_default: true,
                profile_name: "Claude Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: home.join(".codex"),
                is_host_default: true,
                profile_name: "Codex Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: home.join(".kimi-code"),
                is_host_default: true,
                profile_name: "Kimi Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy_iso.clone(),
                is_host_default: false,
                profile_name: "Agy Iso".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_iso.clone(),
                is_host_default: false,
                profile_name: "Claude Iso".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: cx_iso.clone(),
                is_host_default: false,
                profile_name: "Codex Iso".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: km_iso.clone(),
                is_host_default: false,
                profile_name: "Kimi Iso".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy_sec.clone(),
                is_host_default: false,
                profile_name: "Agy Symlink Sec".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_sec.clone(),
                is_host_default: false,
                profile_name: "Claude Symlink Sec".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: cx_sec.clone(),
                is_host_default: false,
                profile_name: "Codex Symlink Sec".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: km_sec.clone(),
                is_host_default: false,
                profile_name: "Kimi Symlink Sec".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_ambig.clone(),
                is_host_default: false,
                profile_name: "Ambig A".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_ambig.clone(),
                is_host_default: false,
                profile_name: "Ambig B".into(),
                profile_id: None,
            },
            // Non-zero-copy agents must be ignored even if passed in account_roots
            ZeroCopyAccountRoot {
                agent: AgentKind::Pi,
                account_dir: home.join(".pi"),
                is_host_default: true,
                profile_name: "Pi Bogus".into(),
                profile_id: None,
            },
        ];

        let discovered = discover_sessions_with_accounts(&home, &roots_with_host, None, 50);
        let profile_of = |agent: AgentKind, sid: &str| -> Option<String> {
            discovered
                .iter()
                .find(|s| s.agent == agent && s.session_id == sid)
                .unwrap_or_else(|| panic!("missing session {agent:?}:{sid}"))
                .profile_name
                .clone()
        };

        assert_eq!(profile_of(AgentKind::Antigravity, "agy-host-1").as_deref(), Some("宿主默认"));
        assert_eq!(profile_of(AgentKind::Claude, "cl-host-1").as_deref(), Some("宿主默认"));
        assert_eq!(profile_of(AgentKind::Codex, "cx-host-1").as_deref(), Some("宿主默认"));
        assert_eq!(profile_of(AgentKind::Kimi, "km-host-1").as_deref(), Some("宿主默认"));

        assert_eq!(profile_of(AgentKind::Antigravity, "agy-iso-1").as_deref(), Some("Agy Iso"));
        assert_eq!(profile_of(AgentKind::Claude, "cl-iso-1").as_deref(), Some("Claude Iso"));
        assert_eq!(profile_of(AgentKind::Claude, "cl-iso-linked").as_deref(), Some("Claude Iso"));
        assert_eq!(profile_of(AgentKind::Codex, "cx-iso-1").as_deref(), Some("Codex Iso"));
        assert_eq!(profile_of(AgentKind::Kimi, "km-iso-1").as_deref(), Some("Kimi Iso"));

        assert_eq!(profile_of(AgentKind::Claude, "cl-ext-1"), None);
        assert_eq!(profile_of(AgentKind::Claude, "cl-ambig-1"), None);
        assert_eq!(profile_of(AgentKind::Pi, "pi-hist-1"), None);
        assert_eq!(profile_of(AgentKind::Zcode, "zc-hist-1"), None);
        // Symlink inside isolated agy_iso pointing to host must NOT create stolen duplicate or override
        assert!(!discovered
            .iter()
            .any(|s| s.session_id == "agy-host-stolen"));

        // Case B: No host-default accounts (only symlinked secondaries + isolated) -> host sessions MUST remain None (never stolen, never guessed!)
        let roots_without_host: Vec<ZeroCopyAccountRoot> = roots_with_host
            .into_iter()
            .filter(|r| !r.is_host_default)
            .collect();
        let discovered_no_host = discover_sessions_with_accounts(&home, &roots_without_host, None, 50);
        let no_host_profile_of = |agent: AgentKind, sid: &str| -> Option<String> {
            discovered_no_host
                .iter()
                .find(|s| s.agent == agent && s.session_id == sid)
                .unwrap_or_else(|| panic!("missing session {agent:?}:{sid}"))
                .profile_name
                .clone()
        };
        assert_eq!(no_host_profile_of(AgentKind::Antigravity, "agy-host-1"), None);
        assert_eq!(no_host_profile_of(AgentKind::Claude, "cl-host-1"), None);
        assert_eq!(no_host_profile_of(AgentKind::Codex, "cx-host-1"), None);
        assert_eq!(no_host_profile_of(AgentKind::Kimi, "km-host-1"), None);
        // Isolated sessions still resolve accurately
        assert_eq!(no_host_profile_of(AgentKind::Antigravity, "agy-iso-1").as_deref(), Some("Agy Iso"));
        assert_eq!(no_host_profile_of(AgentKind::Claude, "cl-iso-1").as_deref(), Some("Claude Iso"));
        assert_eq!(no_host_profile_of(AgentKind::Codex, "cx-iso-1").as_deref(), Some("Codex Iso"));
        assert_eq!(no_host_profile_of(AgentKind::Kimi, "km-iso-1").as_deref(), Some("Kimi Iso"));

        // Case C: Empty account_roots (missing DB profile) -> all host sessions return None
        let discovered_empty = discover_sessions(&home, None, 50);
        for s in &discovered_empty {
            assert_eq!(s.profile_name, None, "discover_sessions must never guess: {s:?}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn discover_sessions_with_accounts_fills_profile_id_only_for_secondary_roots() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let cl_host_proj = home.join(".claude/projects/-tmp-work");
        fs::create_dir_all(&cl_host_proj).unwrap();
        fs::write(
            cl_host_proj.join("cl-host-pid.jsonl"),
            r#"{"sessionId":"cl-host-pid","cwd":"/tmp/work","type":"user","message":{"content":"Host"}}"#,
        )
        .unwrap();
        let cl_iso = tmp.path().join("accounts/claude-iso-pid");
        fs::create_dir_all(cl_iso.join("projects/-tmp-work")).unwrap();
        fs::write(
            cl_iso.join("projects/-tmp-work/cl-iso-pid.jsonl"),
            r#"{"sessionId":"cl-iso-pid","cwd":"/tmp/work","type":"user","message":{"content":"Iso"}}"#,
        )
        .unwrap();

        let roots = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: home.join(".claude"),
                is_host_default: true,
                profile_name: "Claude Host Card".into(),
                profile_id: Some("pid-host".into()),
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_iso.clone(),
                is_host_default: false,
                profile_name: "Claude Iso Card".into(),
                profile_id: Some("pid-iso".into()),
            },
        ];
        let sessions = discover_sessions_with_accounts(&home, &roots, Some(AgentKind::Claude), 20);
        let host = sessions
            .iter()
            .find(|s| s.session_id == "cl-host-pid")
            .expect("host session discovered");
        assert_eq!(host.profile_name.as_deref(), Some("宿主默认"));
        assert_eq!(
            host.profile_id, None,
            "host discovery path carries no profile_id"
        );
        let iso = sessions
            .iter()
            .find(|s| s.session_id == "cl-iso-pid")
            .expect("secondary session discovered");
        assert_eq!(iso.profile_name.as_deref(), Some("Claude Iso Card"));
        assert_eq!(iso.profile_id.as_deref(), Some("pid-iso"));

        // A second root claiming the same dir with a different id makes the
        // attribution ambiguous: both name and id must drop to None.
        let mut ambig_roots = roots.clone();
        ambig_roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: cl_iso.clone(),
            is_host_default: false,
            profile_name: "Claude Other Card".into(),
            profile_id: Some("pid-other".into()),
        });
        let sessions =
            discover_sessions_with_accounts(&home, &ambig_roots, Some(AgentKind::Claude), 20);
        let iso = sessions
            .iter()
            .find(|s| s.session_id == "cl-iso-pid")
            .expect("secondary session discovered");
        assert_eq!(iso.profile_name, None);
        assert_eq!(iso.profile_id, None);
    }

    #[test]
    fn discover_sessions_with_accounts_handles_kimi_dot_kimi_fallback_and_agy_symlink_summaries() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();

        // Kimi fallback ~/.kimi (no ~/.kimi-code on disk)
        let km_fb_sess = home.join(".kimi/sessions/wd_fb/km-fb-1");
        fs::create_dir_all(&km_fb_sess).unwrap();
        fs::write(
            km_fb_sess.join("state.json"),
            r#"{"id":"km-fb-1","cwd":"/tmp/fb","title":"Kimi Fallback","updatedAt":1796000010000}"#,
        )
        .unwrap();

        // Isolated Kimi whose session_index.jsonl points outside its own dir -> must ignore external entry!
        let km_iso = tmp.path().join("kimi-iso");
        fs::create_dir_all(&km_iso).unwrap();
        fs::write(
            km_iso.join("session_index.jsonl"),
            format!(
                "{{\"sessionId\":\"km-fb-1\",\"sessionDir\":\"{}\",\"workDir\":\"/tmp/fb\"}}\n",
                km_fb_sess.display()
            ),
        )
        .unwrap();

        // Host-default Kimi pointing to .kimi-code (standard resolve_account_dir output)
        let roots_primary_ptr = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: home.join(".kimi-code"),
                is_host_default: true,
                profile_name: "Kimi Host".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: km_iso.clone(),
                is_host_default: false,
                profile_name: "Kimi Iso".into(),
                profile_id: None,
            },
        ];
        let res1 = discover_sessions_with_accounts(&home, &roots_primary_ptr, Some(AgentKind::Kimi), 20);
        assert_eq!(res1.len(), 1);
        assert_eq!(res1[0].session_id, "km-fb-1");
        assert_eq!(res1[0].profile_name.as_deref(), Some("宿主默认"));

        // Host-default Kimi pointing directly to .kimi
        let roots_fb_ptr = vec![ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: home.join(".kimi"),
            is_host_default: true,
            profile_name: "Kimi Host".into(),
            profile_id: None,
        }];
        let res2 = discover_sessions_with_accounts(&home, &roots_fb_ptr, Some(AgentKind::Kimi), 20);
        assert_eq!(res2.len(), 1);
        assert_eq!(res2[0].profile_name.as_deref(), Some("宿主默认"));

        // No host-default Kimi -> None
        let res3 = discover_sessions_with_accounts(&home, &[], Some(AgentKind::Kimi), 20);
        assert_eq!(res3.len(), 1);
        assert_eq!(res3[0].profile_name, None);

        // Antigravity isolated account where conversations is real dir BUT conversation_summaries.db IS symlink -> skip!
        let agy_host_app = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_host_app.join("conversations")).unwrap();
        fs::write(agy_host_app.join("conversations/agy-h.db"), b"h").unwrap();
        let conn = Connection::open(agy_host_app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, workspace_uris TEXT, last_modified_time TEXT, step_count INTEGER, parent_conversation_id TEXT);
             INSERT INTO conversation_summaries VALUES ('agy-h', 'Host Agy', '', '[]', '2026-12-03 10:00:00+00:00', 3, '');",
        )
        .unwrap();
        drop(conn);

        let agy_bad_iso = tmp.path().join("agy-bad-iso");
        let agy_bad_app = agy_bad_iso.join(".gemini/antigravity-cli");
        fs::create_dir_all(agy_bad_app.join("conversations")).unwrap();
        fs::write(agy_bad_app.join("conversations/agy-h.db"), b"h").unwrap();
        std::os::unix::fs::symlink(
            agy_host_app.join("conversation_summaries.db"),
            agy_bad_app.join("conversation_summaries.db"),
        )
        .unwrap();

        let agy_res = discover_sessions_with_accounts(
            &home,
            &[ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy_bad_iso,
                is_host_default: false,
                profile_name: "Bad Agy Iso".into(),
                profile_id: None,
            }],
            Some(AgentKind::Antigravity),
            20,
        );
        assert_eq!(agy_res.len(), 1);
        assert_eq!(agy_res[0].profile_name, None);
    }

    #[test]
    fn merge_agent_sessions_keeps_conflicted_none_across_three_or_more_same_timestamp_records() {
        let make = |sid: &str, ts: &str, profile: Option<&str>| DiscoveredSession {
            agent: AgentKind::Codex,
            session_id: sid.to_string(),
            title: "same".to_string(),
            cwd: "/tmp/work".to_string(),
            updated_at: ts.to_string(),
            step_count: None,
            running_instance_name: None,
            running_instance_address: None,
            project_active: false,
            lifecycle: None,
            profile_name: profile.map(str::to_string),
            profile_id: None,
        };
        let ts = "2026-12-03T10:00:00Z";
        let ts_old = "2026-12-03T09:00:00Z";

        // 2 conflicting records -> None
        let two = merge_agent_sessions(
            vec![
                make("s-2", ts, Some("Iso A")),
                make("s-2", ts, Some("Iso B")),
            ],
            20,
        );
        assert_eq!(two.len(), 1);
        assert_eq!(two[0].profile_name, None);

        // 3 conflicting records (R1 F4 reproduction) -> MUST remain None
        let three = merge_agent_sessions(
            vec![
                make("s-3", ts, Some("Iso A")),
                make("s-3", ts, Some("Iso B")),
                make("s-3", ts, Some("Iso C")),
            ],
            20,
        );
        assert_eq!(three.len(), 1);
        assert_eq!(
            three[0].profile_name, None,
            "3rd same-timestamp record must not overwrite conflict"
        );

        // 4 conflicting records -> MUST remain None
        let four = merge_agent_sessions(
            vec![
                make("s-4", ts, Some("Iso A")),
                make("s-4", ts, Some("Iso B")),
                make("s-4", ts, Some("Iso C")),
                make("s-4", ts, Some("Iso D")),
            ],
            20,
        );
        assert_eq!(four[0].profile_name, None);

        // Unknown(None) + A + B + C -> MUST become Single(A) then Conflicted(None) and stay None
        let none_then_abc = merge_agent_sessions(
            vec![
                make("s-nabc", ts, None),
                make("s-nabc", ts, Some("Iso A")),
                make("s-nabc", ts, Some("Iso B")),
                make("s-nabc", ts, Some("Iso C")),
            ],
            20,
        );
        assert_eq!(none_then_abc[0].profile_name, None);

        // A + B + None + A (re-observing A or None after conflict) -> MUST stay None
        let repeat_a = merge_agent_sessions(
            vec![
                make("s-aba", ts, Some("Iso A")),
                make("s-aba", ts, Some("Iso B")),
                make("s-aba", ts, None),
                make("s-aba", ts, Some("Iso A")),
            ],
            20,
        );
        assert_eq!(repeat_a[0].profile_name, None);

        // Conflict at newer timestamp + older record -> stays None
        let conflict_then_older = merge_agent_sessions(
            vec![
                make("s-old", ts, Some("Iso A")),
                make("s-old", ts, Some("Iso B")),
                make("s-old", ts_old, Some("Iso C")),
            ],
            20,
        );
        assert_eq!(conflict_then_older[0].profile_name, None);

        // Unknown + A + A -> consistent Single(A)
        let same_profile = merge_agent_sessions(
            vec![
                make("s-same", ts, None),
                make("s-same", ts, Some("Iso A")),
                make("s-same", ts, Some("Iso A")),
            ],
            20,
        );
        assert_eq!(same_profile[0].profile_name.as_deref(), Some("Iso A"));
    }

    #[test]
    fn discover_sessions_with_accounts_keeps_conflict_none_for_three_or_more_records_across_all_zero_copy_engines() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let fixed_time = UNIX_EPOCH + std::time::Duration::from_secs(1_796_200_000);

        let write_with_mtime = |path: &Path, content: &[u8]| {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            let f = fs::File::create(path).unwrap();
            use std::io::Write;
            let mut f = f;
            f.write_all(content).unwrap();
            f.sync_all().unwrap();
            f.set_modified(fixed_time).unwrap();
        };

        let mut roots = Vec::new();
        for (idx, label) in ["Iso 1", "Iso 2", "Iso 3", "Iso 4"].iter().enumerate() {
            // Codex
            let cx_dir = tmp.path().join(format!("cx-{idx}"));
            write_with_mtime(
                &cx_dir.join("sessions/2026/12/03/rollout-2026-12-03-cx-dup-001.jsonl"),
                br#"{"timestamp":"2026-12-03T10:00:00Z","type":"session_meta","payload":{"id":"cx-dup-001","cwd":"/tmp/w"}}"#,
            );
            roots.push(ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: cx_dir,
                is_host_default: false,
                profile_name: (*label).to_string(),
                profile_id: None,
            });

            // Claude
            let cl_dir = tmp.path().join(format!("cl-{idx}"));
            write_with_mtime(
                &cl_dir.join("projects/-tmp-w/cl-dup-001.jsonl"),
                br#"{"sessionId":"cl-dup-001","cwd":"/tmp/w","type":"user","message":{"content":"Dup"}}"#,
            );
            roots.push(ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: cl_dir,
                is_host_default: false,
                profile_name: (*label).to_string(),
                profile_id: None,
            });

            // Antigravity (fallback db with identical mtime)
            let agy_dir = tmp.path().join(format!("agy-{idx}"));
            write_with_mtime(
                &agy_dir.join(".gemini/antigravity-cli/conversations/agy-dup-001.db"),
                b"agy",
            );
            roots.push(ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy_dir,
                is_host_default: false,
                profile_name: (*label).to_string(),
                profile_id: None,
            });

            // Kimi (same updatedAt)
            let km_dir = tmp.path().join(format!("km-{idx}"));
            write_with_mtime(
                &km_dir.join("sessions/wd_dup/km-dup-001/state.json"),
                br#"{"id":"km-dup-001","cwd":"/tmp/w","title":"Dup Kimi","updatedAt":1796200000000}"#,
            );
            roots.push(ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: km_dir,
                is_host_default: false,
                profile_name: (*label).to_string(),
                profile_id: None,
            });
        }

        // Also place two conflicting symlinks inside host ~/.kimi-code/sessions to verify intra-root merge
        let km_host_wd_a = home.join(".kimi-code/sessions/wd_a");
        let km_host_wd_b = home.join(".kimi-code/sessions/wd_b");
        fs::create_dir_all(&km_host_wd_a).unwrap();
        fs::create_dir_all(&km_host_wd_b).unwrap();
        let km_iso_a = tmp.path().join("km-host-sym-a");
        let km_iso_b = tmp.path().join("km-host-sym-b");
        write_with_mtime(
            &km_iso_a.join("sessions/wd_a/km-sym-dup/state.json"),
            br#"{"id":"km-sym-dup","cwd":"/tmp/w","title":"Sym A","updatedAt":1796200000000}"#,
        );
        write_with_mtime(
            &km_iso_b.join("sessions/wd_b/km-sym-dup/state.json"),
            br#"{"id":"km-sym-dup","cwd":"/tmp/w","title":"Sym B","updatedAt":1796200000000}"#,
        );
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                km_iso_a.join("sessions/wd_a/km-sym-dup"),
                km_host_wd_a.join("km-sym-dup"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                km_iso_b.join("sessions/wd_b/km-sym-dup"),
                km_host_wd_b.join("km-sym-dup"),
            )
            .unwrap();
        }
        // Only register km_iso_a & km_iso_b? Wait: what if we test 3 roots at once and also check 2/3/4 slices:
        for count in [1usize, 2, 3, 4] {
            let slice: Vec<ZeroCopyAccountRoot> = roots
                .iter()
                .filter(|r| r.profile_name.ends_with(&count.to_string()) || r.profile_name < format!("Iso {count}"))
                .cloned()
                .collect();
            let res = discover_sessions_with_accounts(&home, &slice, None, 50);
            for (agent, sid) in [
                (AgentKind::Codex, "cx-dup-001"),
                (AgentKind::Claude, "cl-dup-001"),
                (AgentKind::Antigravity, "agy-dup-001"),
                (AgentKind::Kimi, "km-dup-001"),
            ] {
                let s = res
                    .iter()
                    .find(|x| x.agent == agent && x.session_id == sid)
                    .unwrap_or_else(|| panic!("missing {agent:?}:{sid} for count={count}"));
                if count == 1 {
                    assert_eq!(s.profile_name.as_deref(), Some("Iso 1"), "{agent:?} count=1");
                } else {
                    assert_eq!(s.profile_name, None, "{agent:?} count={count} must remain None");
                }
            }
        }

        // Verify intra-root Kimi conflict via two symlinks + one isolated root doesn't get overwritten
        let mut sym_roots = roots.clone();
        sym_roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_iso_a,
            is_host_default: false,
            profile_name: "Sym A".into(),
            profile_id: None,
        });
        sym_roots.push(ZeroCopyAccountRoot {
            agent: AgentKind::Kimi,
            account_dir: km_iso_b,
            is_host_default: false,
            profile_name: "Sym B".into(),
            profile_id: None,
        });
        let sym_res = discover_sessions_with_accounts(&home, &sym_roots, Some(AgentKind::Kimi), 50);
        #[cfg(unix)]
        {
            let km_sym = sym_res
                .iter()
                .find(|s| s.session_id == "km-sym-dup")
                .expect("km-sym-dup should exist");
            assert_eq!(km_sym.profile_name, None);
        }
    }

    #[test]
    fn codex_pane_env_from_config_reads_engines_json_and_tracks_overrides() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let home = tmp.path().join("home");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data_dir.clone()),
            Some(home),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();

        assert_eq!(
            codex_pane_env_from_config(&cfg, AgentKind::Codex),
            vec![(
                PANE_FULL_ACCESS_FLAGS_ENV.to_string(),
                "--dangerously-bypass-approvals-and-sandbox".to_string()
            )]
        );
        assert!(codex_pane_env_from_config(&cfg, AgentKind::Claude).is_empty());

        let custom = json!({
            "schemaVersion": 1,
            "engines": {
                "codex": {
                    "kind": "herdrNative",
                    "paneLauncher": "codex-pane-launch.sh",
                    "binary": "codex",
                    "fullAccessFlags": ["--alt-fa-1", "--alt-fa-2"]
                }
            }
        });
        fs::write(
            data_dir.join("engines.json"),
            serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        assert_eq!(
            codex_pane_env_from_config(&cfg, AgentKind::Codex),
            vec![(
                PANE_FULL_ACCESS_FLAGS_ENV.to_string(),
                "--alt-fa-1 --alt-fa-2".to_string()
            )]
        );
    }

    #[cfg(unix)]
    fn set_file_mtime(path: &Path, secs: u64) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .unwrap();
    }

    #[cfg(unix)]
    fn write_fake_proc_entry_with_env(
        proc_root: &Path,
        pid: u32,
        ppid: u32,
        comm: &str,
        argv: &[&str],
        env: &[(&str, &Path)],
        fds: &[(&str, &Path)],
    ) {
        let pdir = proc_root.join(pid.to_string());
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("stat"),
            format!(
                "{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n"
            ),
        )
        .unwrap();
        let mut cmd = argv.join("\0");
        cmd.push('\0');
        fs::write(pdir.join("cmdline"), cmd).unwrap();
        if !env.is_empty() {
            let mut buf = env
                .iter()
                .map(|(k, v)| format!("{k}={}", v.display()))
                .collect::<Vec<_>>()
                .join("\0");
            buf.push('\0');
            fs::write(pdir.join("environ"), buf).unwrap();
        }
        if !fds.is_empty() {
            let fd_dir = pdir.join("fd");
            fs::create_dir_all(&fd_dir).unwrap();
            for (n, target) in fds {
                std::os::unix::fs::symlink(target, fd_dir.join(n)).unwrap();
            }
        }
    }

    #[cfg(unix)]
    fn fake_terminal_with_labels(
        address: &str,
        cwd: &str,
        pid: Option<u32>,
        fg_pid: Option<u32>,
        labels: &[(&str, &str)],
    ) -> HerdrTerminal {
        HerdrTerminal {
            address: address.into(),
            name: None,
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            argv: vec!["bash".into()],
            agent: None,
            cwd: cwd.into(),
            state: "live".into(),
            status: None,
            turn: None,
            created_ms: None,
            pid,
            foreground: fg_pid.map(|p| json!({"pid": p, "argv": ["bash", "run-session.sh"]})),
        }
    }

    #[test]
    #[cfg(unix)]
    fn antigravity_history_attributes_shared_symlink_sessions_from_account_logs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_app = home.join(".gemini/antigravity-cli");
        let host_conv = host_app.join("conversations");
        let host_log = host_app.join("log");
        fs::create_dir_all(&host_conv).unwrap();
        fs::create_dir_all(&host_log).unwrap();

        let s1 = "11111111-1111-4111-8111-111111111111";
        let s2 = "22222222-2222-4222-8222-222222222222";
        let s3 = "33333333-3333-4333-8333-333333333333";
        let s4 = "44444444-4444-4444-8444-444444444444";
        let unknown = "99999999-9999-4999-8999-999999999999";
        for sid in [s1, s2, s3, s4] {
            fs::write(host_conv.join(format!("{sid}.db")), b"agy").unwrap();
        }

        let make_account = |name: &str| {
            let account = tmp.path().join("accounts").join(name);
            let app = account.join(".gemini/antigravity-cli");
            fs::create_dir_all(&app).unwrap();
            std::os::unix::fs::symlink(&host_conv, app.join("conversations")).unwrap();
            let log = app.join("log");
            fs::create_dir_all(&log).unwrap();
            (account, log)
        };
        let (agy1, agy1_log) = make_account("account-agy1");
        let (agy2, agy2_log) = make_account("account-agy2");

        let write_log = |dir: &Path, name: &str, content: &str, secs: u64| {
            let path = dir.join(name);
            fs::write(&path, content).unwrap();
            set_file_mtime(&path, secs);
        };
        write_log(
            &agy1_log,
            "cli-20261201_100000.log",
            &format!("INFO Streaming conversation {s1}\n"),
            1_795_000_000,
        );
        write_log(
            &agy1_log,
            "cli-20261201_110000.log",
            &format!("INFO Starting conversation update stream for {s3}\n"),
            1_791_000_000,
        );
        // Decoy: a UUID that is not one of the discovered sessions must be ignored.
        write_log(
            &agy1_log,
            "cli-20261206_000000.log",
            &format!("INFO Streaming conversation {unknown}\n"),
            1_800_000_000,
        );
        write_log(
            &host_log,
            "cli-20261201_090000.log",
            &format!("INFO Streaming conversation {s2}\n"),
            1_790_000_000,
        );
        write_log(
            &host_log,
            "cli-20261204_090000.log",
            &format!("INFO GetConversationDetail: found conversation {s3}\n"),
            1_797_000_000,
        );
        write_log(
            &agy2_log,
            "cli-20261203_120000.log",
            &format!("INFO Resuming conversation {s2}\n"),
            1_796_000_000,
        );

        // Account whose `log/` is a symlink to a shared (newer) log: must NEVER be scanned.
        let shared_log = tmp.path().join("shared-agy-log");
        fs::create_dir_all(&shared_log).unwrap();
        write_log(
            &shared_log,
            "cli-20261205_000000.log",
            &format!("INFO Streaming conversation {s1}\n"),
            1_799_000_000,
        );
        let symlink_account = tmp.path().join("accounts/account-agy-symlink-log");
        let symlink_app = symlink_account.join(".gemini/antigravity-cli");
        fs::create_dir_all(&symlink_app).unwrap();
        std::os::unix::fs::symlink(&host_conv, symlink_app.join("conversations")).unwrap();
        std::os::unix::fs::symlink(&shared_log, symlink_app.join("log")).unwrap();

        let roots = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: home.clone(),
                is_host_default: true,
                profile_name: "Agy Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy1.clone(),
                is_host_default: false,
                profile_name: "Agy Account 1".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy2.clone(),
                is_host_default: false,
                profile_name: "Agy Account 2".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: symlink_account,
                is_host_default: false,
                profile_name: "Agy Symlink Log".into(),
                profile_id: None,
            },
        ];

        let discovered =
            discover_sessions_with_accounts(&home, &roots, Some(AgentKind::Antigravity), 20);
        let profile_of = |sid: &str| -> Option<String> {
            discovered
                .iter()
                .find(|s| s.session_id == sid)
                .unwrap_or_else(|| panic!("missing agy session {sid}"))
                .profile_name
                .clone()
        };
        assert_eq!(profile_of(s1).as_deref(), Some("Agy Account 1"));
        assert_eq!(
            profile_of(s2).as_deref(),
            Some("Agy Account 2"),
            "cross-account resume must show the LAST account that used the session"
        );
        assert_eq!(
            profile_of(s3).as_deref(),
            Some("宿主默认"),
            "last host usage must win over an older isolated-account usage"
        );
        assert_eq!(
            profile_of(s4).as_deref(),
            Some("宿主默认"),
            "sessions without any log evidence keep the resolve_host_profile result"
        );
        assert!(
            !discovered.iter().any(|s| {
                s.session_id == s1 && s.profile_name.as_deref() == Some("Agy Symlink Log")
            }),
            "a symlinked log/ dir must never steal attribution"
        );
    }

    #[test]
    #[cfg(unix)]
    fn resolve_running_profile_from_proc_covers_all_zero_copy_agents() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        fs::create_dir_all(&proc_root).unwrap();
        for dir in [
            home.clone(),
            home.join(".claude"),
            home.join(".codex"),
            home.join(".kimi-code"),
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        let agy1 = tmp.path().join("accounts/agy1");
        let agy2 = tmp.path().join("accounts/agy2");
        let claude1 = tmp.path().join("accounts/claude1");
        let codex1 = tmp.path().join("accounts/codex1");
        let kimi1 = tmp.path().join("accounts/kimi1");
        let kimi2 = tmp.path().join("accounts/kimi2");
        for dir in [&agy1, &agy2, &claude1, &codex1, &kimi1, &kimi2] {
            fs::create_dir_all(dir).unwrap();
        }

        let roots = vec![
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: home.clone(),
                is_host_default: true,
                profile_name: "Agy Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy1.clone(),
                is_host_default: false,
                profile_name: "Agy Account 1".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Antigravity,
                account_dir: agy2.clone(),
                is_host_default: false,
                profile_name: "Agy Account 2".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: home.join(".claude"),
                is_host_default: true,
                profile_name: "Claude Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Claude,
                account_dir: claude1.clone(),
                is_host_default: false,
                profile_name: "Claude Account 1".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: home.join(".codex"),
                is_host_default: true,
                profile_name: "Codex Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Codex,
                account_dir: codex1.clone(),
                is_host_default: false,
                profile_name: "Codex Account 1".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: home.join(".kimi-code"),
                is_host_default: true,
                profile_name: "Kimi Host Card".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: kimi1.clone(),
                is_host_default: false,
                profile_name: "Kimi Account 1".into(),
                profile_id: None,
            },
            ZeroCopyAccountRoot {
                agent: AgentKind::Kimi,
                account_dir: kimi2.clone(),
                is_host_default: false,
                profile_name: "Kimi Account 2".into(),
                profile_id: None,
            },
        ];

        let resolve = |term: &HerdrTerminal, agent: AgentKind| {
            resolve_running_profile_from_proc(&proc_root, &home, agent, term, &roots)
        };

        // Antigravity: isolated HOME and host HOME.
        write_fake_proc_entry_with_env(&proc_root, 6000, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6001,
            6000,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6002,
            6001,
            "agy",
            &["agy"],
            &[("HOME", &agy1)],
            &[],
        );
        let agy_iso = fake_terminal_with_labels("t-agy-iso", "/tmp/shared", Some(6000), Some(6001), &[]);
        assert_eq!(
            resolve(&agy_iso, AgentKind::Antigravity).as_deref(),
            Some("Agy Account 1")
        );

        write_fake_proc_entry_with_env(&proc_root, 6010, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6011,
            6010,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6012,
            6011,
            "agy",
            &["agy"],
            &[("HOME", &home)],
            &[],
        );
        let agy_host = fake_terminal_with_labels("t-agy-host", "/tmp/shared", Some(6010), Some(6011), &[]);
        assert_eq!(
            resolve(&agy_host, AgentKind::Antigravity).as_deref(),
            Some("宿主默认")
        );

        // Antigravity label fallbacks when environ is unreadable.
        write_fake_proc_entry_with_env(&proc_root, 6020, 1, "bash", &["bash"], &[], &[]);
        let agy_label_home = fake_terminal_with_labels(
            "t-agy-label-home",
            "/tmp/shared",
            Some(6020),
            None,
            &[("agent_panel.account_home", agy1.to_str().unwrap())],
        );
        assert_eq!(
            resolve(&agy_label_home, AgentKind::Antigravity).as_deref(),
            Some("Agy Account 1")
        );
        let agy_label_agy = fake_terminal_with_labels(
            "t-agy-label-agy",
            "/tmp/shared",
            None,
            None,
            &[("codinghub.agy_home", agy2.to_str().unwrap())],
        );
        assert_eq!(
            resolve(&agy_label_agy, AgentKind::Antigravity).as_deref(),
            Some("Agy Account 2")
        );

        // Antigravity: two accounts in one process tree -> conflict, never guess.
        write_fake_proc_entry_with_env(&proc_root, 6030, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6031,
            6030,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6032,
            6031,
            "agy",
            &["agy"],
            &[("HOME", &agy1)],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6033,
            6031,
            "agy",
            &["agy"],
            &[("HOME", &agy2)],
            &[],
        );
        let agy_conflict = fake_terminal_with_labels("t-agy-conflict", "/tmp/shared", Some(6030), Some(6031), &[]);
        assert_eq!(resolve(&agy_conflict, AgentKind::Antigravity), None);

        // Claude: CLAUDE_CONFIG_DIR and host HOME.
        write_fake_proc_entry_with_env(&proc_root, 6100, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6101,
            6100,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6102,
            6101,
            "claude",
            &["claude"],
            &[("CLAUDE_CONFIG_DIR", &claude1)],
            &[],
        );
        let claude_iso = fake_terminal_with_labels("t-claude-iso", "/tmp/shared", Some(6100), Some(6101), &[]);
        assert_eq!(
            resolve(&claude_iso, AgentKind::Claude).as_deref(),
            Some("Claude Account 1")
        );

        write_fake_proc_entry_with_env(&proc_root, 6110, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6111,
            6110,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6112,
            6111,
            "claude",
            &["claude"],
            &[("HOME", &home)],
            &[],
        );
        let claude_host = fake_terminal_with_labels("t-claude-host", "/tmp/shared", Some(6110), Some(6111), &[]);
        assert_eq!(
            resolve(&claude_host, AgentKind::Claude).as_deref(),
            Some("宿主默认")
        );

        // Codex: CODEX_HOME.
        write_fake_proc_entry_with_env(&proc_root, 6200, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6201,
            6200,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6202,
            6201,
            "codex",
            &["codex"],
            &[("CODEX_HOME", &codex1)],
            &[],
        );
        let codex_iso = fake_terminal_with_labels("t-codex-iso", "/tmp/shared", Some(6200), Some(6201), &[]);
        assert_eq!(
            resolve(&codex_iso, AgentKind::Codex).as_deref(),
            Some("Codex Account 1")
        );

        // Kimi: KIMI_CODE_HOME, host HOME and conflicting accounts.
        write_fake_proc_entry_with_env(&proc_root, 6300, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6301,
            6300,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6302,
            6301,
            "kimi",
            &["kimi"],
            &[("KIMI_CODE_HOME", &kimi1)],
            &[],
        );
        let kimi_iso = fake_terminal_with_labels("t-kimi-iso", "/tmp/shared", Some(6300), Some(6301), &[]);
        assert_eq!(
            resolve(&kimi_iso, AgentKind::Kimi).as_deref(),
            Some("Kimi Account 1")
        );

        write_fake_proc_entry_with_env(&proc_root, 6310, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6311,
            6310,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6312,
            6311,
            "kimi",
            &["kimi"],
            &[("HOME", &home)],
            &[],
        );
        let kimi_host = fake_terminal_with_labels("t-kimi-host", "/tmp/shared", Some(6310), Some(6311), &[]);
        assert_eq!(
            resolve(&kimi_host, AgentKind::Kimi).as_deref(),
            Some("宿主默认")
        );

        write_fake_proc_entry_with_env(&proc_root, 6320, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            6321,
            6320,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6322,
            6321,
            "kimi",
            &["kimi"],
            &[("KIMI_CODE_HOME", &kimi1)],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            6323,
            6321,
            "kimi",
            &["kimi"],
            &[("KIMI_CODE_HOME", &kimi2)],
            &[],
        );
        let kimi_conflict = fake_terminal_with_labels("t-kimi-conflict", "/tmp/shared", Some(6320), Some(6321), &[]);
        assert_eq!(resolve(&kimi_conflict, AgentKind::Kimi), None);
    }

    #[test]
    #[cfg(unix)]
    fn claude_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let iso = tmp.path().join("accounts/claude-iso");
        let iso_fd = tmp.path().join("accounts/claude-iso-fd");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::create_dir_all(iso.join("sessions")).unwrap();
        let proj_dir = iso_fd.join("projects/-tmp-shared");
        fs::create_dir_all(&proj_dir).unwrap();

        let sid_host = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
        let sid_iso = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";
        let sid_fd = "cccccccc-3333-4333-8333-cccccccccccc";
        let sid_cmd = "dddddddd-4444-4444-8444-dddddddddddd";
        fs::write(
            home.join(".claude/sessions/7002.json"),
            format!(r#"{{"sessionId":"{sid_host}"}}"#),
        )
        .unwrap();
        fs::write(
            iso.join("sessions/7012.json"),
            format!(r#"{{"sessionId":"{sid_iso}"}}"#),
        )
        .unwrap();
        let fd_file = proj_dir.join(format!("{sid_fd}.jsonl"));
        fs::write(&fd_file, "{}\n").unwrap();

        let shared_cwd = "/tmp/shared";
        write_fake_proc_entry_with_env(&proc_root, 7000, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7001,
            7000,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(&proc_root, 7002, 7001, "claude", &["claude"], &[], &[]);
        let term_host = fake_terminal_with_labels("t-cl-host", shared_cwd, Some(7000), Some(7001), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_host, &proc_root),
            Some(sid_host.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7010, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7011,
            7010,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            7012,
            7011,
            "claude",
            &["claude"],
            &[("CLAUDE_CONFIG_DIR", &iso)],
            &[],
        );
        let term_iso = fake_terminal_with_labels("t-cl-iso", shared_cwd, Some(7010), Some(7011), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_iso, &proc_root),
            Some(sid_iso.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7020, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7021,
            7020,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            7022,
            7021,
            "claude",
            &["claude"],
            &[("CLAUDE_CONFIG_DIR", &iso_fd)],
            &[("9", &fd_file)],
        );
        let term_fd = fake_terminal_with_labels("t-cl-fd", shared_cwd, Some(7020), Some(7021), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_fd, &proc_root),
            Some(sid_fd.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7030, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7031,
            7030,
            "bash",
            &["bash", "run-session.sh", "claude", "--resume", sid_cmd],
            &[],
            &[],
        );
        let term_cmd = fake_terminal_with_labels("t-cl-cmd", shared_cwd, Some(7030), Some(7031), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_cmd, &proc_root),
            Some(sid_cmd.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn lookup_cwd_fallback_respects_isolated_binding_and_occupied_exclusion() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let iso = tmp.path().join("accounts/claude-iso");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(home.join(".claude/projects/-tmp-shared")).unwrap();
        fs::create_dir_all(iso.join("projects")).unwrap();
        fs::write(
            home.join(".claude/projects/-tmp-shared/host-sid-1.jsonl"),
            "{\"sessionId\":\"host-sid-1\",\"cwd\":\"/tmp/shared\"}\n",
        )
        .unwrap();

        // Isolated terminal: CLAUDE_CONFIG_DIR points at the secondary dir.
        write_fake_proc_entry_with_env(&proc_root, 8000, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            8001,
            8000,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            8002,
            8001,
            "claude",
            &["claude"],
            &[("CLAUDE_CONFIG_DIR", &iso)],
            &[],
        );
        let term_iso = fake_terminal_with_labels("t-iso", "/tmp/shared", Some(8000), Some(8001), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_iso, &proc_root),
            None,
            "isolated terminal must not fall back to host user_home"
        );

        // Host terminal carrying an explicit instance_dir label is isolated too.
        write_fake_proc_entry_with_env(&proc_root, 8010, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            8011,
            8010,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            8012,
            8011,
            "claude",
            &["claude"],
            &[],
            &[],
        );
        let iso_str = iso.display().to_string();
        let term_labelled = fake_terminal_with_labels(
            "t-labelled",
            "/tmp/shared",
            Some(8010),
            Some(8011),
            &[("agent_panel.instance_dir", iso_str.as_str())],
        );
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(
                &home,
                AgentKind::Claude,
                &term_labelled,
                &proc_root
            ),
            None,
            "instance_dir-labelled terminal must not fall back to host user_home"
        );

        // Plain host terminal: cwd fallback finds the host session...
        let term_host =
            fake_terminal_with_labels("t-host", "/tmp/shared", Some(8010), Some(8011), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Claude, &term_host, &proc_root),
            Some("host-sid-1".into())
        );
        // ...unless that session id is already occupied by another terminal.
        let occupied: HashSet<String> = HashSet::from(["host-sid-1".to_string()]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc_excluding(
                &home,
                AgentKind::Claude,
                &term_host,
                &proc_root,
                &occupied,
            ),
            None
        );
        assert_eq!(
            lookup_session_id_for_terminal_in_proc_excluding(
                &home,
                AgentKind::Claude,
                &term_host,
                &proc_root,
                &HashSet::new(),
            ),
            Some("host-sid-1".into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn kimi_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let iso = tmp.path().join("accounts/kimi-iso");
        let iso_fd = tmp.path().join("accounts/kimi-iso-fd");
        let host_locks = home.join(".kimi-code/locks/sessions");
        let iso_locks = iso.join("locks/sessions");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&host_locks).unwrap();
        fs::create_dir_all(&iso_locks).unwrap();

        let sid_host = "eeeeeeee-1111-4111-8111-eeeeeeeeeeee";
        let sid_iso = "ffffffff-2222-4222-8222-ffffffffffff";
        let sid_fd = "12121212-3333-4333-8333-121212121212";
        fs::write(
            host_locks.join(format!("{sid_host}.lock")),
            json!({"pid": 7102}).to_string(),
        )
        .unwrap();
        fs::write(
            iso_locks.join(format!("{sid_iso}.lock")),
            json!({"pid": 7112}).to_string(),
        )
        .unwrap();
        let wire = iso_fd.join(format!("sessions/wd_x/{sid_fd}/agents/main/wire.jsonl"));
        fs::create_dir_all(wire.parent().unwrap()).unwrap();
        fs::write(&wire, "{}\n").unwrap();

        let shared_cwd = "/tmp/shared";
        write_fake_proc_entry_with_env(&proc_root, 7100, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7101,
            7100,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(&proc_root, 7102, 7101, "kimi", &["kimi"], &[], &[]);
        let term_host = fake_terminal_with_labels("t-km-host", shared_cwd, Some(7100), Some(7101), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_host, &proc_root),
            Some(sid_host.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7110, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7111,
            7110,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            7112,
            7111,
            "kimi",
            &["kimi"],
            &[("KIMI_CODE_HOME", &iso)],
            &[],
        );
        let term_iso = fake_terminal_with_labels("t-km-iso", shared_cwd, Some(7110), Some(7111), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_iso, &proc_root),
            Some(sid_iso.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7120, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7121,
            7120,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            7122,
            7121,
            "kimi",
            &["kimi"],
            &[("KIMI_CODE_HOME", &iso_fd)],
            &[("9", &wire)],
        );
        let term_fd = fake_terminal_with_labels("t-km-fd", shared_cwd, Some(7120), Some(7121), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Kimi, &term_fd, &proc_root),
            Some(sid_fd.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn zcode_process_tree_lookup_disambiguates_same_cwd_wrapped_and_isolated() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let iso = tmp.path().join("accounts/zcode-iso");
        let host_db = home.join(".zcode/cli/db/db.sqlite");
        fs::create_dir_all(host_db.parent().unwrap()).unwrap();
        let iso_db = iso.join("cli/db/db.sqlite");
        fs::create_dir_all(iso_db.parent().unwrap()).unwrap();
        fs::create_dir_all(&proc_root).unwrap();

        let sid_host = "13131313-1111-4111-8111-131313131313";
        let sid_iso = "14141414-2222-4222-8222-141414141414";
        for (db, sid, pid) in [(&host_db, sid_host, 7202i64), (&iso_db, sid_iso, 7212i64)] {
            let conn = Connection::open(db).unwrap();
            conn.execute_batch(
                "CREATE TABLE session_runtime_presence (session_id TEXT, process_id INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_runtime_presence VALUES (?1, ?2)",
                params![sid, pid],
            )
            .unwrap();
        }

        let shared_cwd = "/tmp/shared";
        write_fake_proc_entry_with_env(&proc_root, 7200, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7201,
            7200,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(&proc_root, 7202, 7201, "zcode", &["zcode"], &[], &[]);
        let term_host = fake_terminal_with_labels("t-zc-host", shared_cwd, Some(7200), Some(7201), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Zcode, &term_host, &proc_root),
            Some(sid_host.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7210, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7211,
            7210,
            "bash",
            &["bash", "run-session.sh"],
            &[],
            &[],
        );
        write_fake_proc_entry_with_env(
            &proc_root,
            7212,
            7211,
            "zcode",
            &["zcode"],
            &[("ZCODE_HOME", &iso)],
            &[],
        );
        let term_iso = fake_terminal_with_labels("t-zc-iso", shared_cwd, Some(7210), Some(7211), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Zcode, &term_iso, &proc_root),
            Some(sid_iso.into())
        );
    }

    #[test]
    #[cfg(unix)]
    fn pi_process_tree_lookup_disambiguates_same_cwd_via_fd_and_cmdline() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let sessions = home.join(".pi/agent/sessions/proj");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&sessions).unwrap();

        let sid_a = "15151515-1111-4111-8111-151515151515";
        let sid_b = "16161616-2222-4222-8222-161616161616";
        let sid_cmd = "17171717-3333-4333-8333-171717171717";
        let file_a = sessions.join(format!("2026-12-07_{sid_a}.jsonl"));
        let file_b = sessions.join(format!("2026-12-07_{sid_b}.jsonl"));
        for (path, sid) in [(&file_a, sid_a), (&file_b, sid_b)] {
            fs::write(
                path,
                format!(r#"{{"type":"session","id":"{sid}","cwd":"/tmp/shared"}}"#),
            )
            .unwrap();
        }

        let shared_cwd = "/tmp/shared";
        write_fake_proc_entry_with_env(&proc_root, 7300, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(&proc_root, 7301, 7300, "pi", &["pi"], &[], &[("9", &file_a)]);
        let term_a = fake_terminal_with_labels("t-pi-a", shared_cwd, Some(7300), Some(7301), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_a, &proc_root),
            Some(sid_a.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7310, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(&proc_root, 7311, 7310, "pi", &["pi"], &[], &[("9", &file_b)]);
        let term_b = fake_terminal_with_labels("t-pi-b", shared_cwd, Some(7310), Some(7311), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_b, &proc_root),
            Some(sid_b.into())
        );

        write_fake_proc_entry_with_env(&proc_root, 7320, 1, "bash", &["bash"], &[], &[]);
        write_fake_proc_entry_with_env(
            &proc_root,
            7321,
            7320,
            "pi",
            &["pi", "--session", sid_cmd],
            &[],
            &[],
        );
        let term_cmd = fake_terminal_with_labels("t-pi-cmd", shared_cwd, Some(7320), Some(7321), &[]);
        assert_eq!(
            lookup_session_id_for_terminal_in_proc(&home, AgentKind::Pi, &term_cmd, &proc_root),
            Some(sid_cmd.into())
        );
    }
}
