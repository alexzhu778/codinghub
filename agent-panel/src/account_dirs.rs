//! D-017：五平台（antigravity / claude / codex / kimi / grok）统一声明式
//! 零拷贝账号目录引擎。每平台一份落盘可热更新清单 JSON
//! （`<data_dir>/account-manifests/<agent>.json`），三层顶层软链算法仅扫
//! 宿主目录第一层、绝不递归：isolated（绝不软链，摘旧残留软链）→
//! shared（建软链）→ 其余未知条目（命中 protect_tokens 留隔离，否则自动共享）。

//! （S2/S3 将接线 quota / api / providers 调用方；接线前以 allow(dead_code)
//! 保持零新增 warning，范式同 `agy_quota_daemon.rs`。）
#![allow(dead_code)]

use crate::backup::atomic_write_file;
use crate::models::{AgentKind, SecretPayload};
use crate::providers::{antigravity, symlink_if_target_exists};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
            let hook = hook_path.display().to_string();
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
}
