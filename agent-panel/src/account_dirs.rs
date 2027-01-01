//! D-017：五平台（antigravity / claude / codex / kimi / grok）统一声明式
//! 零拷贝账号目录引擎。每平台一份落盘可热更新清单 JSON
//! （`<data_dir>/account-manifests/<agent>.json`），三层顶层软链算法仅扫
//! 宿主目录第一层、绝不递归：isolated（绝不软链，摘旧残留软链）→
//! shared（建软链）→ 其余未知条目（命中 protect_tokens 留隔离，否则自动共享）。

//! （S2/S3 将接线 quota / api / providers 调用方；接线前以 allow(dead_code)
//! 保持零新增 warning，范式同 `agy_usage.rs`。）
#![allow(dead_code)]

use crate::backup::atomic_write_file;
use crate::models::{AgentKind, AuthKind, BackupRecord, SecretPayload};
use crate::providers::{
    antigravity, copy_path_materialized, ensure_empty_dir_materialized,
    ensure_empty_file_materialized, symlink_if_target_exists, unlink_symlink_only,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use toml_edit::DocumentMut;

pub const ACCOUNT_DIR_ENV: &str = "PANEL_ACCOUNT_DIR";
pub const HOST_DEFAULT_DIR_SENTINEL: &str = "__HOST_DEFAULT__";
pub const ZERO_COPY_AGENTS: &[AgentKind] = &[
    AgentKind::Antigravity,
    AgentKind::Claude,
    AgentKind::Codex,
    AgentKind::Kimi,
    AgentKind::Grok,
];
pub const DEFAULT_PROTECT_TOKENS: &[&str] = &[
    "auth", "cred", "token", "oauth", "secret", "device_id", "daemon", "lock", "ipc", ".db",
    ".sqlite",
];

/// 已知核心鉴权项：绝不允许被热更新清单放进 `shared`（含通配符命中）。
const CORE_AUTH_ENTRIES: &[&str] = &[
    ".credentials.json",
    ".claude.json",
    "auth.json",
    "credentials",
    "credentials.json",
    "oauth",
    "antigravity-oauth-token",
    "jetski-standalone-oauth-token",
];

/// Claude `settings.json` 种子复制时自动剥除的第三方 env 键。
const CLAUDE_SEED_STRIP_ENV_KEYS: &[&str] =
    &["ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountManifest {
    pub version: u32,
    pub agent: String,
    pub cli_binary: String,
    pub env_var: String,
    pub bypass_env_var: String,
    pub host_dir_rel: String,
    pub fallback_host_dir_rels: Vec<String>,
    pub home_is_account_root: bool,
    pub isolated: Vec<String>,
    pub shared: Vec<String>,
    pub seed_once_from_host: Vec<String>,
    pub sanitize_json_strip_keys: BTreeMap<String, Vec<String>>,
    pub protect_tokens: Vec<String>,
}

fn manifest_entry(agent: &str, cli_binary: &str, env_var: &str, bypass_env_var: &str) -> AccountManifest {
    AccountManifest {
        version: 1,
        agent: agent.to_string(),
        cli_binary: cli_binary.to_string(),
        env_var: env_var.to_string(),
        bypass_env_var: bypass_env_var.to_string(),
        host_dir_rel: String::new(),
        fallback_host_dir_rels: Vec::new(),
        home_is_account_root: false,
        isolated: Vec::new(),
        shared: Vec::new(),
        seed_once_from_host: Vec::new(),
        sanitize_json_strip_keys: BTreeMap::new(),
        protect_tokens: DEFAULT_PROTECT_TOKENS.iter().map(|s| s.to_string()).collect(),
    }
}

/// D-017 五家内置默认清单。非零拷贝平台返回 `None`。
pub fn builtin_manifest(agent: AgentKind) -> Option<AccountManifest> {
    let m = match agent {
        AgentKind::Antigravity => {
            let mut m = manifest_entry("antigravity", "agy", "HOME", "AGY_SHIM_BYPASS");
            m.host_dir_rel = ".gemini/antigravity-cli".to_string();
            m.home_is_account_root = true;
            m.isolated = [
                "antigravity-oauth-token",
                "jetski-standalone-oauth-token",
                "installation_id",
                "jetski_state.pbtxt",
                "settings.json",
                ".codinghub-env",
                "log",
                "crashes",
                "cache",
                "updater",
                "persistent_terminals",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.shared = [
                "conversations",
                "brain",
                "presence",
                "conversation_summaries.db*",
                "history.jsonl",
                "annotations",
                "implicit",
                "builtin",
                "bin",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.seed_once_from_host = vec!["settings.json".to_string()];
            m
        }
        AgentKind::Claude => {
            let mut m = manifest_entry("claude", "claude", "CLAUDE_CONFIG_DIR", "CLAUDE_SHIM_BYPASS");
            m.host_dir_rel = ".claude".to_string();
            m.isolated = [
                ".credentials.json",
                ".claude.json",
                "settings.json",
                "daemon",
                "daemon.log",
                "telemetry",
                "cache",
                "statsig",
                "backups",
                // 062 S3：原生 statusLine 额度钩子落盘（每账号读数物理隔离，绝不跨账号软链）。
                "codinghub-rate-limits.json",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.shared = [
                "projects",
                "sessions",
                "session-env",
                "file-history",
                "history.jsonl",
                "todos",
                "shell-snapshots",
                "skills",
                "agents",
                "plugins",
                "CLAUDE.md",
                "herdr-statusline",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.seed_once_from_host = vec!["settings.json".to_string()];
            m.sanitize_json_strip_keys.insert(
                ".claude.json".to_string(),
                [
                    "userID".to_string(),
                    "oauthAccount".to_string(),
                    "anonymousId".to_string(),
                    "cachedGrowthBookFeatures".to_string(),
                ]
                .to_vec(),
            );
            m
        }
        AgentKind::Codex => {
            let mut m = manifest_entry("codex", "codex", "CODEX_HOME", "CODEX_SHIM_BYPASS");
            m.host_dir_rel = ".codex".to_string();
            m.isolated = [
                "auth.json",
                "installation_id",
                "config.toml",
                "agent-panel-model-catalog.json",
                "models_cache.json",
                "app-server-daemon",
                "app-server-control",
                "ipc",
                "log",
                "tmp",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            // I-406（C942）：会话索引/派生库与宿主共享软链（-wal/-shm 经实测落在
            // 真实文件旁）；写锁 thread-writer-locks 同样共享保互斥。logs_2.sqlite
            // 不在列：日志按副本独立。session_index.jsonl 显式列入（此前靠未知条目软链）。
            m.shared = [
                "sessions",
                "history.jsonl",
                "skills",
                "agents",
                "rules",
                "AGENTS.md",
                "shell_snapshots",
                "state_5.sqlite",
                "thread_history_1.sqlite",
                "turn_metadata_1.sqlite",
                "queue_1.sqlite",
                "goals_1.sqlite",
                "memories_1.sqlite",
                "thread-writer-locks",
                "session_index.jsonl",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.seed_once_from_host = vec!["config.toml".to_string()];
            m
        }
        AgentKind::Kimi => {
            let mut m = manifest_entry("kimi", "kimi", "KIMI_CODE_HOME", "KIMI_SHIM_BYPASS");
            m.host_dir_rel = ".kimi-code".to_string();
            m.fallback_host_dir_rels = vec![".kimi".to_string()];
            m.isolated = [
                "credentials",
                "credentials.json",
                "oauth",
                "device_id",
                "region",
                "config.toml",
                "locks",
                "logs",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.shared = [
                "sessions",
                "session_index.jsonl",
                "skills",
                "agents",
                "plugins",
                "rules",
                "history.jsonl",
                "AGENTS.md",
                "kimi.json",
                "mcp.json",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.seed_once_from_host = vec!["config.toml".to_string()];
            m
        }
        AgentKind::Grok => {
            let mut m = manifest_entry("grok", "grok", "GROK_HOME", "GROK_SHIM_BYPASS");
            m.host_dir_rel = ".grok".to_string();
            m.isolated = ["auth.json", "config.toml", "locks", "logs"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            m.shared = ["sessions", "history.jsonl", "skills", "rules"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            m.seed_once_from_host = vec!["config.toml".to_string()];
            m
        }
        _ => return None,
    };
    Some(m)
}

fn manifest_path(data_dir: &Path, agent: AgentKind) -> PathBuf {
    data_dir
        .join("account-manifests")
        .join(format!("{}.json", agent.as_str()))
}

/// 热更新清单加载：落盘 JSON 存在则实时读取解析；不存在则用内置默认
/// （不落盘，落盘由 `ensure_manifest_seeded` 负责）。
pub fn load_manifest(data_dir: &Path, agent: AgentKind) -> Result<AccountManifest> {
    let path = manifest_path(data_dir, agent);
    if path.is_file() {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read manifest {}", path.display()))?;
        let manifest: AccountManifest = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse manifest {}", path.display()))?;
        validate_manifest(&manifest)
            .with_context(|| format!("invalid manifest {}", path.display()))?;
        Ok(manifest)
    } else {
        builtin_manifest(agent).with_context(|| {
            format!("no builtin account manifest for agent {}", agent.as_str())
        })
    }
}

/// 清单不存在时把内置默认原子落盘（幂等）。
pub fn ensure_manifest_seeded(data_dir: &Path, agent: AgentKind) -> Result<()> {
    let path = manifest_path(data_dir, agent);
    if path.is_file() {
        return Ok(());
    }
    let manifest = builtin_manifest(agent)
        .with_context(|| format!("no builtin account manifest for agent {}", agent.as_str()))?;
    save_manifest(data_dir, agent, &manifest)
}

fn validate_pure_relative_path(value: &str, field: &str) -> Result<()> {
    if value.is_empty() {
        bail!("manifest field {field} must be a non-empty relative path");
    }
    if value.contains('\\') {
        bail!("manifest field {field} {:?} must use forward slashes only", value);
    }
    for segment in value.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            bail!(
                "manifest field {field} {:?} must be a pure relative path without empty, '.' or '..' segments",
                value
            );
        }
    }
    let path = Path::new(value);
    if path.is_absolute() {
        bail!("manifest field {field} {:?} must be a relative path", value);
    }
    let mut saw_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::Normal(_) => {
                saw_normal = true;
            }
            _ => {
                bail!(
                    "manifest field {field} {:?} must contain only normal path components",
                    value
                );
            }
        }
    }
    if !saw_normal {
        bail!("manifest field {field} {:?} must contain a normal path component", value);
    }
    Ok(())
}

fn validate_env_var_name(value: &str, field: &str) -> Result<()> {
    let mut chars = value.chars();
    let valid = match chars.next() {
        Some(first) => {
            (first.is_ascii_alphabetic() || first == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        None => false,
    };
    if !valid {
        bail!(
            "manifest field {field} {:?} must be a valid environment variable name",
            value
        );
    }
    Ok(())
}

fn validate_cli_binary(value: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value != "."
        && value != ".."
        && !value.contains('/')
        && !value.contains('\\')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'));
    if !valid {
        bail!("manifest cliBinary {:?} must be a plain binary name", value);
    }
    Ok(())
}

fn validate_manifest(manifest: &AccountManifest) -> Result<()> {
    validate_pure_relative_path(&manifest.host_dir_rel, "hostDirRel")?;
    for rel in &manifest.fallback_host_dir_rels {
        validate_pure_relative_path(rel, "fallbackHostDirRels")?;
    }
    validate_env_var_name(&manifest.env_var, "envVar")?;
    validate_env_var_name(&manifest.bypass_env_var, "bypassEnvVar")?;
    validate_cli_binary(&manifest.cli_binary)?;
    Ok(())
}

fn validate_entry_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name.contains('/')
        || name.contains("..")
        || name.starts_with('\\')
    {
        bail!("manifest entry name {:?} is not a safe top-level name", name);
    }
    Ok(())
}

/// 校验并原子落盘热更新清单，写盘即刻生效。
pub fn save_manifest(data_dir: &Path, agent: AgentKind, manifest: &AccountManifest) -> Result<()> {
    validate_manifest(manifest)?;
    if manifest.agent != agent.as_str() {
        bail!(
            "manifest agent {:?} does not match target agent {:?}",
            manifest.agent,
            agent.as_str()
        );
    }
    for name in manifest
        .isolated
        .iter()
        .chain(manifest.shared.iter())
        .chain(manifest.seed_once_from_host.iter())
    {
        validate_entry_name(name)?;
    }
    for pattern in &manifest.shared {
        for core in CORE_AUTH_ENTRIES {
            if pattern_matches_name(pattern, core) {
                bail!(
                    "shared pattern {:?} matches core auth entry {:?} and must never be listed in shared",
                    pattern,
                    core
                );
            }
        }
    }
    let bytes = serde_json::to_vec_pretty(manifest).context("failed to serialize manifest")?;
    atomic_write_file(&manifest_path(data_dir, agent), &bytes, false)
}

/// 单一模式匹配语义：后缀 `*` 通配符前缀匹配，否则精确相等。
/// `save_manifest` 核心鉴权拦截与 `manifest_matches` 软链算法共同复用。
fn pattern_matches_name(pattern: &str, name: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        name.starts_with(prefix)
    } else {
        pattern == name
    }
}

fn is_core_auth_entry(name: &str) -> bool {
    CORE_AUTH_ENTRIES.contains(&name)
}

fn manifest_matches(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| pattern_matches_name(p, name))
}

fn contains_protect_token(protect_tokens: &[String], name_lower: &str) -> bool {
    protect_tokens.iter().any(|t| name_lower.contains(t.as_str()))
}

/// 解析卡片实际使用的宿主目录（含 fallback），返回主目录。
fn resolve_host_dir(manifest: &AccountManifest, user_home: &Path) -> PathBuf {
    let primary = user_home.join(&manifest.host_dir_rel);
    if primary.exists() || manifest.fallback_host_dir_rels.is_empty() {
        return primary;
    }
    for rel in &manifest.fallback_host_dir_rels {
        let candidate = user_home.join(rel);
        if candidate.exists() {
            return candidate;
        }
    }
    primary
}

/// `home_is_account_root` 时账号目录即账号根，宿主目录内容镜像到
/// `<account_dir>/<host_dir_rel>`；否则 `<account_dir>` 直接即配置根。
fn account_target_root(manifest: &AccountManifest, account_dir: &Path) -> PathBuf {
    if manifest.home_is_account_root {
        account_dir.join(&manifest.host_dir_rel)
    } else {
        account_dir.to_path_buf()
    }
}

fn remove_symlink_if_present(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::remove_file(path).with_context(|| format!("failed to remove symlink {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// 三层顶层软链算法：仅扫 `host_dir` 第一层（绝不递归）。
pub fn ensure_account_dir_skeleton(
    agent: AgentKind,
    account_dir: &Path,
    user_home: &Path,
    data_dir: &Path,
) -> Result<()> {
    let manifest = load_manifest(data_dir, agent)?;
    let host_dir = resolve_host_dir(&manifest, user_home);

    if user_home.starts_with(account_dir) {
        bail!(
            "account dir {} must not be an ancestor of user home {}",
            account_dir.display(),
            user_home.display()
        );
    }
    if account_dir.starts_with(&host_dir) {
        bail!(
            "account dir {} must not be nested inside host dir {}",
            account_dir.display(),
            host_dir.display()
        );
    }

    let target_root = account_target_root(&manifest, account_dir);
    fs::create_dir_all(&target_root)
        .with_context(|| format!("failed to create account dir {}", target_root.display()))?;

    if host_dir.is_dir() {
        for entry in fs::read_dir(&host_dir)
            .with_context(|| format!("failed to read host dir {}", host_dir.display()))?
        {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let host_entry = entry.path();
            let account_entry = target_root.join(&name);

            if is_core_auth_entry(&name) || manifest_matches(&manifest.isolated, &name) {
                // 第 1 层：绝不软链；仅摘除旧残留软链（真实文件/目录永不触碰）。
                // 核心鉴权项硬隔离在前：即便磁盘清单被人工篡改也绝不建软链。
                remove_symlink_if_present(&account_entry)?;
                continue;
            }
            if manifest_matches(&manifest.shared, &name) {
                // 第 2 层：建软链；空真实目录桩（Kimi sessions 等 I-062 残留）先移除再建。
                if account_entry.is_dir()
                    && !fs::symlink_metadata(&account_entry)
                        .map(|m| m.file_type().is_symlink())
                        .unwrap_or(false)
                    && fs::read_dir(&account_entry)
                        .map(|mut it| it.next().is_none())
                        .unwrap_or(false)
                {
                    fs::remove_dir(&account_entry).with_context(|| {
                        format!("failed to remove empty stub dir {}", account_entry.display())
                    })?;
                }
                symlink_if_target_exists(&host_entry, &account_entry)?;
                continue;
            }
            // 第 3 层：未知条目。命中 protect_tokens 留隔离，其余自动软链共享。
            let name_lower = name.to_lowercase();
            if contains_protect_token(&manifest.protect_tokens, &name_lower) {
                continue;
            }
            symlink_if_target_exists(&host_entry, &account_entry)?;
        }
    }

    // seed_once_from_host：目标不存在且宿主文件存在时一次性复制。
    for name in &manifest.seed_once_from_host {
        let host_entry = host_dir.join(name);
        let account_entry = target_root.join(name);
        if account_entry.exists() || !host_entry.is_file() {
            continue;
        }
        if agent == AgentKind::Claude && name == "settings.json" {
            seed_claude_settings(&host_entry, &account_entry, user_home)?;
        } else {
            fs::copy(&host_entry, &account_entry).with_context(|| {
                format!(
                    "failed to seed {} from host",
                    account_entry.display()
                )
            })?;
            // D-110/I-405：codex 种子 config.toml 首次生成即把 [hooks.state] 宿主路径
            // 键改写为副本自身路径（trusted_hash 原样），首启零弹框；此后种子不覆写。
            if agent == AgentKind::Codex && name == "config.toml" {
                let _ = crate::providers::codex::CodexProvider::rewrite_hooks_state_in_config_file(
                    &account_entry,
                    &host_dir,
                    &target_root,
                );
            }
        }
    }

    Ok(())
}

/// Claude/Codex 会话数据目录名：完整副本模式下建空、绝不镜像宿主历史。
const FULL_COPY_SESSION_DIR_NAMES: &[&str] = &[
    "projects",
    "sessions",
    "session-env",
    "file-history",
    "todos",
    "shell-snapshots",
    "sqlite",
    "shell_snapshots",
];
/// Claude/Codex 会话日志文件名：完整副本模式下建空文件、绝不复制宿主历史。
const FULL_COPY_SESSION_FILE_NAMES: &[&str] = &["history.jsonl", "session_index.jsonl"];

/// Stage-094 (S4a)：Claude / Codex 零拷贝副号卡的完整副本骨架。
/// `isolated` / 核心鉴权 / 命中 `protect_tokens` 的条目只摘旧软链；会话数据类
/// 建空不复制；其余 `shared` 配置类从宿主实体复制为真实文件/目录（绝不建
/// 软链）；`seed_once_from_host` 保持一次性真实文件种子语义。其余 agent 退回
/// 原 `ensure_account_dir_skeleton`（浅软链语义零变化）。
pub fn ensure_account_dir_full_copy_skeleton(
    agent: AgentKind,
    account_dir: &Path,
    user_home: &Path,
    data_dir: &Path,
) -> Result<()> {
    if !matches!(agent, AgentKind::Claude | AgentKind::Codex) {
        return ensure_account_dir_skeleton(agent, account_dir, user_home, data_dir);
    }

    let manifest = load_manifest(data_dir, agent)?;
    let host_dir = resolve_host_dir(&manifest, user_home);

    // 安全守卫与 `ensure_account_dir_skeleton` 完全一致。
    if user_home.starts_with(account_dir) {
        bail!(
            "account dir {} must not be an ancestor of user home {}",
            account_dir.display(),
            user_home.display()
        );
    }
    if account_dir.starts_with(&host_dir) {
        bail!(
            "account dir {} must not be nested inside host dir {}",
            account_dir.display(),
            host_dir.display()
        );
    }

    let target_root = account_target_root(&manifest, account_dir);
    fs::create_dir_all(&target_root)
        .with_context(|| format!("failed to create account dir {}", target_root.display()))?;

    if host_dir.is_dir() {
        for entry in fs::read_dir(&host_dir)
            .with_context(|| format!("failed to read host dir {}", host_dir.display()))?
        {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let host_entry = entry.path();
            let account_entry = target_root.join(&name);

            let name_lower = name.to_lowercase();
            if is_core_auth_entry(&name)
                || manifest_matches(&manifest.isolated, &name)
                || contains_protect_token(&manifest.protect_tokens, &name_lower)
            {
                // 核心鉴权 / isolated / 命中保护词：绝不复制、绝不软链，只摘旧残留软链。
                unlink_symlink_only(&account_entry)?;
                continue;
            }
            if manifest_matches(&manifest.shared, &name) {
                if FULL_COPY_SESSION_DIR_NAMES.contains(&name.as_str()) {
                    ensure_empty_dir_materialized(&account_entry)?;
                } else if FULL_COPY_SESSION_FILE_NAMES.contains(&name.as_str()) {
                    ensure_empty_file_materialized(&account_entry)?;
                } else {
                    // 配置类条目：实体复制真实文件/目录（凭据保护词在复制器内跳过）。
                    copy_path_materialized(&host_entry, &account_entry)?;
                }
                continue;
            }
            // 未知条目：实体复制（绝不建软链）。
            copy_path_materialized(&host_entry, &account_entry)?;
        }
    }

    // seed_once_from_host：先摘旧软链，目标不存在且宿主文件存在时一次性复制。
    for name in &manifest.seed_once_from_host {
        let host_entry = host_dir.join(name);
        let account_entry = target_root.join(name);
        unlink_symlink_only(&account_entry)?;
        if account_entry.exists() || !host_entry.is_file() {
            continue;
        }
        if agent == AgentKind::Claude && name == "settings.json" {
            seed_claude_settings(&host_entry, &account_entry, user_home)?;
        } else {
            fs::copy(&host_entry, &account_entry).with_context(|| {
                format!(
                    "failed to seed {} from host",
                    account_entry.display()
                )
            })?;
            // D-110/I-405：codex 种子 config.toml 首次生成即把 [hooks.state] 宿主路径
            // 键改写为副本自身路径（trusted_hash 原样），首启零弹框；此后种子不覆写。
            if agent == AgentKind::Codex && name == "config.toml" {
                let _ = crate::providers::codex::CodexProvider::rewrite_hooks_state_in_config_file(
                    &account_entry,
                    &host_dir,
                    &target_root,
                );
            }
        }
    }

    // 防御性清理：target_root 顶层不再遗留任何指向宿主目录的软链。
    antigravity::remove_symlinks_into_dir(&target_root, &host_dir)?;

    Ok(())
}

/// Claude `settings.json` 种子复制：剥除第三方 `ANTHROPIC_*` env 与
/// `glm-*` modelSettings，保证新建官方 Claude 账号目录零第三方污染。
/// 062 S3：仅当 statusLine 钩子脚本存在时，为副号种子文件非破坏性
/// 挂载/包装 `statusLine`（宿主机 `~/.claude/settings.json` 永不触碰）。
fn seed_claude_settings(
    host_settings: &Path,
    account_settings: &Path,
    user_home: &Path,
) -> Result<()> {
    let raw = fs::read_to_string(host_settings)
        .with_context(|| format!("failed to read {}", host_settings.display()))?;
    let mut val: Value = serde_json::from_str(&raw).unwrap_or(Value::Object(Default::default()));
    if let Some(obj) = val.as_object_mut() {
        if let Some(env) = obj.get_mut("env").and_then(Value::as_object_mut) {
            for key in CLAUDE_SEED_STRIP_ENV_KEYS {
                env.remove(*key);
            }
        }
        if let Some(model_settings) = obj.get_mut("modelSettings").and_then(Value::as_object_mut) {
            let glm_keys: Vec<String> = model_settings
                .keys()
                .filter(|k| k.starts_with("glm-"))
                .cloned()
                .collect();
            for key in glm_keys {
                model_settings.remove(&key);
            }
            if model_settings.is_empty() {
                obj.remove("modelSettings");
            }
        }
        // 062 S3：statusLine 非破坏性挂载/包装（仅作用于副号种子文件）。
        if let Some(hook_path) = claude_statusline_hook_path(user_home) {
            let hook = shell_quote_hook_path(&hook_path.display().to_string());
            let existing = obj
                .get("statusLine")
                .and_then(|sl| sl.get("command"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let new_command = match existing.as_deref() {
                // 无 statusLine.command：直接挂载钩子本体。
                None => Some(hook.clone()),
                Some(cmd) => {
                    if cmd.contains("claude-statusline-hook.sh") {
                        // 已挂载/已包装：幂等保持原样。
                        None
                    } else if is_plain_single_path_command(cmd) {
                        // 干净单一路径：包装为 `hook --chain 原命令` 无损透传。
                        Some(format!("{hook} --chain {cmd}"))
                    } else {
                        // 含空白/shell 元字符的用户自定义命令：保持原样不破坏。
                        None
                    }
                }
            };
            if let Some(cmd) = new_command {
                obj.insert(
                    "statusLine".to_string(),
                    serde_json::json!({ "type": "command", "command": cmd }),
                );
            }
        }
    }
    atomic_write_file(account_settings, serde_json::to_string_pretty(&val)?.as_bytes(), false)
}

/// 062 S3：解析 Claude statusLine 钩子脚本路径：优先
/// `AGENT_PANEL_CLAUDE_STATUSLINE_HOOK` env，否则
/// `<user_home>/.local/share/codinghub/scripts/claude-statusline-hook.sh`；
/// 仅当该路径是真实文件时返回 `Some`（绝不触碰宿主机 settings）。
fn claude_statusline_hook_path(user_home: &Path) -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("AGENT_PANEL_CLAUDE_STATUSLINE_HOOK") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            return path.is_file().then_some(path);
        }
    }
    let path = user_home.join(".local/share/codinghub/scripts/claude-statusline-hook.sh");
    path.is_file().then_some(path)
}

/// POSIX 单引号转义 hook 路径：纯安全字符集保持原样（不破坏既有单测与
/// 无特殊字符路径的既有行为）；含空白/特殊字符时以 `'\''` 转义内嵌单引号
/// 后整体包单引号，防止 shell 拆分或注入。
fn shell_quote_hook_path(path: &str) -> String {
    let safe = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        path.to_string()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

/// 干净单一路径判定：不含空白/换行与 shell 元字符（`; | & $ \` ' " < > ( ) { }`）
/// 才允许包装进 `--chain` 参数；否则视为复杂 shell 表达式，保持原样不包装。
fn is_plain_single_path_command(cmd: &str) -> bool {
    !cmd.is_empty()
        && !cmd.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    ';' | '|' | '&' | '$' | '`' | '\'' | '"' | '<' | '>' | '(' | ')' | '{' | '}'
                )
        })
}

/// Claude `.claude.json` 净化器：无条件剥离 `userID` / `anonymousId` /
/// `cachedGrowthBookFeatures`；`strip_oauth_account == true` 时连 `oauthAccount`
/// 一并剥离；保留 `hasCompletedOnboarding` / `theme` / `projects` 等非身份偏好。
pub fn sanitize_claude_json_value(val: &mut Value, strip_oauth_account: bool) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    obj.remove("userID");
    obj.remove("anonymousId");
    obj.remove("cachedGrowthBookFeatures");
    if strip_oauth_account {
        obj.remove("oauthAccount");
    }
}

/// 可选一次性存量导入：首次收编宿主机登录态到独立副号目录（0o600）。
pub fn import_host_isolated_auth(
    agent: AgentKind,
    account_dir: &Path,
    user_home: &Path,
    data_dir: &Path,
) -> Result<()> {
    let manifest = load_manifest(data_dir, agent)?;
    let host_dir = resolve_host_dir(&manifest, user_home);
    let target_root = account_target_root(&manifest, account_dir);
    fs::create_dir_all(&target_root)
        .with_context(|| format!("failed to create account dir {}", target_root.display()))?;

    let copy_0600 = |src: &Path, dst: &Path| -> Result<()> {
        if !src.is_file() {
            return Ok(());
        }
        let bytes = fs::read(src)
            .with_context(|| format!("failed to read {}", src.display()))?;
        atomic_write_file(dst, &bytes, true)
    };

    match agent {
        AgentKind::Claude => {
            copy_0600(&host_dir.join(".credentials.json"), &target_root.join(".credentials.json"))?;
            let host_json = host_dir.join(".claude.json");
            if host_json.is_file() {
                let raw = fs::read_to_string(&host_json)
                    .with_context(|| format!("failed to read {}", host_json.display()))?;
                let mut val: Value = serde_json::from_str(&raw)
                    .with_context(|| format!("failed to parse {}", host_json.display()))?;
                sanitize_claude_json_value(&mut val, true);
                atomic_write_file(
                    &target_root.join(".claude.json"),
                    serde_json::to_string_pretty(&val)?.as_bytes(),
                    true,
                )?;
            }
        }
        AgentKind::Codex => {
            copy_0600(&host_dir.join("auth.json"), &target_root.join("auth.json"))?;
        }
        AgentKind::Kimi => {
            copy_0600(
                &host_dir.join("credentials/kimi-code.json"),
                &target_root.join("credentials/kimi-code.json"),
            )?;
            copy_0600(&host_dir.join("credentials.json"), &target_root.join("credentials.json"))?;
            copy_0600(&host_dir.join("device_id"), &target_root.join("device_id"))?;
            copy_0600(&host_dir.join("region"), &target_root.join("region"))?;
        }
        AgentKind::Grok => {
            copy_0600(&host_dir.join("auth.json"), &target_root.join("auth.json"))?;
        }
        _ => {}
    }
    Ok(())
}

/// 解析卡片绑定的账号目录：`(account_dir, is_host_default)`。
/// `Antigravity` 委托既有 `antigravity::resolve_account_home`；其余 4 平台检查
/// `PANEL_ACCOUNT_DIR`；`None` 表示存量旧快照 / API 卡（非零拷贝）。
pub fn resolve_account_dir(
    agent: AgentKind,
    payload: &SecretPayload,
    user_home: &Path,
) -> Option<Result<(PathBuf, bool)>> {
    if agent == AgentKind::Antigravity {
        return Some(antigravity::resolve_account_home(payload, user_home));
    }
    let manifest = builtin_manifest(agent)?;
    let raw = payload
        .extra_env
        .get(ACCOUNT_DIR_ENV)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    match raw.as_deref() {
        Some(HOST_DEFAULT_DIR_SENTINEL) => Some(Ok((user_home.join(&manifest.host_dir_rel), true))),
        Some(p) => Some(Ok((PathBuf::from(p), false))),
        None => None,
    }
}

/// 生成账号启动环境：非宿主默认时 `<env_var>=<target_dir>`，恒附
/// `<bypass_env_var>=1`；Claude 另附 `CLAUDE_CODE_DISABLE_AGENT_VIEW=1` 防
/// `--resume` 误连宿主主 daemon。
pub fn build_account_launch_env(
    agent: AgentKind,
    target_dir: &Path,
    is_host_default: bool,
    _data_dir: &Path,
) -> Vec<(String, String)> {
    let Some(manifest) = builtin_manifest(agent) else {
        return Vec::new();
    };
    let mut env = Vec::new();
    if !is_host_default {
        env.push((
            manifest.env_var.clone(),
            target_dir.display().to_string(),
        ));
    }
    env.push((manifest.bypass_env_var.clone(), "1".to_string()));
    if agent == AgentKind::Claude {
        env.push((
            "CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(),
            "1".to_string(),
        ));
    }
    env
}

/// 值仅由安全字符集组成时无需引号（如 `1`），否则单引号包裹并转义内嵌 `'`。
fn shell_quote(s: &str) -> String {
    let safe = s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c));
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// 生成可一键复制的纯正原生 CLI 登录命令（如
/// `CLAUDE_CONFIG_DIR='...' CLAUDE_SHIM_BYPASS=1 claude`）。
pub fn build_account_login_command(
    agent: AgentKind,
    target_dir: &Path,
    is_host_default: bool,
    data_dir: &Path,
) -> Option<String> {
    let manifest = builtin_manifest(agent)?;
    let mut parts: Vec<String> = build_account_launch_env(agent, target_dir, is_host_default, data_dir)
        .into_iter()
        .map(|(k, v)| format!("{}={}", k, shell_quote(&v)))
        .collect();
    parts.push(manifest.cli_binary.clone());
    Some(parts.join(" "))
}

/// D-021：仅四家支持第三方 API Key 的零拷贝平台（Claude/Codex/Kimi/Grok）的
/// `AuthKind::ApiKey` 卡激活时统一落盘到单一共享 API 副本目录
/// `<data_dir>/<agent>-accounts/account-api/`（D-104 定名，宿主默认目录字节与 mtime 零覆
/// 写）；`Antigravity` 保持纯 OAuth 禁 API 注入，非零拷贝平台一律 `false`。
pub fn uses_shared_api_replica(agent: AgentKind, auth_kind: AuthKind) -> bool {
    auth_kind == AuthKind::ApiKey && matches!(agent, AgentKind::Claude | AgentKind::Codex)
}

/// Stage 165 (A2): 全部受管引擎的配置目录环境变量清单；原生环境启动时显式
/// `unset_env` 清空，防止父进程或 shim 劫持回落到 `account-api/`。
pub const ENGINE_CONFIG_DIR_ENV_VARS: &[&str] = &[
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "KIMI_CODE_HOME",
    "GROK_HOME",
];

/// Stage 165 (A2): 单一真源启动环境变量与 `unset_env` 构造器。
/// - 副本 / 专用 `account-api/` 环境：注入对应目录变量 + `<AGENT>_SHIM_BYPASS=1`；
/// - 原生环境（`is_host_default == true`）：注入 `<AGENT>_SHIM_BYPASS=1`，并显式
///   `unset_env` 清空所有引擎配置目录变量。
pub fn build_profile_env_spec(
    agent: AgentKind,
    target_dir: Option<&Path>,
    is_host_default: bool,
) -> (std::collections::HashMap<String, String>, Vec<String>) {
    let mut env = std::collections::HashMap::new();
    let mut unset_env = Vec::new();
    if is_host_default {
        unset_env.extend(ENGINE_CONFIG_DIR_ENV_VARS.iter().map(|s| (*s).to_string()));
        if let Some(manifest) = builtin_manifest(agent) {
            env.insert(manifest.bypass_env_var, "1".to_string());
        }
        if agent == AgentKind::Claude {
            env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(), "1".to_string());
        }
        return (env, unset_env);
    }
    if let Some(manifest) = builtin_manifest(agent) {
        if let Some(dir) = target_dir {
            env.insert(manifest.env_var, dir.display().to_string());
        }
        env.insert(manifest.bypass_env_var, "1".to_string());
    }
    if agent == AgentKind::Claude {
        env.insert("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(), "1".to_string());
    }
    (env, unset_env)
}

/// D-021：宿主第三方 API 残留清理结果。`cleaned_files` 与
/// `inspect_host_api_remnants` 同一口径（实际清理的文件名）；`backup_record`
/// 为修改/删除前 `backup::create_backup` 落盘的备份记录，无残留时为 `None`
/// （零备份、零触碰）。
pub struct HostApiRemnantCleanup {
    pub cleaned_files: Vec<String>,
    pub backup_record: Option<BackupRecord>,
}

/// Claude `settings.json` `env` 中视为第三方 API 覆盖残留的键（与
/// `seed_claude_settings` 剥除口径对齐并含 model/subagent 覆盖槽位）。
/// I-195：`CLAUDE_CODE_SUBAGENT_MODEL` 单独出现不算残留（子代理设置并非
/// 第三方 API），仅在检测到其他残留键且其值为非官方模型时随清理删除。
const HOST_CLAUDE_THIRD_PARTY_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    HOST_CLAUDE_SUBAGENT_MODEL_ENV_KEY,
];

/// I-195：Claude 子代理模型槽位键；官方模型/别名在残留清理时保留。
const HOST_CLAUDE_SUBAGENT_MODEL_ENV_KEY: &str = "CLAUDE_CODE_SUBAGENT_MODEL";

/// I-195：子代理三键中的 `_FORCE` / `_EFFORT` 永不删除（不在清理列表内）。
const HOST_CLAUDE_SUBAGENT_PRESERVE_ENV_KEYS: &[&str] = &[
    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE",
    "CLAUDE_CODE_SUBAGENT_EFFORT",
];

/// Codex `config.toml` 的 `model_catalog_json` 视为第三方残留的目录文件名。
const HOST_CODEX_CATALOG_JSON_NAMES: &[&str] = &[
    "agent-panel-model-catalog.json",
    "cc-switch-model-catalog.json",
];

/// Kimi `config.toml` 中官方托管 provider id（OAuth 走
/// `credentials/kimi-code.json`，其 `base_url` 是官方端点而非第三方残留）。
const KIMI_MANAGED_PROVIDER_ID: &str = "managed:kimi-code";

/// 解析各平台宿主残留检测目录：Kimi 优先 `~/.kimi-code`（不存在回落
/// `~/.kimi`，同 `builtin_manifest` fallback 口径），其余平台为固定目录。
fn host_api_remnant_dir(agent: AgentKind, user_home: &Path) -> PathBuf {
    match agent {
        AgentKind::Codex => user_home.join(".codex"),
        AgentKind::Claude => user_home.join(".claude"),
        AgentKind::Kimi => {
            let primary = user_home.join(".kimi-code");
            if primary.exists() {
                primary
            } else {
                user_home.join(".kimi")
            }
        }
        AgentKind::Grok => user_home.join(".grok"),
        _ => user_home.to_path_buf(),
    }
}

fn read_json_file(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn non_empty_json_str(val: Option<&Value>) -> bool {
    val.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// Codex `auth.json` 纯第三方 API Key 判定：含非空 `OPENAI_API_KEY` 且绝不
/// 含官方 OAuth `tokens.access_token` / `auth_mode == "chatgpt"`（真实官方
/// OAuth 凭据绝对只读不删）。
fn codex_auth_json_is_pure_api_key(path: &Path) -> bool {
    read_json_file(path).is_some_and(|val| {
        let has_api_key = non_empty_json_str(val.get("OPENAI_API_KEY"));
        let has_oauth = non_empty_json_str(val.pointer("/tokens/access_token"))
            || val
                .get("auth_mode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("chatgpt"));
        has_api_key && !has_oauth
    })
}

/// Codex `config.toml` 第三方 API 配置判定：非空自定义 `model_provider`（
/// 非 `openai`）/ `requires_openai_auth = false` / 非空
/// `experimental_bearer_token` / `model_catalog_json` 指向已知目录文件
/// （同名键兼容宿主 CLI 实际写法，可能出现在顶层或 `[model_providers.<id>]`
/// 表内）。
fn codex_config_has_third_party_api_config(doc: &DocumentMut) -> bool {
    let custom_model_provider = doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s != "openai");
    if custom_model_provider {
        return true;
    }
    let catalog_points_at_known_file = doc
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .map(|s| {
            let trimmed = s.trim();
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            HOST_CODEX_CATALOG_JSON_NAMES.contains(&name)
        })
        .unwrap_or(false);
    if catalog_points_at_known_file {
        return true;
    }
    let mut tables: Vec<&toml_edit::Table> = Vec::new();
    if let Some(providers) = doc.get("model_providers").and_then(|v| v.as_table()) {
        for (_, item) in providers.iter() {
            if let Some(tbl) = item.as_table() {
                tables.push(tbl);
            }
        }
    }
    tables.push(doc.as_table());
    tables.iter().any(|tbl| {
        tbl.get("requires_openai_auth").and_then(|v| v.as_bool()) == Some(false)
            || non_empty_toml_str(tbl.get("experimental_bearer_token"))
    })
}

fn non_empty_toml_str(item: Option<&toml_edit::Item>) -> bool {
    item.and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// I-195：`CLAUDE_CODE_SUBAGENT_MODEL` 的值是否为官方模型/别名（大小写
/// 无关，先 `trim()`，再剥离可选 `[1m]`/`[1M]` 后缀）：`claude-` 前缀或
/// `sonnet`/`opus`/`haiku`/`fable`/`default`/`opusplan` 官方别名。
fn claude_subagent_model_is_official(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    let id = lower
        .strip_suffix("[1m]")
        .unwrap_or(lower.as_str())
        .trim();
    id.starts_with("claude-")
        || matches!(
            id,
            "sonnet" | "opus" | "haiku" | "fable" | "default" | "opusplan"
        )
}

/// Claude `~/.claude/settings.json` 的 `env` 对象是否含任一第三方覆盖键。
/// I-195：`CLAUDE_CODE_SUBAGENT_MODEL` 自身不参与残留判定（单独出现不告警），
/// 其余 `ANTHROPIC_*` 键判定照旧。
fn claude_settings_env_has_third_party_keys(val: &Value) -> bool {
    val.get("env")
        .and_then(Value::as_object)
        .is_some_and(|env| {
            HOST_CLAUDE_THIRD_PARTY_ENV_KEYS
                .iter()
                .filter(|key| **key != HOST_CLAUDE_SUBAGENT_MODEL_ENV_KEY)
                .any(|key| env.contains_key(*key))
        })
}

/// Kimi `config.toml` 是否存在非 `managed:kimi-code` 的第三方
/// `[providers.*]`（带非空 `api_key` 或自定义 `base_url`）。
fn kimi_config_has_third_party_provider(doc: &DocumentMut) -> bool {
    doc.get("providers")
        .and_then(|v| v.as_table())
        .is_some_and(|providers| {
            providers.iter().any(|(id, item)| {
                id.trim() != KIMI_MANAGED_PROVIDER_ID
                    && item.as_table().is_some_and(|tbl| {
                        non_empty_toml_str(tbl.get("api_key"))
                            || non_empty_toml_str(tbl.get("base_url"))
                    })
            })
        })
}

/// Grok `auth.json` 纯第三方 API Key 判定：含 `api_key`/`xai_api_key` 且绝不
/// 含官方 OAuth `access_token`/`refresh_token`。
fn grok_auth_json_is_pure_api_key(path: &Path) -> bool {
    read_json_file(path).is_some_and(|val| {
        let has_api_key = ["api_key", "xai_api_key"]
            .iter()
            .any(|key| non_empty_json_str(val.get(*key)));
        let has_oauth = ["access_token", "refresh_token"]
            .iter()
            .any(|key| non_empty_json_str(val.get(*key)));
        has_api_key && !has_oauth
    })
}

/// Grok `config.toml` 自定义 `base_url` 判定（顶层或面板历史写入的
/// `[model_providers.custom]` 表内）。
fn grok_config_has_custom_base_url(doc: &DocumentMut) -> bool {
    non_empty_toml_str(doc.get("base_url"))
        || doc
            .get("model_providers")
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("custom"))
            .and_then(|v| v.as_table())
            .map(|tbl| non_empty_toml_str(tbl.get("base_url")))
            .unwrap_or(false)
}

/// D-021：只读识别宿主默认目录内已确认的第三方 API 残留（纯只读、零写入、
/// 零网络）。返回命中文件名（Codex `auth.json` / `config.toml` /
/// `agent-panel-model-catalog.json`；Claude `settings.json`；Kimi
/// `config.toml`；Grok `auth.json` / `config.toml`）；`Antigravity` 及其他
/// 平台返回空 `Vec`。真实官方 OAuth 凭据（Codex `tokens.access_token` /
/// `auth_mode == "chatgpt"`、Claude `.credentials.json`/`.claude.json`、
/// Kimi `credentials/kimi-code.json`、Grok `access_token`/`refresh_token`、
/// Antigravity `antigravity-oauth-token`）绝不入列。
pub fn inspect_host_api_remnants(agent: AgentKind, user_home: &Path) -> Vec<String> {
    match agent {
        AgentKind::Codex => {
            let dir = host_api_remnant_dir(agent, user_home);
            let mut out = Vec::new();
            if codex_auth_json_is_pure_api_key(&dir.join("auth.json")) {
                out.push("auth.json".to_string());
            }
            if fs::read_to_string(dir.join("config.toml"))
                .ok()
                .and_then(|raw| raw.parse::<DocumentMut>().ok())
                .is_some_and(|doc| codex_config_has_third_party_api_config(&doc))
            {
                out.push("config.toml".to_string());
            }
            if dir.join("agent-panel-model-catalog.json").is_file() {
                out.push("agent-panel-model-catalog.json".to_string());
            }
            out
        }
        AgentKind::Claude => {
            let settings = host_api_remnant_dir(agent, user_home).join("settings.json");
            read_json_file(&settings)
                .filter(claude_settings_env_has_third_party_keys)
                .map(|_| vec!["settings.json".to_string()])
                .unwrap_or_default()
        }
        AgentKind::Kimi => {
            let config = host_api_remnant_dir(agent, user_home).join("config.toml");
            fs::read_to_string(config)
                .ok()
                .and_then(|raw| raw.parse::<DocumentMut>().ok())
                .filter(kimi_config_has_third_party_provider)
                .map(|_| vec!["config.toml".to_string()])
                .unwrap_or_default()
        }
        AgentKind::Grok => {
            let dir = host_api_remnant_dir(agent, user_home);
            let mut out = Vec::new();
            if grok_auth_json_is_pure_api_key(&dir.join("auth.json")) {
                out.push("auth.json".to_string());
            }
            if fs::read_to_string(dir.join("config.toml"))
                .ok()
                .and_then(|raw| raw.parse::<DocumentMut>().ok())
                .is_some_and(|doc| grok_config_has_custom_base_url(&doc))
            {
                out.push("config.toml".to_string());
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Codex 宿主 `config.toml` 剥除第三方 API 键：顶层/表内
/// `model_provider`、`model_catalog_json`（仅指向已知目录文件）、
/// `requires_openai_auth = false`、`experimental_bearer_token` 与对应自定义
/// `[model_providers.<id>]`；`sandbox_mode`/`approval_policy`/`projects`/
/// `mcp_servers` 等用户非 API 偏好 100% 保留。返回 true 表示有改动。
fn strip_codex_third_party_api_config(doc: &mut DocumentMut) -> bool {
    let mut changed = false;
    if doc
        .get("model_provider")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && s != "openai")
    {
        doc.remove("model_provider");
        changed = true;
    }
    let catalog_points_at_known_file = doc
        .get("model_catalog_json")
        .and_then(|v| v.as_str())
        .map(|s| {
            let trimmed = s.trim();
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed);
            HOST_CODEX_CATALOG_JSON_NAMES.contains(&name)
        })
        .unwrap_or(false);
    if catalog_points_at_known_file {
        doc.remove("model_catalog_json");
        changed = true;
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(|v| v.as_table_mut()) {
        for (_, item) in providers.iter_mut() {
            let Some(tbl) = item.as_table_mut() else {
                continue;
            };
            if tbl.get("requires_openai_auth").and_then(|v| v.as_bool()) == Some(false) {
                tbl.remove("requires_openai_auth");
                changed = true;
            }
            if non_empty_toml_str(tbl.get("experimental_bearer_token")) {
                tbl.remove("experimental_bearer_token");
                changed = true;
            }
        }
    }
    if doc.get("requires_openai_auth").and_then(|v| v.as_bool()) == Some(false) {
        doc.remove("requires_openai_auth");
        changed = true;
    }
    if non_empty_toml_str(doc.get("experimental_bearer_token")) {
        doc.remove("experimental_bearer_token");
        changed = true;
    }
    changed
}

/// 移除 Codex `config.toml` 中与被剥 `model_provider` 值对应的自定义
/// `[model_providers.<id>]` 表（剥键后调用）。
fn remove_codex_custom_provider_table(doc: &mut DocumentMut) {
    // `model_provider` 已被剥除，这里按面板历史写入约定同步移除悬空的
    // 自定义 provider 表：任意非 openai 表（含面板默认 id `custom`）都属
    // 第三方残留；`model_providers` 剥空后整表移除。
    let third_party_ids: Vec<String> = doc
        .get("model_providers")
        .and_then(|v| v.as_table())
        .map(|providers| {
            providers
                .iter()
                .filter(|(id, _)| id.trim() != "openai")
                .map(|(id, _)| id.to_string())
                .collect()
        })
        .unwrap_or_default();
    if third_party_ids.is_empty() {
        return;
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(|v| v.as_table_mut()) {
        for id in &third_party_ids {
            providers.remove(id);
        }
        if providers.is_empty() {
            doc.remove("model_providers");
        }
    }
}

/// Kimi 宿主 `config.toml` 移除带 `api_key`/自定义 `base_url` 的第三方
/// `[providers.<id>]` 及其关联 `[models.*]`（`provider` 指向被删 provider），
/// `default_model` 指向被删模型一并清除；`managed:kimi-code` 与
/// `[services.*]` 等官方配置 100% 保留。返回 true 表示有改动。
fn strip_kimi_third_party_providers(doc: &mut DocumentMut) -> bool {
    let removed_provider_ids: Vec<String> = doc
        .get("providers")
        .and_then(|v| v.as_table())
        .map(|providers| {
            providers
                .iter()
                .filter(|(id, item)| {
                    id.trim() != KIMI_MANAGED_PROVIDER_ID
                        && item.as_table().is_some_and(|tbl| {
                            non_empty_toml_str(tbl.get("api_key"))
                                || non_empty_toml_str(tbl.get("base_url"))
                        })
                })
                .map(|(id, _)| id.to_string())
                .collect()
        })
        .unwrap_or_default();
    if removed_provider_ids.is_empty() {
        return false;
    }
    if let Some(providers) = doc.get_mut("providers").and_then(|v| v.as_table_mut()) {
        for id in &removed_provider_ids {
            providers.remove(id);
        }
        if providers.is_empty() {
            doc.remove("providers");
        }
    }
    let mut removed_model_keys: Vec<String> = Vec::new();
    if let Some(models) = doc.get_mut("models").and_then(|v| v.as_table_mut()) {
        let orphan_keys: Vec<String> = models
            .iter()
            .filter(|(_, item)| {
                item.as_table()
                    .and_then(|tbl| tbl.get("provider"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|p| {
                        removed_provider_ids.iter().any(|id| id.trim() == p.trim())
                    })
            })
            .map(|(key, _)| key.to_string())
            .collect();
        for key in &orphan_keys {
            models.remove(key);
        }
        if models.is_empty() {
            doc.remove("models");
        }
        removed_model_keys = orphan_keys;
    }
    if doc
        .get("default_model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .is_some_and(|m| removed_model_keys.iter().any(|key| key.as_str() == m))
    {
        doc.remove("default_model");
    }
    true
}

/// Grok 宿主 `config.toml` 剥除自定义 `base_url`（顶层与
/// `[model_providers.custom]` 表内）。返回 true 表示有改动。
fn strip_grok_custom_base_url(doc: &mut DocumentMut) -> bool {
    let mut changed = false;
    if non_empty_toml_str(doc.get("base_url")) {
        doc.remove("base_url");
        changed = true;
    }
    if let Some(custom) = doc
        .get_mut("model_providers")
        .and_then(|v| v.as_table_mut())
        .and_then(|t| t.get_mut("custom"))
        .and_then(|v| v.as_table_mut())
    {
        if non_empty_toml_str(custom.get("base_url")) {
            custom.remove("base_url");
            changed = true;
        }
    }
    changed
}

/// D-021：安全带备份清理宿主默认目录内已确认的第三方 API 残留。无残留时
/// 直接返回空清理结果（零备份、零触碰）；非空时先将待动文件列表交
/// `backup::create_backup(data_dir, agent, "clean_host_api_remnants", ...)`
/// 落盘备份，再逐项安全清理：真实官方 OAuth 凭据绝不删（Codex 含
/// `tokens.access_token`/`auth_mode == "chatgpt"` 的 `auth.json`、Claude
/// `.credentials.json`/`.claude.json`、Kimi `credentials/kimi-code.json`、
/// Grok 含 `access_token`/`refresh_token` 的 `auth.json`），仅清纯第三方
/// API 残留并保留用户非 API 偏好；Codex 清理后按 I-087 精准结束绑同宿主
/// 目录的旧 managed-daemon。
pub fn clean_host_api_remnants_with_backup(
    agent: AgentKind,
    user_home: &Path,
    data_dir: &Path,
) -> Result<HostApiRemnantCleanup> {
    let targets = inspect_host_api_remnants(agent, user_home);
    if targets.is_empty() {
        return Ok(HostApiRemnantCleanup {
            cleaned_files: Vec::new(),
            backup_record: None,
        });
    }
    let host_dir = host_api_remnant_dir(agent, user_home);
    let backup_paths: Vec<PathBuf> = targets.iter().map(|name| host_dir.join(name)).collect();
    let record = crate::backup::create_backup(
        data_dir,
        agent,
        "clean_host_api_remnants",
        &backup_paths,
        user_home,
    )?;

    let cleaned_files = match agent {
        AgentKind::Codex => clean_codex_host_api_remnants(&host_dir, &targets)?,
        AgentKind::Claude => clean_claude_host_api_remnants(&host_dir)?,
        AgentKind::Kimi => clean_kimi_host_api_remnants(&host_dir)?,
        AgentKind::Grok => clean_grok_host_api_remnants(&host_dir, &targets)?,
        _ => Vec::new(),
    };

    Ok(HostApiRemnantCleanup {
        cleaned_files,
        backup_record: Some(record),
    })
}

/// Codex 宿主清理：删纯第三方 API `auth.json`（删前重验：含 OAuth
/// `tokens.access_token` / `auth_mode == "chatgpt"` 绝不删）、删
/// `agent-panel-model-catalog.json`、剥 `config.toml` 第三方 API 键（保留
/// 用户非 API 偏好），并按 I-087 精准结束绑同宿主目录的旧 managed-daemon。
fn clean_codex_host_api_remnants(host_dir: &Path, targets: &[String]) -> Result<Vec<String>> {
    let mut cleaned = Vec::new();
    if targets.iter().any(|t| t == "auth.json") {
        let auth_path = host_dir.join("auth.json");
        if codex_auth_json_is_pure_api_key(&auth_path) {
            fs::remove_file(&auth_path)
                .with_context(|| format!("failed to remove {}", auth_path.display()))?;
            cleaned.push("auth.json".to_string());
        }
    }
    if targets.iter().any(|t| t == "config.toml") {
        let config_path = host_dir.join("config.toml");
        if let Ok(raw) = fs::read_to_string(&config_path) {
            if let Ok(mut doc) = raw.parse::<DocumentMut>() {
                strip_codex_third_party_api_config(&mut doc);
                remove_codex_custom_provider_table(&mut doc);
                atomic_write_file(&config_path, doc.to_string().as_bytes(), false)?;
            }
            cleaned.push("config.toml".to_string());
        }
        // I-087：剥完宿主 config.toml 后精准结束绑同目录的旧 managed-daemon。
        crate::providers::codex::cleanup_stale_codex_managed_daemons(host_dir, host_dir);
    }
    if targets.iter().any(|t| t == "agent-panel-model-catalog.json") {
        let catalog = host_dir.join("agent-panel-model-catalog.json");
        if catalog.is_file() {
            fs::remove_file(&catalog)
                .with_context(|| format!("failed to remove {}", catalog.display()))?;
        }
        cleaned.push("agent-panel-model-catalog.json".to_string());
    }
    Ok(cleaned)
}

/// Claude 宿主清理：仅从 `settings.json` 的 `env` 移除第三方 API 覆盖键
/// （保留 `permissions`/`hooks`/`statusLine` 等），绝不碰
/// `.credentials.json` / `.claude.json`。I-195：`CLAUDE_CODE_SUBAGENT_MODEL`
/// 为官方模型/别名时保留，非官方值随第三方键一起删除；
/// `CLAUDE_CODE_SUBAGENT_MODEL_FORCE` / `CLAUDE_CODE_SUBAGENT_EFFORT` 永不删。
fn clean_claude_host_api_remnants(host_dir: &Path) -> Result<Vec<String>> {
    let settings_path = host_dir.join("settings.json");
    let raw = match fs::read_to_string(&settings_path) {
        Ok(raw) => raw,
        Err(_) => return Ok(Vec::new()),
    };
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return Ok(Vec::new());
    };
    let Some(env) = val.get_mut("env").and_then(Value::as_object_mut) else {
        return Ok(Vec::new());
    };
    let mut removed_any = false;
    for key in HOST_CLAUDE_THIRD_PARTY_ENV_KEYS {
        if *key == HOST_CLAUDE_SUBAGENT_MODEL_ENV_KEY {
            // I-195：官方模型/别名保留（子代理不回落主模型），仅非官方值清理。
            let keep_official = env
                .get(*key)
                .and_then(Value::as_str)
                .is_some_and(claude_subagent_model_is_official);
            if !keep_official && env.remove(*key).is_some() {
                removed_any = true;
            }
            continue;
        }
        if env.remove(*key).is_some() {
            removed_any = true;
        }
    }
    // `HOST_CLAUDE_SUBAGENT_PRESERVE_ENV_KEYS`（_FORCE / _EFFORT）不在清理
    // 列表内，永远只读保留。
    debug_assert!(HOST_CLAUDE_SUBAGENT_PRESERVE_ENV_KEYS
        .iter()
        .all(|key| !HOST_CLAUDE_THIRD_PARTY_ENV_KEYS.contains(key)));
    if removed_any {
        atomic_write_file(
            &settings_path,
            serde_json::to_string_pretty(&val)?.as_bytes(),
            false,
        )?;
    }
    Ok(vec!["settings.json".to_string()])
}

/// Kimi 宿主清理：从 `config.toml` 移除第三方 `[providers.<id>]` 及其关联
/// `[models.*]`（`default_model` 指向被删模型一并清除），绝不碰
/// `credentials/kimi-code.json`。
fn clean_kimi_host_api_remnants(host_dir: &Path) -> Result<Vec<String>> {
    let config_path = host_dir.join("config.toml");
    let Ok(raw) = fs::read_to_string(&config_path) else {
        return Ok(Vec::new());
    };
    let Ok(mut doc) = raw.parse::<DocumentMut>() else {
        return Ok(Vec::new());
    };
    if strip_kimi_third_party_providers(&mut doc) {
        atomic_write_file(&config_path, doc.to_string().as_bytes(), false)?;
    }
    Ok(vec!["config.toml".to_string()])
}

/// Grok 宿主清理：删纯第三方 API `auth.json`（删前重验：含 OAuth
/// `access_token`/`refresh_token` 绝不删）并剥 `config.toml` `base_url`。
fn clean_grok_host_api_remnants(host_dir: &Path, targets: &[String]) -> Result<Vec<String>> {
    let mut cleaned = Vec::new();
    if targets.iter().any(|t| t == "auth.json") {
        let auth_path = host_dir.join("auth.json");
        if grok_auth_json_is_pure_api_key(&auth_path) {
            fs::remove_file(&auth_path)
                .with_context(|| format!("failed to remove {}", auth_path.display()))?;
            cleaned.push("auth.json".to_string());
        }
    }
    if targets.iter().any(|t| t == "config.toml") {
        let config_path = host_dir.join("config.toml");
        if let Ok(raw) = fs::read_to_string(&config_path) {
            if let Ok(mut doc) = raw.parse::<DocumentMut>() {
                if strip_grok_custom_base_url(&mut doc) {
                    atomic_write_file(&config_path, doc.to_string().as_bytes(), false)?;
                }
            }
            cleaned.push("config.toml".to_string());
        }
    }
    Ok(cleaned)
}

#[cfg(test)]
mod tests;
