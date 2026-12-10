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
                "thread-writer-locks",
                "log",
                "tmp",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect();
            m.shared = [
                "sessions",
                "history.jsonl",
                "skills",
                "agents",
                "rules",
                "AGENTS.md",
                "shell_snapshots",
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
/// `<data_dir>/accounts/<agent>/api-shared/`（宿主默认目录字节与 mtime 零覆
/// 写）；`Antigravity` 保持纯 OAuth 禁 API 注入，非零拷贝平台一律 `false`。
pub fn uses_shared_api_replica(agent: AgentKind, auth_kind: AuthKind) -> bool {
    auth_kind == AuthKind::ApiKey
        && matches!(
            agent,
            AgentKind::Claude | AgentKind::Codex | AgentKind::Kimi | AgentKind::Grok
        )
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
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn payload_with_account_dir(value: &str) -> SecretPayload {
        let mut payload = SecretPayload::default();
        payload
            .extra_env
            .insert(ACCOUNT_DIR_ENV.to_string(), value.to_string());
        payload
    }

    #[test]
    fn builtin_manifests_cover_five_platforms() {
        let expected = [
            (AgentKind::Antigravity, "agy", "HOME", "AGY_SHIM_BYPASS", ".gemini/antigravity-cli", true),
            (AgentKind::Claude, "claude", "CLAUDE_CONFIG_DIR", "CLAUDE_SHIM_BYPASS", ".claude", false),
            (AgentKind::Codex, "codex", "CODEX_HOME", "CODEX_SHIM_BYPASS", ".codex", false),
            (AgentKind::Kimi, "kimi", "KIMI_CODE_HOME", "KIMI_SHIM_BYPASS", ".kimi-code", false),
            (AgentKind::Grok, "grok", "GROK_HOME", "GROK_SHIM_BYPASS", ".grok", false),
        ];
        for (agent, cli, env_var, bypass, host_rel, home_root) in expected {
            let m = builtin_manifest(agent).unwrap();
            assert_eq!(m.version, 1);
            assert_eq!(m.agent, agent.as_str());
            assert_eq!(m.cli_binary, cli);
            assert_eq!(m.env_var, env_var);
            assert_eq!(m.bypass_env_var, bypass);
            assert_eq!(m.host_dir_rel, host_rel);
            assert_eq!(m.home_is_account_root, home_root);
            assert!(!m.isolated.is_empty());
            assert!(!m.shared.is_empty());
            assert_eq!(m.seed_once_from_host.len(), 1);
        }
        assert_eq!(
            builtin_manifest(AgentKind::Kimi).unwrap().fallback_host_dir_rels,
            vec![".kimi".to_string()]
        );
        let claude = builtin_manifest(AgentKind::Claude).unwrap();
        assert_eq!(
            claude.sanitize_json_strip_keys[".claude.json"],
            vec!["userID", "oauthAccount", "anonymousId", "cachedGrowthBookFeatures"]
        );
        for agent in AgentKind::ALL {
            if ZERO_COPY_AGENTS.contains(&agent) {
                continue;
            }
            assert!(builtin_manifest(agent).is_none());
        }
        assert_eq!(ZERO_COPY_AGENTS.len(), 5);
    }

    #[test]
    fn hot_reloaded_manifest_takes_effect_immediately() {
        let tmp = tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let mut m = builtin_manifest(AgentKind::Claude).unwrap();
        m.shared.push("custom-shared-dir".to_string());
        save_manifest(&data_dir, AgentKind::Claude, &m).unwrap();
        let loaded = load_manifest(&data_dir, AgentKind::Claude).unwrap();
        assert_eq!(loaded, m);
        assert!(loaded.shared.contains(&"custom-shared-dir".to_string()));
        // 无落盘文件时回退内置默认。
        let data_dir2 = tmp.path().join("data2");
        assert_eq!(
            load_manifest(&data_dir2, AgentKind::Grok).unwrap(),
            builtin_manifest(AgentKind::Grok).unwrap()
        );
        // ensure_manifest_seeded 幂等落盘。
        ensure_manifest_seeded(&data_dir2, AgentKind::Grok).unwrap();
        ensure_manifest_seeded(&data_dir2, AgentKind::Grok).unwrap();
        assert!(manifest_path(&data_dir2, AgentKind::Grok).is_file());
    }

    #[test]
    fn save_manifest_rejects_agent_mismatch() {
        let tmp = tempdir().unwrap();
        let mut m = builtin_manifest(AgentKind::Claude).unwrap();
        m.agent = "codex".to_string();
        assert!(save_manifest(tmp.path(), AgentKind::Claude, &m).is_err());
    }

    #[test]
    fn save_manifest_rejects_path_traversal_entries() {
        let tmp = tempdir().unwrap();
        let mut m = builtin_manifest(AgentKind::Codex).unwrap();
        m.isolated.push("../escape".to_string());
        assert!(save_manifest(tmp.path(), AgentKind::Codex, &m).is_err());
        let mut m = builtin_manifest(AgentKind::Codex).unwrap();
        m.shared.push("sub/dir".to_string());
        assert!(save_manifest(tmp.path(), AgentKind::Codex, &m).is_err());
    }

    #[test]
    fn save_and_load_manifest_reject_unsafe_fields() {
        let tmp = tempdir().unwrap();
        let mutate_cases: Vec<Box<dyn Fn(&mut AccountManifest)>> = vec![
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "../escape".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "/etc".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.host_dir_rel = "./.claude".to_string()),
            Box::new(|m: &mut AccountManifest| {
                m.fallback_host_dir_rels = vec!["../escape".to_string()]
            }),
            Box::new(|m: &mut AccountManifest| {
                m.fallback_host_dir_rels = vec!["/etc".to_string()]
            }),
            Box::new(|m: &mut AccountManifest| m.env_var = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.env_var = "1BAD".to_string()),
            Box::new(|m: &mut AccountManifest| m.env_var = "BAD-NAME".to_string()),
            Box::new(|m: &mut AccountManifest| m.bypass_env_var = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.bypass_env_var = "BAD NAME".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "/usr/bin/claude".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "../claude".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = ".".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "..".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "claude;rm".to_string()),
            Box::new(|m: &mut AccountManifest| m.cli_binary = "my claude".to_string()),
        ];
        for mutate in &mutate_cases {
            let mut m = builtin_manifest(AgentKind::Claude).unwrap();
            mutate(&mut m);
            assert!(
                save_manifest(tmp.path(), AgentKind::Claude, &m).is_err(),
                "save must reject mutated manifest hostDirRel={:?} env={:?} bypass={:?} cli={:?}",
                m.host_dir_rel,
                m.env_var,
                m.bypass_env_var,
                m.cli_binary
            );
            // Persist directly to disk (bypassing save) and prove load rejects too.
            let manifest_dir = tmp.path().join("load-reject").join("account-manifests");
            fs::create_dir_all(&manifest_dir).unwrap();
            fs::write(
                manifest_dir.join("claude.json"),
                serde_json::to_string_pretty(&m).unwrap(),
            )
            .unwrap();
            assert!(
                load_manifest(
                    &tmp.path().join("load-reject"),
                    AgentKind::Claude
                )
                .is_err(),
                "load must reject mutated manifest hostDirRel={:?} env={:?} bypass={:?} cli={:?}",
                m.host_dir_rel,
                m.env_var,
                m.bypass_env_var,
                m.cli_binary
            );
        }
    }

    #[test]
    fn save_manifest_rejects_core_auth_in_shared() {
        let tmp = tempdir().unwrap();
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Antigravity,
        ] {
            let mut m = builtin_manifest(agent).unwrap();
            m.shared.push("auth.json".to_string());
            assert!(
                save_manifest(tmp.path(), agent, &m).is_err(),
                "agent {} must reject core auth in shared",
                agent.as_str()
            );
        }
    }

    #[test]
    fn save_manifest_rejects_wildcard_core_auth_patterns_in_shared() {
        let tmp = tempdir().unwrap();
        // 通配符反例：任一模式按 pattern_matches_name 命中任一核心鉴权条目一律拒绝。
        let bypassing_patterns = [
            "*",
            "auth*",
            ".credentials*",
            ".claude*",
            ".*",
            "cred*",
            "oauth*",
            "antigravity*",
            "jetski*",
        ];
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Antigravity,
        ] {
            for pattern in bypassing_patterns {
                let mut m = builtin_manifest(agent).unwrap();
                m.shared.push(pattern.to_string());
                assert!(
                    save_manifest(tmp.path(), agent, &m).is_err(),
                    "agent {} must reject shared pattern {:?} matching a core auth entry",
                    agent.as_str(),
                    pattern
                );
            }
        }
        // 合法非鉴权通配符正例：保持正常通过。
        for pattern in ["conversation_summaries.db*", "custom-notes*"] {
            let mut m = builtin_manifest(AgentKind::Claude).unwrap();
            m.shared.push(pattern.to_string());
            assert!(
                save_manifest(tmp.path(), AgentKind::Claude, &m).is_ok(),
                "benign shared pattern {:?} must stay accepted",
                pattern
            );
        }
    }

    fn setup_host_with_entries(tmp: &tempfile::TempDir, agent: AgentKind) -> (PathBuf, PathBuf, PathBuf) {
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        let host_dir = home.join(&builtin_manifest(agent).unwrap().host_dir_rel);
        fs::create_dir_all(&host_dir).unwrap();
        (home, data_dir, host_dir)
    }

    #[test]
    fn skeleton_isolated_blocks_symlink_and_removes_stale() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&account_dir).unwrap();
        fs::write(host_dir.join(".credentials.json"), "{}").unwrap();
        fs::write(host_dir.join(".claude.json"), "{}").unwrap();
        // 旧残留软链：必须被摘除。
        std::os::unix::fs::symlink(
            host_dir.join(".credentials.json"),
            account_dir.join(".credentials.json"),
        )
        .unwrap();
        // 真实文件：绝不触碰。
        fs::write(account_dir.join(".claude.json"), "{\"mine\":true}").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        assert!(!fs::symlink_metadata(account_dir.join(".credentials.json")).is_ok());
        assert_eq!(
            fs::read_to_string(account_dir.join(".claude.json")).unwrap(),
            "{\"mine\":true}"
        );
    }

    #[test]
    fn skeleton_hard_isolates_core_auth_even_if_disk_manifest_tampered() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&account_dir).unwrap();
        // 宿主第一层：核心凭据 + 身份 JSON + 普通文件。
        fs::write(host_dir.join(".credentials.json"), "{\"host\":\"creds\"}").unwrap();
        fs::write(host_dir.join(".claude.json"), "{\"userID\":\"host-id\"}").unwrap();
        fs::write(host_dir.join("notes.txt"), "notes").unwrap();
        // 手改磁盘恶意清单：isolated / protectTokens 清空、shared 放通配符 "*"。
        let manifest_dir = data_dir.join("account-manifests");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(
            manifest_dir.join("claude.json"),
            r#"{
                "version": 1,
                "agent": "claude",
                "cliBinary": "claude",
                "envVar": "CLAUDE_CONFIG_DIR",
                "bypassEnvVar": "CLAUDE_SHIM_BYPASS",
                "hostDirRel": ".claude",
                "fallbackHostDirRels": [],
                "homeIsAccountRoot": false,
                "isolated": [],
                "shared": ["*"],
                "seedOnceFromHost": [],
                "sanitizeJsonStripKeys": {},
                "protectTokens": []
            }"#,
        )
        .unwrap();
        // 账号目录预放指向宿主 .credentials.json 的旧残留软链。
        std::os::unix::fs::symlink(
            host_dir.join(".credentials.json"),
            account_dir.join(".credentials.json"),
        )
        .unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        // 核心凭据：旧残留软链被摘除且不存在，绝不跨账号软链。
        assert!(!account_dir.join(".credentials.json").symlink_metadata().is_ok());
        // 身份 JSON 绝非软链（不存在）。
        assert!(!account_dir.join(".claude.json").symlink_metadata().is_ok());
        // 普通文件命中 shared "*" 仍正常软链共享（证明恶意清单其余语义生效）。
        let notes = account_dir.join("notes.txt");
        assert!(fs::symlink_metadata(&notes).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&notes).unwrap(), "notes");
    }

    #[test]
    fn skeleton_shared_creates_symlink_and_autoshares_unknown() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::create_dir_all(&host_dir.join("projects")).unwrap();
        fs::write(host_dir.join("unknown-notes.txt"), "notes").unwrap();
        fs::write(host_dir.join("MYTOKEN.bak"), "secret-ish").unwrap();
        fs::write(host_dir.join("session.lock"), "lock").unwrap();
        fs::write(host_dir.join("state.DB"), "db").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let projects = account_dir.join("projects");
        assert!(fs::symlink_metadata(&projects).unwrap().file_type().is_symlink());
        // 未知普通条目自动共享。
        assert!(fs::symlink_metadata(account_dir.join("unknown-notes.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
        // 未知含 token / lock / .db（大小写无关）自动留隔离。
        for protected in ["MYTOKEN.bak", "session.lock", "state.DB"] {
            assert!(!account_dir.join(protected).symlink_metadata().is_ok());
        }
    }

    #[test]
    fn skeleton_unknown_entries_with_every_protect_token_stay_isolated() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        // 未命中 isolated/shared 清单、但文件名含 DEFAULT_PROTECT_TOKENS 各词
        // （大小写无关子串）的未知第一层条目：一律留隔离，绝不自动软链。
        let protected = [
            "myauth.dat",
            "creds.txt",
            "oauth-cache.bin",
            "secret-notes.md",
            "device_id.bak",
            "my-daemon.sock",
            "net.ipc",
            "vault.sqlite",
        ];
        for name in protected {
            fs::write(host_dir.join(name), "protect-me").unwrap();
        }
        // 正向对照：同批未知普通条目仍自动共享，证明隔离断言有效。
        fs::write(host_dir.join("plain-readme.md"), "share-me").unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        for name in protected {
            assert!(
                !account_dir.join(name).symlink_metadata().is_ok(),
                "entry {:?} containing a protect token must stay isolated",
                name
            );
        }
        assert!(fs::symlink_metadata(account_dir.join("plain-readme.md"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn skeleton_glob_shared_pattern_matches_db_wildcard() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Antigravity);
        let account_dir = tmp.path().join("account");
        fs::write(host_dir.join("conversation_summaries.db"), "db").unwrap();
        fs::write(host_dir.join("conversation_summaries.db-wal"), "wal").unwrap();

        ensure_account_dir_skeleton(AgentKind::Antigravity, &account_dir, &home, &data_dir).unwrap();

        let root = account_dir.join(".gemini/antigravity-cli");
        for name in ["conversation_summaries.db", "conversation_summaries.db-wal"] {
            assert!(fs::symlink_metadata(root.join(name)).unwrap().file_type().is_symlink());
        }
    }

    #[test]
    fn skeleton_rejects_ancestor_and_nested_account_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let host_dir = home.join(".claude");
        fs::create_dir_all(&host_dir).unwrap();
        let data_dir = tmp.path().join("data");
        // user_home 位于 account_dir 内部（祖先目录守卫）。
        let account_dir = tmp.path().join("account");
        let nested_home = account_dir.join("home");
        assert!(ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &nested_home, &data_dir).is_err());
        // account_dir 位于 host_dir 内部（套娃守卫）。
        let nested_account = host_dir.join("account");
        assert!(ensure_account_dir_skeleton(AgentKind::Claude, &nested_account, &home, &data_dir).is_err());
    }

    #[test]
    fn sanitize_claude_json_strips_identity_but_keeps_preferences() {
        let mut val = serde_json::json!({
            "userID": "host-user-id",
            "anonymousId": "host-anon",
            "cachedGrowthBookFeatures": {"flag": true},
            "oauthAccount": {"email": "a@b.c"},
            "hasCompletedOnboarding": true,
            "theme": "dark",
            "projects": {"x": 1}
        });
        sanitize_claude_json_value(&mut val, false);
        assert!(val.get("userID").is_none());
        assert!(val.get("anonymousId").is_none());
        assert!(val.get("cachedGrowthBookFeatures").is_none());
        assert!(val.get("oauthAccount").is_some());
        assert_eq!(val["hasCompletedOnboarding"], true);
        assert_eq!(val["theme"], "dark");
        assert!(val.get("projects").is_some());

        sanitize_claude_json_value(&mut val, true);
        assert!(val.get("oauthAccount").is_none());
        assert_eq!(val["theme"], "dark");

        // 非对象输入不 panic。
        let mut scalar = serde_json::json!("plain");
        sanitize_claude_json_value(&mut scalar, true);
        assert_eq!(scalar, serde_json::json!("plain"));
    }

    #[test]
    fn claude_settings_seed_strips_third_party_pollution() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::write(
            host_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_BASE_URL": "https://relay.example",
                    "ANTHROPIC_AUTH_TOKEN": "tok",
                    "ANTHROPIC_API_KEY": "key",
                    "OTHER_VAR": "keep"
                },
                "modelSettings": {
                    "glm-4.7": {"effortLevel": "low"},
                    "claude-sonnet-4-5": {"effortLevel": "high"}
                },
                "theme": "dark"
            }"#,
        )
        .unwrap();

        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(account_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(seeded["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(seeded["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(seeded["env"].get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(seeded["env"]["OTHER_VAR"], "keep");
        assert!(seeded["modelSettings"].get("glm-4.7").is_none());
        assert!(seeded["modelSettings"].get("claude-sonnet-4-5").is_some());
        assert_eq!(seeded["theme"], "dark");
        // 幂等：已有种子不再覆盖。
        fs::write(account_dir.join("settings.json"), "{\"touched\":true}").unwrap();
        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(account_dir.join("settings.json")).unwrap(),
            "{\"touched\":true}"
        );
    }

    #[test]
    fn claude_settings_seed_mounts_statusline_hook_non_destructively() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let hook_default = home.join(".local/share/codinghub/scripts/claude-statusline-hook.sh");
        fs::create_dir_all(hook_default.parent().unwrap()).unwrap();
        let host = tmp.path().join("host-settings.json");
        let account = tmp.path().join("account-settings.json");

        let seed = |host_json: &str| -> Value {
            fs::write(&host, host_json).unwrap();
            let _ = fs::remove_file(&account);
            seed_claude_settings(&host, &account, &home).unwrap();
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap()
        };

        // ① 无既有 statusLine + 钩子脚本存在 → 非破坏性挂载钩子本体。
        fs::write(&hook_default, "#!/bin/sh\n").unwrap();
        let seeded = seed(r#"{"env":{"ANTHROPIC_API_KEY":"k"},"theme":"dark"}"#);
        assert!(seeded["env"].get("ANTHROPIC_API_KEY").is_none());
        assert_eq!(seeded["theme"], "dark");
        assert_eq!(seeded["statusLine"]["type"], "command");
        assert_eq!(
            seeded["statusLine"]["command"],
            hook_default.display().to_string()
        );

        // ② 干净单一路径的原 statusLine.command → 包装为 `--chain` 无损透传。
        let seeded = seed(
            r#"{"statusLine":{"type":"command","command":"/opt/herdr/bin/statusline-tee.sh"}}"#,
        );
        assert_eq!(
            seeded["statusLine"]["command"],
            format!(
                "{} --chain /opt/herdr/bin/statusline-tee.sh",
                hook_default.display()
            )
        );

        // ③ 已含钩子的命令 → 幂等保持原样；复杂 shell 表达式 → 不破坏。
        let wrapped = format!("{} --chain /opt/herdr/bin/statusline-tee.sh", hook_default.display());
        let seeded = seed(&format!(
            r#"{{"statusLine":{{"type":"command","command":"{}"}}}}"#,
            wrapped
        ));
        assert_eq!(seeded["statusLine"]["command"], wrapped);
        let seeded = seed(
            r#"{"statusLine":{"type":"command","command":"bash -c 'echo hi; echo bye'"}}"#,
        );
        assert_eq!(
            seeded["statusLine"]["command"],
            "bash -c 'echo hi; echo bye'"
        );

        // ④ 钩子脚本缺失 → 绝不配置 statusLine，其余种子逻辑零回归。
        fs::remove_file(&hook_default).unwrap();
        let seeded = seed(r#"{"theme":"dark"}"#);
        assert!(seeded.get("statusLine").is_none());
        assert_eq!(seeded["theme"], "dark");
    }

    #[test]
    fn claude_seed_quotes_hook_path_with_space_and_single_quote() {
        // Plain safe paths stay verbatim (existing behavior/tests unchanged).
        assert_eq!(
            shell_quote_hook_path("/opt/hooks/claude-statusline-hook.sh"),
            "/opt/hooks/claude-statusline-hook.sh"
        );
        assert_eq!(
            shell_quote_hook_path("/my hooks/it's-hook.sh"),
            "'/my hooks/it'\\''s-hook.sh'"
        );

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("ho's home");
        let hook_default = home.join(".local/share/codinghub/scripts/claude-statusline-hook.sh");
        fs::create_dir_all(hook_default.parent().unwrap()).unwrap();
        fs::write(&hook_default, "#!/bin/sh\n").unwrap();
        let host = tmp.path().join("host-settings.json");
        let account = tmp.path().join("account-settings.json");
        let raw_hook = hook_default.display().to_string();
        let quoted_hook = format!("'{}'", raw_hook.replace('\'', "'\\''"));

        // No existing statusLine: command is the safely quoted hook alone.
        fs::write(&host, r#"{"theme":"dark"}"#).unwrap();
        seed_claude_settings(&host, &account, &home).unwrap();
        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap();
        assert_eq!(seeded["statusLine"]["command"], quoted_hook);

        // Plain single-path command: quoted hook wraps via --chain.
        fs::write(
            &host,
            r#"{"statusLine":{"type":"command","command":"/opt/herdr/bin/statusline-tee.sh"}}"#,
        )
        .unwrap();
        let _ = fs::remove_file(&account);
        seed_claude_settings(&host, &account, &home).unwrap();
        let seeded: Value =
            serde_json::from_str(&fs::read_to_string(&account).unwrap()).unwrap();
        assert_eq!(
            seeded["statusLine"]["command"],
            format!("{quoted_hook} --chain /opt/herdr/bin/statusline-tee.sh")
        );
    }

    #[test]
    fn kimi_empty_sessions_stub_is_healed_into_symlink() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Kimi);
        let account_dir = tmp.path().join("account");
        // I-062 残留：空真实目录桩。
        fs::create_dir_all(account_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::write(host_dir.join("sessions/idx.jsonl"), "line\n").unwrap();

        ensure_account_dir_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir).unwrap();

        let sessions = account_dir.join("sessions");
        assert!(fs::symlink_metadata(&sessions).unwrap().file_type().is_symlink());
        assert_eq!(
            fs::read_to_string(sessions.join("idx.jsonl")).unwrap(),
            "line\n"
        );
    }

    #[test]
    fn kimi_manifest_falls_back_to_legacy_dot_kimi_host_dir() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let legacy = home.join(".kimi");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("kimi.json"), "{}").unwrap();
        let account_dir = tmp.path().join("account");
        let data_dir = tmp.path().join("data");

        ensure_account_dir_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir).unwrap();

        let linked = account_dir.join("kimi.json");
        assert!(fs::symlink_metadata(&linked).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&linked).unwrap(), "{}");
    }

    #[test]
    fn resolve_account_dir_host_default_explicit_and_legacy() {
        let home = PathBuf::from("/tmp/fake-home");
        let host_default = payload_with_account_dir(HOST_DEFAULT_DIR_SENTINEL);
        let (dir, is_default) = resolve_account_dir(AgentKind::Claude, &host_default, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, home.join(".claude"));
        assert!(is_default);

        let explicit = payload_with_account_dir("/data/accounts/claude/acct-1");
        let (dir, is_default) = resolve_account_dir(AgentKind::Claude, &explicit, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, PathBuf::from("/data/accounts/claude/acct-1"));
        assert!(!is_default);

        let legacy = payload_with_account_dir("   ");
        assert!(resolve_account_dir(AgentKind::Kimi, &legacy, &home).is_none());

        // Antigravity 委托既有解析（无 AGY_ACCOUNT_HOME → 明确拒止）。
        let mut agy_payload = payload_with_account_dir(HOST_DEFAULT_DIR_SENTINEL);
        agy_payload
            .extra_env
            .insert("AGY_ACCOUNT_HOME".to_string(), HOST_DEFAULT_DIR_SENTINEL.to_string());
        let (dir, is_default) = resolve_account_dir(AgentKind::Antigravity, &agy_payload, &home)
            .unwrap()
            .unwrap();
        assert_eq!(dir, home);
        assert!(is_default);
    }

    #[test]
    fn build_launch_env_and_login_command_are_native_cli() {
        let data_dir = PathBuf::from("/data");
        let target = PathBuf::from("/data/accounts/claude/acct-1");

        let claude_env = build_account_launch_env(AgentKind::Claude, &target, false, &data_dir);
        assert!(claude_env.contains(&("CLAUDE_CONFIG_DIR".to_string(), target.display().to_string())));
        assert!(claude_env.contains(&("CLAUDE_SHIM_BYPASS".to_string(), "1".to_string())));
        assert!(claude_env.contains(&("CLAUDE_CODE_DISABLE_AGENT_VIEW".to_string(), "1".to_string())));

        let host_env = build_account_launch_env(AgentKind::Claude, &target, true, &data_dir);
        assert!(!host_env.iter().any(|(k, _)| k == "CLAUDE_CONFIG_DIR"));
        assert!(host_env.iter().any(|(k, _)| k == "CLAUDE_SHIM_BYPASS"));

        let cmd = build_account_login_command(AgentKind::Claude, &target, false, &data_dir).unwrap();
        assert_eq!(
            cmd,
            "CLAUDE_CONFIG_DIR=/data/accounts/claude/acct-1 CLAUDE_SHIM_BYPASS=1 CLAUDE_CODE_DISABLE_AGENT_VIEW=1 claude"
        );
        let spaced = build_account_login_command(
            AgentKind::Claude,
            &PathBuf::from("/data/my account"),
            false,
            &data_dir,
        )
        .unwrap();
        assert_eq!(
            spaced,
            "CLAUDE_CONFIG_DIR='/data/my account' CLAUDE_SHIM_BYPASS=1 CLAUDE_CODE_DISABLE_AGENT_VIEW=1 claude"
        );
        let host_cmd = build_account_login_command(AgentKind::Grok, &target, true, &data_dir).unwrap();
        assert_eq!(host_cmd, "GROK_SHIM_BYPASS=1 grok");

        // 单引号路径正确转义。
        let quoted = build_account_login_command(AgentKind::Codex, &PathBuf::from("/we'ird"), false, &data_dir).unwrap();
        assert!(quoted.contains("CODEX_HOME='/we'\"'\"'ird'"));
        assert!(build_account_login_command(AgentKind::Gemini, &target, false, &data_dir).is_none());
    }

    #[test]
    fn import_host_isolated_auth_copies_claude_creds_sanitized_0600() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        let account_dir = tmp.path().join("account");
        fs::write(host_dir.join(".credentials.json"), "{\"cred\":1}").unwrap();
        fs::write(
            host_dir.join(".claude.json"),
            r#"{"userID":"host-id","oauthAccount":{"email":"a@b.c"},"theme":"dark"}"#,
        )
        .unwrap();

        import_host_isolated_auth(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();

        let creds = fs::read_to_string(account_dir.join(".credentials.json")).unwrap();
        assert_eq!(creds, "{\"cred\":1}");
        let mode = fs::metadata(account_dir.join(".credentials.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let imported: Value =
            serde_json::from_str(&fs::read_to_string(account_dir.join(".claude.json")).unwrap())
                .unwrap();
        assert!(imported.get("userID").is_none());
        assert!(imported.get("oauthAccount").is_none());
        assert_eq!(imported["theme"], "dark");
        let json_mode = fs::metadata(account_dir.join(".claude.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(json_mode, 0o600);
    }

    #[test]
    fn import_host_isolated_auth_copies_codex_and_kimi_files() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, codex_host) = setup_host_with_entries(&tmp, AgentKind::Codex);
        let account_dir = tmp.path().join("account");
        fs::write(codex_host.join("auth.json"), "{\"tok\":1}").unwrap();
        import_host_isolated_auth(AgentKind::Codex, &account_dir, &home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(account_dir.join("auth.json")).unwrap(),
            "{\"tok\":1}"
        );

        let kimi_home = tmp.path().join("kimi-home");
        let kimi_host = kimi_home.join(".kimi-code/credentials");
        fs::create_dir_all(&kimi_host).unwrap();
        fs::write(kimi_host.join("kimi-code.json"), "{\"rt\":2}").unwrap();
        fs::write(kimi_host.join("../device_id"), "dev").unwrap();
        let kimi_account = tmp.path().join("kimi-account");
        import_host_isolated_auth(AgentKind::Kimi, &kimi_account, &kimi_home, &data_dir).unwrap();
        assert_eq!(
            fs::read_to_string(kimi_account.join("credentials/kimi-code.json")).unwrap(),
            "{\"rt\":2}"
        );
        assert_eq!(
            fs::read_to_string(kimi_account.join("device_id")).unwrap(),
            "dev"
        );
    }

    // ---------------- D-021（stage 073 S1）：共享 API 副本与宿主残留原语 ----------------

    fn file_stamp(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
        let bytes = fs::read(path).unwrap_or_default();
        let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
        (bytes, mtime)
    }

    #[test]
    fn uses_shared_api_replica_matches_d021_contract() {
        for agent in [
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Kimi,
            AgentKind::Grok,
        ] {
            assert!(
                uses_shared_api_replica(agent, AuthKind::ApiKey),
                "{} ApiKey card must use the shared api replica",
                agent.as_str()
            );
            assert!(!uses_shared_api_replica(agent, AuthKind::OAuth));
            assert!(!uses_shared_api_replica(agent, AuthKind::LiveSnapshot));
        }
        // Antigravity 保持纯 OAuth，禁 API 注入。
        assert!(!uses_shared_api_replica(AgentKind::Antigravity, AuthKind::ApiKey));
        // 非零拷贝平台一律 false。
        assert!(!uses_shared_api_replica(AgentKind::Gemini, AuthKind::ApiKey));
        assert!(!uses_shared_api_replica(AgentKind::Pi, AuthKind::ApiKey));
    }

    #[test]
    fn inspect_and_clean_codex_host_api_remnants_preserves_user_prefs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // 纯第三方 API 残留：OPENAI_API_KEY auth.json + 自定义 provider config.toml + 模型目录。
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"OPENAI_API_KEY": "test-key-073"}"#,
        )
        .unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"custom\"\nmodel_catalog_json = \"agent-panel-model-catalog.json\"\nsandbox_mode = \"workspace-write\"\napproval_policy = \"on-request\"\n\n[projects.\"/tmp/demo\"]\ntrust_level = \"trusted\"\n\n[model_providers.custom]\nname = \"custom\"\nbase_url = \"https://relay.example.com/v1\"\nwire_api = \"responses\"\nrequires_openai_auth = false\nexperimental_bearer_token = \"test-key-073\"\n\n[mcp_servers.notes]\ncommand = \"mcp-notes\"\n",
        )
        .unwrap();
        fs::write(codex_dir.join("agent-panel-model-catalog.json"), "{\"models\":[]}").unwrap();

        let remnants = inspect_host_api_remnants(AgentKind::Codex, &home);
        assert_eq!(
            remnants,
            vec![
                "auth.json".to_string(),
                "config.toml".to_string(),
                "agent-panel-model-catalog.json".to_string()
            ]
        );

        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, remnants);
        let record = cleanup.backup_record.expect("backup must exist");
        assert_eq!(record.reason, "clean_host_api_remnants");
        assert_eq!(
            record.files,
            vec![
                ".codex/auth.json".to_string(),
                ".codex/config.toml".to_string(),
                ".codex/agent-panel-model-catalog.json".to_string()
            ]
        );
        // 备份内容可追溯（落盘文件存在，保持相对路径结构）。
        let backup_root = PathBuf::from(&record.backup_dir);
        assert!(backup_root.join(".codex/auth.json").is_file());
        assert!(backup_root.join(".codex/config.toml").is_file());
        assert!(backup_root.join(".codex/agent-panel-model-catalog.json").is_file());

        // 纯 API 残留全清；用户非 API 偏好 100% 保留。
        assert!(!codex_dir.join("auth.json").exists());
        assert!(!codex_dir.join("agent-panel-model-catalog.json").exists());
        let toml_after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("sandbox_mode = \"workspace-write\""));
        assert!(toml_after.contains("approval_policy = \"on-request\""));
        assert!(toml_after.contains("[projects.\"/tmp/demo\"]"));
        assert!(toml_after.contains("[mcp_servers.notes]"));
        assert!(!toml_after.contains("model_provider"));
        assert!(!toml_after.contains("model_catalog_json"));
        assert!(!toml_after.contains("requires_openai_auth"));
        assert!(!toml_after.contains("experimental_bearer_token"));
        assert!(!toml_after.contains("relay.example.com"));
        assert!(!toml_after.contains("model_providers"));
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn codex_host_real_oauth_auth_json_is_never_deleted() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // 反例：auth.json 同时含官方 OAuth tokens 与残留 key 字段 → 绝不删。
        let oauth_auth = r#"{
            "OPENAI_API_KEY": "test-key-073",
            "auth_mode": "chatgpt",
            "tokens": {"access_token": "oauth-token-stub", "refresh_token": "rt-stub"}
        }"#;
        fs::write(codex_dir.join("auth.json"), oauth_auth).unwrap();
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"custom\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example.com/v1\"\nrequires_openai_auth = false\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            vec!["config.toml".to_string()]
        );
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["config.toml".to_string()]);
        let (bytes_after, _) = file_stamp(&codex_dir.join("auth.json"));
        assert_eq!(
            String::from_utf8(bytes_after).unwrap(),
            fs::read_to_string(codex_dir.join("auth.json")).unwrap()
        );
        assert!(codex_dir.join("auth.json").is_file());
        // 仅 model_provider 指向 openai（官方）时不算残留。
        fs::write(
            codex_dir.join("config.toml"),
            "model_provider = \"openai\"\nsandbox_mode = \"read-only\"\n",
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Codex, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn inspect_and_clean_claude_host_api_remnants_keeps_credentials_and_prefs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_API_KEY": "test-key-073",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "OTHER_VAR": "keep"
                },
                "permissions": {"allow": ["Bash(ls:*)"]},
                "statusLine": {"type": "command", "command": "hook.sh"}
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        for key in HOST_CLAUDE_THIRD_PARTY_ENV_KEYS {
            assert!(cleaned["env"].get(*key).is_none(), "key {key} must go");
        }
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        assert_eq!(cleaned["permissions"]["allow"][0], "Bash(ls:*)");
        assert_eq!(cleaned["statusLine"]["command"], "hook.sh");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")).0, creds_before.0);
        assert_eq!(file_stamp(&home.join(".claude.json")).0, claude_json_before.0);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
        // 官方 OAuth settings（无第三方键）不残留。
        fs::write(claude_dir.join("settings.json"), r#"{"env":{"OTHER":"v"}}"#).unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_subagent_only_keys_are_not_host_api_remnants() {
        // I-195 验收 1：只有子代理三键 → 无残留提示，清理零触碰。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        fs::write(
            &settings_path,
            r#"{
                "env": {
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                }
            }"#,
        )
        .unwrap();
        let before = file_stamp(&settings_path);

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );

        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert!(cleanup.cleaned_files.is_empty());
        assert!(cleanup.backup_record.is_none());
        // 零备份、零触碰：字节与 mtime 均不变。
        assert_eq!(file_stamp(&settings_path), before);
        assert!(!data_dir.exists());
    }

    #[test]
    fn claude_official_subagent_model_survives_third_party_cleanup() {
        // I-195 验收 2：第三方键 + 官方子代理模型 → 提示、清理后子代理三键保留。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_API_KEY": "test-key-195",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "claude-haiku-5-5[1m]",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                },
                "permissions": {"allow": ["Bash(ls:*)"]}
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(cleaned["env"].get("ANTHROPIC_API_KEY").is_none());
        assert!(cleaned["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL"], "claude-haiku-5-5[1m]");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "high");
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        assert_eq!(cleaned["permissions"]["allow"][0], "Bash(ls:*)");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")), creds_before);
        assert_eq!(file_stamp(&home.join(".claude.json")), claude_json_before);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_non_official_subagent_model_removed_but_force_and_effort_kept() {
        // I-195 验收 3：第三方键 + 非官方子代理模型 → 提示、清理后模型被删，
        // `_FORCE` / `_EFFORT` 保留。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join(".credentials.json"), "{\"oauth\":true}").unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"host-id"}"#).unwrap();
        fs::write(
            claude_dir.join("settings.json"),
            r#"{
                "env": {
                    "ANTHROPIC_AUTH_TOKEN": "test-token-195",
                    "ANTHROPIC_BASE_URL": "https://relay.example.com",
                    "CLAUDE_CODE_SUBAGENT_MODEL": "glm-4.7",
                    "CLAUDE_CODE_SUBAGENT_MODEL_FORCE": "1",
                    "CLAUDE_CODE_SUBAGENT_EFFORT": "high",
                    "OTHER_VAR": "keep"
                }
            }"#,
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            vec!["settings.json".to_string()]
        );
        let creds_before = file_stamp(&claude_dir.join(".credentials.json"));
        let claude_json_before = file_stamp(&home.join(".claude.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Claude, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["settings.json".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let cleaned: Value =
            serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
                .unwrap();
        assert!(cleaned["env"].get("ANTHROPIC_AUTH_TOKEN").is_none());
        assert!(cleaned["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert!(cleaned["env"].get("CLAUDE_CODE_SUBAGENT_MODEL").is_none());
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(cleaned["env"]["CLAUDE_CODE_SUBAGENT_EFFORT"], "high");
        assert_eq!(cleaned["env"]["OTHER_VAR"], "keep");
        // 凭据与身份 JSON 绝对只读不碰（字节级一致）。
        assert_eq!(file_stamp(&claude_dir.join(".credentials.json")), creds_before);
        assert_eq!(file_stamp(&home.join(".claude.json")), claude_json_before);
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Claude, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn claude_subagent_official_model_detection_matches_aliases_and_suffixes() {
        // I-195：官方模型判定（大小写无关、trim、可选 [1m] 后缀）。
        for official in [
            "claude-haiku-5-5",
            "claude-sonnet-4-5[1m]",
            "Claude-Opus-5-5[1M]",
            "  sonnet [1m]  ",
            "Opus",
            "HAIKU",
            "fable[1m]",
            "default",
            "opusplan[1M]",
        ] {
            assert!(
                claude_subagent_model_is_official(official),
                "{official:?} must be official"
            );
        }
        for third_party in [
            "glm-4.7",
            "gpt-5",
            "anthropic/claude-sonnet-4-5",
            "sonnet-4",
            "claude",
            "",
            "   ",
        ] {
            assert!(
                !claude_subagent_model_is_official(third_party),
                "{third_party:?} must not be official"
            );
        }
    }

    #[test]
    fn inspect_and_clean_kimi_host_api_remnants_keeps_managed_and_credentials() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        // 优先 ~/.kimi-code。
        let kimi_dir = home.join(".kimi-code");
        fs::create_dir_all(kimi_dir.join("credentials")).unwrap();
        fs::write(
            kimi_dir.join("credentials/kimi-code.json"),
            r#"{"access_token":"oauth-stub"}"#,
        )
        .unwrap();
        fs::write(
            kimi_dir.join("config.toml"),
            "default_model = \"relay/glm\"\n\n[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"https://api.kimi.com/coding/v1\"\n\n[providers.relay]\ntype = \"openai_legacy\"\nbase_url = \"https://relay.example.com/v1\"\napi_key = \"test-key-073\"\n\n[models.\"relay/glm\"]\nprovider = \"relay\"\nmodel = \"glm\"\n\n[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\n\n[services.kimi_code]\nendpoint = \"https://api.kimi.com\"\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            vec!["config.toml".to_string()]
        );
        let creds_before = file_stamp(&kimi_dir.join("credentials/kimi-code.json"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Kimi, &home, &data_dir).unwrap();
        assert_eq!(cleanup.cleaned_files, vec!["config.toml".to_string()]);
        assert!(cleanup.backup_record.is_some());

        let toml_after = fs::read_to_string(kimi_dir.join("config.toml")).unwrap();
        assert!(toml_after.contains("managed:kimi-code"));
        assert!(toml_after.contains("[services.kimi_code]"));
        assert!(toml_after.contains("[models.\"kimi-code/k3\"]"));
        assert!(!toml_after.contains("relay.example.com"));
        assert!(!toml_after.contains("test-key-073"));
        assert!(!toml_after.contains("default_model"));
        assert!(!toml_after.contains("relay/glm"));
        // 官方 OAuth 凭据绝对只读不碰。
        assert_eq!(
            file_stamp(&kimi_dir.join("credentials/kimi-code.json")).0,
            creds_before.0
        );
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            Vec::<String>::new()
        );
    }

    #[test]
    fn kimi_host_dir_falls_back_to_legacy_dot_kimi() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let legacy = home.join(".kimi");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("config.toml"),
            "[providers.third]\nbase_url = \"https://relay.example.com/v1\"\napi_key = \"test-key-073\"\n",
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Kimi, &home),
            vec!["config.toml".to_string()]
        );
    }

    #[test]
    fn inspect_and_clean_grok_host_api_remnants_and_oauth_protection() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let grok_dir = home.join(".grok");
        fs::create_dir_all(&grok_dir).unwrap();
        fs::write(
            grok_dir.join("auth.json"),
            r#"{"api_key": "test-key-073", "xai_api_key": "test-key-073"}"#,
        )
        .unwrap();
        fs::write(
            grok_dir.join("config.toml"),
            "base_url = \"https://relay.example.com/v1\"\nmodel = \"grok-4\"\n\n[model_providers.custom]\nbase_url = \"https://relay.example.com/v1\"\nenv_key = \"XAI_API_KEY\"\n",
        )
        .unwrap();

        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            vec!["auth.json".to_string(), "config.toml".to_string()]
        );
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Grok, &home, &data_dir).unwrap();
        assert_eq!(
            cleanup.cleaned_files,
            vec!["auth.json".to_string(), "config.toml".to_string()]
        );
        assert!(!grok_dir.join("auth.json").exists());
        let toml_after = fs::read_to_string(grok_dir.join("config.toml")).unwrap();
        assert!(!toml_after.contains("relay.example.com"));
        assert!(toml_after.contains("model = \"grok-4\""));
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            Vec::<String>::new()
        );

        // OAuth 保护反例：含 access_token 的 auth.json 绝不删。
        fs::write(
            grok_dir.join("auth.json"),
            r#"{"api_key": "test-key-073", "access_token": "oauth-stub", "refresh_token": "rt-stub"}"#,
        )
        .unwrap();
        assert_eq!(
            inspect_host_api_remnants(AgentKind::Grok, &home),
            Vec::<String>::new()
        );
        let cleanup2 =
            clean_host_api_remnants_with_backup(AgentKind::Grok, &home, &data_dir).unwrap();
        assert!(cleanup2.cleaned_files.is_empty());
        assert!(cleanup2.backup_record.is_none());
        assert!(grok_dir.join("auth.json").is_file());
    }

    #[test]
    fn inspect_antigravity_and_others_return_empty_and_clean_is_noop() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
        fs::write(
            home.join(".gemini/antigravity-cli/antigravity-oauth-token"),
            "oauth",
        )
        .unwrap();
        for agent in [AgentKind::Antigravity, AgentKind::Gemini, AgentKind::Pi] {
            assert!(inspect_host_api_remnants(agent, &home).is_empty());
            let cleanup =
                clean_host_api_remnants_with_backup(agent, &home, &data_dir).unwrap();
            assert!(cleanup.cleaned_files.is_empty());
            assert!(cleanup.backup_record.is_none());
        }
        // 零备份：backups/ 目录不产生 agent 子目录（零残留时甚至不创建）。
        let backups = data_dir.join("backups");
        assert!(
            !backups.exists()
                || fs::read_dir(&backups)
                    .unwrap()
                    .next()
                    .is_none(),
            "no agent backup dirs expected"
        );
    }

    #[test]
    fn clean_without_remnants_touches_existing_files_zero() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"oauth-stub"},"auth_mode":"chatgpt"}"#,
        )
        .unwrap();
        fs::write(codex_dir.join("config.toml"), "sandbox_mode = \"read-only\"\n").unwrap();
        let auth_before = file_stamp(&codex_dir.join("auth.json"));
        let config_before = file_stamp(&codex_dir.join("config.toml"));
        let data_dir = tmp.path().join("data");
        let cleanup =
            clean_host_api_remnants_with_backup(AgentKind::Codex, &home, &data_dir).unwrap();
        assert!(cleanup.cleaned_files.is_empty());
        assert!(cleanup.backup_record.is_none());
        assert_eq!(file_stamp(&codex_dir.join("auth.json")), auth_before);
        assert_eq!(file_stamp(&codex_dir.join("config.toml")), config_before);
    }

    fn assert_no_symlinks_into(root: &Path, host_dir: &Path) {
        let host_canonical = fs::canonicalize(host_dir).unwrap();
        fn walk(root: &Path, out: &mut Vec<PathBuf>) {
            let Ok(entries) = fs::read_dir(root) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    out.push(path);
                } else if meta.is_dir() {
                    walk(&path, out);
                }
            }
        }
        let mut links = Vec::new();
        walk(root, &mut links);
        for link in links {
            let target = fs::read_link(&link).unwrap();
            let resolved = if target.is_absolute() {
                target
            } else {
                link.parent().unwrap().join(target)
            };
            let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
            assert!(
                !canonical.starts_with(&host_canonical),
                "symlink {} must not point into host {}",
                link.display(),
                host_dir.display()
            );
        }
    }

    /// Stage-094 (S4a)：Claude 零拷贝副号卡完整副本骨架 —— 从旧浅软链目录
    /// 升级：会话数据建空、配置实体复制、核心凭据只摘软链、seed settings 剥离
    /// 第三方 env、宿主数据零改动。
    #[test]
    fn full_copy_account_dir_claude_materializes_config_and_empties_sessions() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Claude);
        fs::create_dir_all(host_dir.join("projects").join("p1")).unwrap();
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("session-env")).unwrap();
        fs::create_dir_all(host_dir.join("file-history")).unwrap();
        fs::create_dir_all(host_dir.join("todos")).unwrap();
        fs::create_dir_all(host_dir.join("shell-snapshots")).unwrap();
        fs::create_dir_all(host_dir.join("skills")).unwrap();
        fs::create_dir_all(host_dir.join("agents")).unwrap();
        fs::create_dir_all(host_dir.join("plugins")).unwrap();
        fs::create_dir_all(host_dir.join("herdr-statusline")).unwrap();
        fs::write(host_dir.join("projects").join("p1").join("s1.jsonl"), "{}\n").unwrap();
        fs::write(host_dir.join("sessions").join("123.json"), "{}").unwrap();
        fs::write(host_dir.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_dir.join("CLAUDE.md"), "# host rules\n").unwrap();
        fs::write(host_dir.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_dir.join("agents").join("a.md"), "agent-body\n").unwrap();
        fs::write(host_dir.join("plugins").join("p.json"), "{}").unwrap();
        fs::write(
            host_dir.join("herdr-statusline").join("hook.sh"),
            "#!/bin/sh\n",
        )
        .unwrap();
        fs::write(
            host_dir.join("settings.json"),
            r#"{"theme":"dark","env":{"ANTHROPIC_BASE_URL":"https://third-party.example","KEEP":"yes"}}"#,
        )
        .unwrap();
        fs::write(
            host_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#,
        )
        .unwrap();

        let account_dir = data_dir.join("accounts").join("claude").join("account-abcd1234");
        // 先跑旧浅软链骨架，模拟真实升级场景。
        ensure_account_dir_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir).unwrap();
        #[cfg(unix)]
        assert!(fs::symlink_metadata(account_dir.join("projects"))
            .unwrap()
            .file_type()
            .is_symlink());

        ensure_account_dir_full_copy_skeleton(AgentKind::Claude, &account_dir, &home, &data_dir)
            .unwrap();

        for item in [
            "projects",
            "sessions",
            "session-env",
            "file-history",
            "todos",
            "shell-snapshots",
        ] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        assert_eq!(
            fs::read_to_string(account_dir.join("CLAUDE.md")).unwrap(),
            "# host rules\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("a.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("plugins").join("p.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("herdr-statusline").join("hook.sh")).unwrap(),
            "#!/bin/sh\n"
        );

        // 核心凭据绝不复制/软链；settings 种子真实且剥离第三方 env。
        assert!(fs::symlink_metadata(account_dir.join(".credentials.json")).is_err());
        assert!(fs::symlink_metadata(account_dir.join(".claude.json")).is_err());
        let settings: Value = serde_json::from_str(
            &fs::read_to_string(account_dir.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(settings["theme"], "dark");
        assert!(settings["env"].get("ANTHROPIC_BASE_URL").is_none());
        assert_eq!(settings["env"]["KEEP"], "yes");

        assert_no_symlinks_into(&account_dir, &host_dir);
        // 宿主数据零改动。
        assert_eq!(
            fs::read_to_string(host_dir.join(".credentials.json")).unwrap(),
            r#"{"claudeAiOauth":{"accessToken":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("projects").join("p1").join("s1.jsonl")).unwrap(),
            "{}\n"
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("history.jsonl")).unwrap(),
            "host-history\n"
        );
    }

    /// Stage-094 (S4a)：Codex 零拷贝副号卡完整副本骨架 —— 会话数据建空、
    /// 配置实体复制、auth.json 绝不落副本、config.toml 一次性真实种子。
    #[test]
    fn full_copy_account_dir_codex_materializes_config_and_empties_sessions() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Codex);
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::create_dir_all(host_dir.join("sqlite")).unwrap();
        fs::create_dir_all(host_dir.join("shell_snapshots")).unwrap();
        fs::create_dir_all(host_dir.join("rules")).unwrap();
        fs::create_dir_all(host_dir.join("skills")).unwrap();
        fs::create_dir_all(host_dir.join("agents")).unwrap();
        fs::write(host_dir.join("sessions").join("rollout-1.jsonl"), "{}\n").unwrap();
        fs::write(host_dir.join("sqlite").join("state.db"), b"db").unwrap();
        fs::write(host_dir.join("history.jsonl"), "host-history\n").unwrap();
        fs::write(host_dir.join("AGENTS.md"), "# host agents\n").unwrap();
        fs::write(host_dir.join("rules").join("rule-a.md"), "rule-body\n").unwrap();
        fs::write(host_dir.join("skills").join("SKILL.md"), "skill-body\n").unwrap();
        fs::write(host_dir.join("agents").join("agent.md"), "agent-body\n").unwrap();
        fs::write(host_dir.join("hooks.json"), "{\"hook\":1}").unwrap();
        fs::write(
            host_dir.join("auth.json"),
            r#"{"tokens":{"access_token":"host-secret"}}"#,
        )
        .unwrap();
        fs::write(host_dir.join("config.toml"), "model = \"host-model\"\n").unwrap();

        let account_dir = data_dir.join("accounts").join("codex").join("account-abcd1234");
        ensure_account_dir_skeleton(AgentKind::Codex, &account_dir, &home, &data_dir).unwrap();
        ensure_account_dir_full_copy_skeleton(AgentKind::Codex, &account_dir, &home, &data_dir)
            .unwrap();

        for item in ["sessions", "sqlite", "shell_snapshots"] {
            let path = account_dir.join(item);
            let meta = fs::symlink_metadata(&path).unwrap();
            assert!(meta.is_dir() && !meta.file_type().is_symlink(), "{item} must be real");
            assert_eq!(fs::read_dir(&path).unwrap().count(), 0, "{item} must be empty");
        }
        let history = account_dir.join("history.jsonl");
        let hist_meta = fs::symlink_metadata(&history).unwrap();
        assert!(hist_meta.is_file() && !hist_meta.file_type().is_symlink());
        assert_eq!(fs::metadata(&history).unwrap().len(), 0);

        assert_eq!(
            fs::read_to_string(account_dir.join("AGENTS.md")).unwrap(),
            "# host agents\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("rules").join("rule-a.md")).unwrap(),
            "rule-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("skills").join("SKILL.md")).unwrap(),
            "skill-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("agents").join("agent.md")).unwrap(),
            "agent-body\n"
        );
        assert_eq!(
            fs::read_to_string(account_dir.join("hooks.json")).unwrap(),
            "{\"hook\":1}"
        );
        assert!(fs::symlink_metadata(account_dir.join("auth.json")).is_err());
        let config = account_dir.join("config.toml");
        let config_meta = fs::symlink_metadata(&config).unwrap();
        assert!(config_meta.is_file() && !config_meta.file_type().is_symlink());
        assert_eq!(fs::read_to_string(&config).unwrap(), "model = \"host-model\"\n");

        assert_no_symlinks_into(&account_dir, &host_dir);
        assert_eq!(
            fs::read_to_string(host_dir.join("auth.json")).unwrap(),
            r#"{"tokens":{"access_token":"host-secret"}}"#
        );
        assert_eq!(
            fs::read_to_string(host_dir.join("sessions").join("rollout-1.jsonl")).unwrap(),
            "{}\n"
        );
    }

    /// Stage-094 (S4a)：非 Claude/Codex 平台退回原浅软链骨架（零变化），且
    /// 祖先/嵌套安全守卫与旧骨架一致。
    #[test]
    fn full_copy_account_dir_falls_back_for_other_agents_and_keeps_guards() {
        let tmp = tempdir().unwrap();
        let (home, data_dir, host_dir) = setup_host_with_entries(&tmp, AgentKind::Kimi);
        fs::create_dir_all(host_dir.join("sessions")).unwrap();
        fs::write(host_dir.join("sessions").join("s.json"), "{}").unwrap();
        let account_dir = data_dir.join("accounts").join("kimi").join("account-abcd1234");
        ensure_account_dir_full_copy_skeleton(AgentKind::Kimi, &account_dir, &home, &data_dir)
            .unwrap();
        #[cfg(unix)]
        assert!(fs::symlink_metadata(account_dir.join("sessions"))
            .unwrap()
            .file_type()
            .is_symlink());

        // 祖先目录与宿主目录内部嵌套仍被拒绝。
        let err = ensure_account_dir_full_copy_skeleton(
            AgentKind::Claude,
            tmp.path(),
            &home,
            &data_dir,
        )
        .expect_err("ancestor of user home must be rejected");
        assert!(err.to_string().contains("ancestor"), "got: {err}");
        let nested = home.join(".claude").join("nested-account");
        let err = ensure_account_dir_full_copy_skeleton(
            AgentKind::Claude,
            &nested,
            &home,
            &data_dir,
        )
        .expect_err("account dir inside host dir must be rejected");
        assert!(err.to_string().contains("nested"), "got: {err}");
    }
}
