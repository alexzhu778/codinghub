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

mod antigravity;
mod claude;
pub(crate) use claude::claude_transcript_tail_uses_third_party_model;
mod codex;
mod common;
mod kimi;
mod lookup;
mod pi;
mod trash;
mod zcode;

#[cfg(test)]
mod tests;
pub(crate) use antigravity::{
    discover_antigravity_sessions_with_accounts,
    delete_antigravity_session_in_app_dir,
    export_agy_summary_rows,
    restore_agy_summary_payload,
};

#[cfg(test)]
pub(crate) use antigravity::discover_antigravity_sessions;
pub(crate) use claude::{
    discover_claude_sessions_with_accounts,
    discover_claude_sessions_at,
    claude_jsonl_matches_sid,
    delete_claude_session_in_dir,
};
pub(crate) use codex::{
    collect_codex_rollouts,
    discover_codex_sessions_with_accounts,
    discover_codex_sessions_in_dir,
    delete_codex_session_in_sessions_dir,
};
pub use common::{
    read_active_project_dirs,
    read_active_project_entries,
    is_cwd_in_active_projects,
};
#[cfg(test)]
pub use common::read_active_project_dirs_from_file;
pub(crate) use common::{
    AccountOwnership,
    CanonicalIsolatedMatch,
    AccountLookupIndex,
    is_zero_copy_session_agent,
    host_default_normalized_roots,
    normalize_path_for_match,
    expand_tilde_path,
    open_sqlite_readonly,
    system_time_to_rfc3339,
    file_mtime,
    newer_timestamp,
    normalize_timestamp,
    compare_timestamps_desc,
    truncate_snippet,
    remove_file_if_exists,
    remove_real_regular_file_if_exists,
    is_real_dir_no_symlink,
    remove_real_dir_if_exists,
    canonical_real_dir_within,
    canonical_real_file_within,
    remove_real_dir_within,
    remove_real_file_within,
    open_sqlite_readwrite,
    sqlite_table_exists,
    sqlite_table_has_column,
};

#[cfg(test)]
pub(crate) use common::PROJECTS_ENV_LOCK;
pub(crate) use kimi::{
    discover_kimi_sessions_with_accounts,
    discover_kimi_sessions_at_root,
    delete_kimi_session_in_root,
};

#[cfg(test)]
pub(crate) use kimi::discover_kimi_sessions;
pub use lookup::{
    lookup_session_id_for_terminal,
    lookup_session_id_for_terminal_excluding,
    resolve_running_profile_from_proc,
};
#[cfg(test)]
pub use lookup::collect_codex_terminal_pids_in_proc;
#[cfg(test)]
pub(crate) use lookup::{
    lookup_session_id_for_terminal_in_proc,
    lookup_session_id_for_terminal_in_proc_excluding,
};
pub(crate) use pi::{
    collect_pi_session_files,
    parse_pi_session_file,
    discover_pi_sessions,
    pi_session_file_matches_sid,
    delete_pi_session_at_sessions_root,
    is_safe_pi_session_stem,
};

#[cfg(test)]
pub(crate) use pi::delete_pi_session;
pub use trash::{
    TrashEntryManifest,
    resolve_trash_sessions_root,
    move_session_to_trash_with_roots,
    list_trashed_sessions,
    purge_expired_trash,
    TrashRestoreError,
    restore_trashed_session,
    purge_trashed_session,
};
#[cfg(test)]
pub use trash::TrashMovedItem;
pub(crate) use trash::{
    SqliteCell,
    ExportedSqliteRow,
    ExportedSqliteTable,
    SqliteDumpPayload,
    sql_quote_ident,
    sqlite_val_ref_to_cell,
    cell_to_sqlite_value,
    SqliteTableSchema,
    inspect_sqlite_table_schema,
    sqlite_row_identity_key,
    sqlite_user_tables,
};
pub(crate) use zcode::{
    discover_zcode_sessions,
    delete_zcode_session,
    export_zcode_session_rows,
    delete_zcode_exported_rows,
    check_zcode_sqlite_restore_conflict,
    insert_exported_row,
    restore_zcode_sqlite_payload,
};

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
