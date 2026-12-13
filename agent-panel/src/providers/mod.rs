pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod copilot;
pub mod devin;
pub mod gemini;
pub mod grok;
pub mod kimi;
pub mod muse;
pub mod omp;
pub mod opencode;
pub mod pi;
pub mod zcode;

use crate::backup::atomic_write_file;
use crate::models::{AgentKind, ProfileCheckResult, ProfileRuntimeSettings, SecretPayload};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD}, Engine};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Stage-094 (S4a): card tag that switches an instance into the full-copy test
/// layout (materialized config, empty session data, no host symlinks). Single
/// source of truth for the tag string; `api/instances.rs` matches cards against it.
pub const TEST_FULL_COPY_TAG: &str = "test-full-copy";

/// Stage-094 (S4a): layout switch for isolated-dir preparation.
/// `full_copy == false` keeps the legacy shallow-symlink layout byte-identical;
/// `full_copy == true` materializes config while session data starts empty.
/// Constructed by `api/instances.rs` from the card tags.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IsolatedDirOptions {
    pub full_copy: bool,
}

/// T582/I-305：默认运行设置补丁掩码——`Some(mask)` 时各家写盘函数只写
/// 掩码为 `true` 的字段（值为 `null` 的已提交字段同样为 `true`，表示清除）；
/// `None`（挂在 [`RuntimeApplyContext::field_mask`] 上）= 全部字段，现有
/// 单卡全量写调用方零变化。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeFieldMask {
    pub default_model: bool,
    pub default_thinking_level: bool,
    pub subagent_model: bool,
    pub subagent_thinking_level: bool,
    pub auto_compact_enabled: bool,
    pub auto_compact_trigger_tokens: bool,
    pub model_thinking_levels: bool,
    pub enabled_models: bool,
    pub auto_compact_keep_recent_tokens: bool,
    pub model_compact_overrides: bool,
    pub auto_compact_trigger_expr: bool,
    pub model_keep_recent_overrides: bool,
    pub subagent_model_force: bool,
}

impl RuntimeFieldMask {
    /// 全部字段为假（空补丁）。
    pub fn none() -> Self {
        Self::default()
    }

    /// 全部字段为真（与 `None` 语义等价，但形态显式）。
    #[allow(dead_code)]
    pub fn all() -> Self {
        Self {
            default_model: true,
            default_thinking_level: true,
            subagent_model: true,
            subagent_thinking_level: true,
            auto_compact_enabled: true,
            auto_compact_trigger_tokens: true,
            model_thinking_levels: true,
            enabled_models: true,
            auto_compact_keep_recent_tokens: true,
            model_compact_overrides: true,
            auto_compact_trigger_expr: true,
            model_keep_recent_overrides: true,
            subagent_model_force: true,
        }
    }

    pub fn any(&self) -> bool {
        self.default_model
            || self.default_thinking_level
            || self.subagent_model
            || self.subagent_thinking_level
            || self.auto_compact_enabled
            || self.auto_compact_trigger_tokens
            || self.model_thinking_levels
            || self.enabled_models
            || self.auto_compact_keep_recent_tokens
            || self.model_compact_overrides
            || self.auto_compact_trigger_expr
            || self.model_keep_recent_overrides
            || self.subagent_model_force
    }
}

/// Non-secret context passed to runtime-settings application (never carries credentials).
/// Callers arrive with stage-026 S2 (`apply_runtime_settings_only` / isolated-dir wiring).
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct RuntimeApplyContext {
    /// Whether the profile drives a third-party API preset instead of official auth.
    pub is_third_party_api: bool,
    /// Selected third-party provider preset id, when applicable.
    pub provider_id: Option<String>,
    /// Model ID -> context window tokens, so Pi/OpenCode can auto-derive
    /// `reserveTokens` caps from the configured trigger limit.
    pub model_windows: HashMap<String, u64>,
    /// Stage-088 (C158): agy "base + level -> official display name" map, e.g.
    /// `"gemini-4-neon::high" => "Gemini 4 Neon (High)"` or
    /// `"gemini-pro-orchestrator-neon" => "Orchestrator (Neon)"`.
    /// Keys are always normalized through [`agy_label_lookup_key`].
    pub agy_model_labels: HashMap<String, String>,
    /// Stage-088 (C158): whether the `pi-subagents` extension is installed.
    /// `Some(true)` installed, `Some(false)` missing, `None` not probed.
    pub pi_subagents_installed: Option<bool>,
    /// T582/I-305：补丁字段掩码。`None` = 全部字段（既有全量写语义不变）；
    /// `Some(mask)` = 只写掩码命中的字段段，未命中的磁盘槽位逐字保留。
    pub field_mask: Option<RuntimeFieldMask>,
}

impl RuntimeApplyContext {
    /// 是否存在显式补丁掩码（区别于「全量写」旧通道）。
    pub fn has_field_mask(&self) -> bool {
        self.field_mask.is_some()
    }

    pub fn allows_default_model(&self) -> bool {
        self.field_mask.map_or(true, |m| m.default_model)
    }
    pub fn allows_default_thinking_level(&self) -> bool {
        self.field_mask.map_or(true, |m| m.default_thinking_level)
    }
    pub fn allows_subagent_model(&self) -> bool {
        self.field_mask.map_or(true, |m| m.subagent_model)
    }
    pub fn allows_subagent_thinking_level(&self) -> bool {
        self.field_mask.map_or(true, |m| m.subagent_thinking_level)
    }
    pub fn allows_auto_compact_enabled(&self) -> bool {
        self.field_mask.map_or(true, |m| m.auto_compact_enabled)
    }
    pub fn allows_auto_compact_trigger_tokens(&self) -> bool {
        self.field_mask.map_or(true, |m| m.auto_compact_trigger_tokens)
    }
    pub fn allows_model_thinking_levels(&self) -> bool {
        self.field_mask.map_or(true, |m| m.model_thinking_levels)
    }
    pub fn allows_enabled_models(&self) -> bool {
        self.field_mask.map_or(true, |m| m.enabled_models)
    }
    pub fn allows_auto_compact_keep_recent_tokens(&self) -> bool {
        self.field_mask.map_or(true, |m| m.auto_compact_keep_recent_tokens)
    }
    pub fn allows_model_compact_overrides(&self) -> bool {
        self.field_mask.map_or(true, |m| m.model_compact_overrides)
    }
    pub fn allows_auto_compact_trigger_expr(&self) -> bool {
        self.field_mask.map_or(true, |m| m.auto_compact_trigger_expr)
    }
    pub fn allows_model_keep_recent_overrides(&self) -> bool {
        self.field_mask.map_or(true, |m| m.model_keep_recent_overrides)
    }
    #[allow(dead_code)]
    pub fn allows_subagent_model_force(&self) -> bool {
        self.field_mask.map_or(true, |m| m.subagent_model_force)
    }
}

impl RuntimeApplyContext {
    /// Stage-088 (C158): resolve the official agy display label for
    /// `base_id` + optional thinking `level`, case/whitespace insensitive.
    #[allow(dead_code)]
    pub fn resolve_agy_display_label(&self, base_id: &str, level: Option<&str>) -> Option<&str> {
        self.agy_model_labels
            .get(&agy_label_lookup_key(base_id, level))
            .map(String::as_str)
    }
}

/// Stage-088 (C158): canonical lookup key for [`RuntimeApplyContext::agy_model_labels`].
/// Lowercases and trims both parts; non-empty levels yield `"{base}::{level}"`,
/// otherwise just `"{base}"`. Shared by S5 (write) and S9 (read) callers.
#[allow(dead_code)]
pub fn agy_label_lookup_key(base_id: &str, level: Option<&str>) -> String {
    let base = base_id.trim().to_lowercase();
    match level.map(str::trim).filter(|level| !level.is_empty()) {
        Some(level) => format!("{base}::{}", level.to_lowercase()),
        None => base,
    }
}

pub trait AgentProvider: Send + Sync {
    /// Capture live auth/config snapshot from `user_home`.
    fn capture_live(&self, user_home: &Path) -> Result<(SecretPayload, String)>;

    /// Paths under `user_home` that should be backed up before `apply_to_default`.
    fn backup_targets(&self, user_home: &Path) -> Vec<PathBuf>;

    /// Atomically merge/write `payload` into default config files under `user_home`.
    fn apply_to_default(&self, user_home: &Path, payload: &SecretPayload) -> Result<Vec<PathBuf>>;

    /// Prepare isolated directory `<instance_dir>` and return environment variables for `herdr-core`.
    fn prepare_isolated_dir(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
    ) -> Result<HashMap<String, String>>;

    /// Stage-094 (S4a): isolated-dir preparation with a layout switch.
    /// The default delegates to the legacy shallow-symlink path so every
    /// provider that has not opted into full copy keeps its behavior untouched.
    /// `api/instances.rs` calls this with options derived from the card tags.
    fn prepare_isolated_dir_with_options(
        &self,
        instance_dir: &Path,
        user_home: &Path,
        payload: &SecretPayload,
        _options: IsolatedDirOptions,
    ) -> Result<HashMap<String, String>> {
        self.prepare_isolated_dir(instance_dir, user_home, payload)
    }

    /// Detect live default auth state and return `(detected, masked_summary)`.
    fn detect_live_summary(&self, user_home: &Path) -> (bool, String);

    /// Validate credential integrity and token expiration without sending inference traffic.
    fn check_payload(&self, payload: &SecretPayload) -> ProfileCheckResult;

    /// Apply non-secret runtime settings to the default `user_home` config files.
    /// Must never touch credential files; returns the written paths.
    /// Wired by stage-026 S2 provider implementations; default keeps existing impls compiling.
    #[allow(dead_code)]
    fn apply_runtime_settings_only(
        &self,
        _user_home: &Path,
        _settings: &ProfileRuntimeSettings,
        _ctx: &RuntimeApplyContext,
    ) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    /// Apply non-secret runtime settings inside an already-prepared isolated dir.
    /// Wired by stage-026 S2 provider implementations; default keeps existing impls compiling.
    #[allow(dead_code)]
    fn apply_runtime_settings_to_isolated_dir(
        &self,
        _instance_dir: &Path,
        _settings: &ProfileRuntimeSettings,
        _ctx: &RuntimeApplyContext,
    ) -> Result<()> {
        Ok(())
    }
}

pub fn provider_for(agent: AgentKind) -> Box<dyn AgentProvider> {
    match agent {
        AgentKind::Claude => Box::new(claude::ClaudeProvider),
        AgentKind::Codex => Box::new(codex::CodexProvider),
        AgentKind::Antigravity => Box::new(antigravity::AntigravityProvider),
        AgentKind::Gemini => Box::new(gemini::GeminiProvider),
        AgentKind::Zcode => Box::new(zcode::ZcodeProvider),
        AgentKind::Grok => Box::new(grok::GrokProvider),
        AgentKind::Copilot => Box::new(copilot::CopilotProvider),
        AgentKind::Kimi => Box::new(kimi::KimiProvider),
        AgentKind::Pi => Box::new(pi::PiProvider),
        AgentKind::Omp => Box::new(omp::OmpProvider),
        AgentKind::Opencode => Box::new(opencode::OpencodeProvider),
        AgentKind::Devin => Box::new(devin::DevinProvider),
        AgentKind::Muse => Box::new(muse::MuseProvider),
    }
}

pub fn validate_rel_path(rel: &Path) -> Result<()> {
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        bail!("invalid snapshot path: {}", rel.display());
    }
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            bail!("unsafe snapshot path component in {}", rel.display());
        }
    }
    Ok(())
}

pub fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

pub fn encode_snapshot_bytes(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.starts_with("base64:") => text.to_string(),
        _ => format!("base64:{}", STANDARD.encode(bytes)),
    }
}

pub fn decode_snapshot_bytes(raw: &str) -> Result<Vec<u8>> {
    if let Some(b64) = raw.strip_prefix("base64:") {
        STANDARD
            .decode(b64.trim())
            .context("invalid base64 snapshot file content")
    } else {
        Ok(raw.as_bytes().to_vec())
    }
}

pub fn write_snapshot_file(path: &Path, content: &str, mode_0600: bool) -> Result<()> {
    let bytes = decode_snapshot_bytes(content)?;
    atomic_write_file(path, &bytes, mode_0600)
}

pub fn validate_api_key_basic(key: &str) -> Result<()> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        bail!("API Key 不能为空");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("API Key 不能包含空白或控制字符");
    }
    Ok(())
}

/// Inspect a JWT string and extract `(exp_unix_secs, email_opt)` if decodable.
pub fn inspect_jwt(token: &str) -> Option<(Option<i64>, Option<String>)> {
    let mut parts = token.trim().split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let decoded = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| URL_SAFE.decode(payload_b64))
        .ok()?;
    let json: Value = serde_json::from_slice(&decoded).ok()?;
    let exp = json.get("exp").and_then(|v| v.as_i64());
    let email = json
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((exp, email))
}

/// Interpret an expiration timestamp that might be in seconds or milliseconds.
pub fn format_expiry_status(exp_raw: i64, has_refresh: bool) -> (bool, &'static str, String, String) {
    let exp_secs = if exp_raw > 10_000_000_000 {
        exp_raw / 1000
    } else {
        exp_raw
    };
    let now = Utc::now().timestamp();
    let dt_str = DateTime::<Utc>::from_timestamp(exp_secs, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| exp_secs.to_string());

    if exp_secs <= now {
        if has_refresh {
            (
                true,
                "warning",
                format!("Access Token 已过期（{dt_str}），存在 Refresh Token，CLI 启动时可自动刷新"),
                dt_str,
            )
        } else {
            (
                false,
                "error",
                format!("凭证已过期（{dt_str}）且无 Refresh Token，请重新登录"),
                dt_str,
            )
        }
    } else {
        let remaining_mins = (exp_secs - now) / 60;
        if remaining_mins < 15 && !has_refresh {
            (
                true,
                "warning",
                format!("凭证即将过期（剩余约 {remaining_mins} 分钟，{dt_str}）"),
                dt_str,
            )
        } else {
            (
                true,
                "valid",
                format!("凭证结构完整，有效期至 {dt_str}"),
                dt_str,
            )
        }
    }
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

pub fn symlink_if_target_exists(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create symlink parent {}", parent.display()))?;
    }
    match std::fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                std::fs::remove_file(dst)
                    .with_context(|| format!("failed to remove old symlink {}", dst.display()))?;
            } else {
                // Real file or directory already exists: do not overwrite or delete it.
                return Ok(());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| format!("failed to stat {}", dst.display()));
        }
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst).with_context(|| {
            format!(
                "failed to create symlink {} -> {}",
                dst.display(),
                src.display()
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (src, dst);
    }
    Ok(())
}

/// Stage-094 (S4a): remove `path` only when it is a symlink. Real files and
/// directories are never touched; a missing path is a no-op.
pub fn unlink_symlink_only(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::remove_file(path)
                .with_context(|| format!("failed to remove symlink {}", path.display()))?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("failed to stat {}", path.display())),
    }
}

/// Stage-094 (S4a): file names that must never be materialized from the host
/// even when they sit inside an otherwise copyable config directory.
fn is_protected_materialize_name(name: &str) -> bool {
    const CONTAINS: &[&str] = &[
        "credential",
        "token",
        "oauth",
        "secret",
        "cookie",
        "keyring",
        "installation_id",
        "jetski_state",
    ];
    const SUFFIXES: &[&str] = &[".db", ".db-wal", ".db-shm", ".sqlite", ".sqlite3", ".db3"];
    let lower = name.to_ascii_lowercase();
    CONTAINS.iter().any(|token| lower.contains(token))
        || SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
        || lower == "auth"
        || lower == "auth.json"
        || lower.starts_with("auth.")
}

/// Stage-094 (S4a): materialize `src` as real files/directories under `dst`.
///
/// Idempotent: a stale symlink at `dst` is unlinked first, an existing real
/// copy is kept as-is (never overwritten), and a missing `src` is a no-op.
/// Nested symlinks are followed with `fs::metadata`: files become real copies,
/// directories recurse behind a canonical-path cycle guard, and dangling links
/// are silently skipped. Nothing ever creates a symlink into `src` or the host.
pub fn copy_path_materialized(src: &Path, dst: &Path) -> Result<()> {
    let mut visited = HashSet::new();
    copy_path_materialized_inner(src, dst, &mut visited)
}

fn copy_path_materialized_inner(
    src: &Path,
    dst: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<()> {
    unlink_symlink_only(dst)?;
    if dst.exists() {
        // Existing real copy wins: never clobber per-instance config.
        return Ok(());
    }
    let Ok(meta) = std::fs::metadata(src) else {
        // Missing or dangling source: nothing to materialize.
        return Ok(());
    };
    if meta.is_dir() {
        std::fs::create_dir_all(dst)
            .with_context(|| format!("failed to create {}", dst.display()))?;
        let Ok(canonical) = std::fs::canonicalize(src) else {
            return Ok(());
        };
        if !visited.insert(canonical) {
            // Symlink cycle: stop descending, keep the directory itself.
            return Ok(());
        }
        let entries = std::fs::read_dir(src)
            .with_context(|| format!("failed to read dir {}", src.display()))?;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if is_protected_materialize_name(&name.to_string_lossy()) {
                continue;
            }
            copy_path_materialized_inner(&entry.path(), &dst.join(&name), visited)?;
        }
        Ok(())
    } else if meta.is_file() {
        if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        std::fs::copy(src, dst).with_context(|| {
            format!(
                "failed to copy {} -> {}",
                src.display(),
                dst.display()
            )
        })?;
        Ok(())
    } else {
        // Sockets/FIFOs/devices are never copied.
        Ok(())
    }
}

/// Stage-094 (S4a): turn `dst` into an empty real directory. A stale symlink is
/// unlinked first; an existing real directory is preserved as-is.
pub fn ensure_empty_dir_materialized(dst: &Path) -> Result<()> {
    unlink_symlink_only(dst)?;
    std::fs::create_dir_all(dst)
        .with_context(|| format!("failed to create dir {}", dst.display()))
}

/// Stage-094 (S4a): turn `dst` into an empty real file. A stale symlink is
/// unlinked first; an existing real file is preserved as-is.
pub fn ensure_empty_file_materialized(dst: &Path) -> Result<()> {
    unlink_symlink_only(dst)?;
    if dst.exists() {
        return Ok(());
    }
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(dst)
        .with_context(|| format!("failed to create empty file {}", dst.display()))?;
    Ok(())
}

/// Host developer toolchain & config paths that should be symlinked into any
/// isolated `$HOME` (such as Antigravity or ZCode instances) so coding tools
/// (`cargo`, `rustup`, `git`, `ssh`, `npm`, `hc`, etc.) keep working seamlessly
/// while AI agent auth directories (`.gemini`, `.zcode`, `.claude`, `.codex`,
/// `.config`, `.local/share`) remain strictly isolated.
const HOST_DEV_ENV_LINKS: &[&str] = &[
    ".cargo",
    ".rustup",
    ".gitconfig",
    ".gitignore_global",
    ".ssh",
    ".npm",
    ".npmrc",
    ".nvm",
    ".pnpm-store",
    ".bun",
    ".pyenv",
    ".go",
    "go",
    ".docker",
    ".kube",
    ".bashrc",
    ".profile",
    ".bash_profile",
    ".local/bin",
    ".opencode",
];

/// Symlink existing host developer toolchains/configs into `isolated_home`.
pub fn link_host_dev_env(user_home: &Path, isolated_home: &Path) -> Result<()> {
    if user_home == isolated_home {
        return Ok(());
    }
    for rel in HOST_DEV_ENV_LINKS {
        symlink_if_target_exists(&user_home.join(rel), &isolated_home.join(rel))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn symlink_if_target_exists_respects_missing_real_files_and_cleanup_safety() {
        let tmp = tempdir().unwrap();
        let host_dir = tmp.path().join("host");
        let inst_dir = tmp.path().join("inst");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(&inst_dir).unwrap();

        // Missing source -> no symlink created
        symlink_if_target_exists(&host_dir.join("missing"), &inst_dir.join("missing")).unwrap();
        assert!(std::fs::symlink_metadata(inst_dir.join("missing")).is_err());

        // Existing source file & dir -> symlinked
        let host_file = host_dir.join("history.jsonl");
        std::fs::write(&host_file, "line1\n").unwrap();
        let host_sub = host_dir.join("sessions");
        std::fs::create_dir_all(&host_sub).unwrap();
        std::fs::write(host_sub.join("s1.json"), "{}").unwrap();

        symlink_if_target_exists(&host_file, &inst_dir.join("history.jsonl")).unwrap();
        symlink_if_target_exists(&host_sub, &inst_dir.join("sessions")).unwrap();

        assert!(std::fs::symlink_metadata(inst_dir.join("history.jsonl"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(inst_dir.join("sessions"))
            .unwrap()
            .file_type()
            .is_symlink());

        // Existing real file at dst is never overwritten
        let real_dst = inst_dir.join("settings.json");
        std::fs::write(&real_dst, r#"{"real":true}"#).unwrap();
        symlink_if_target_exists(&host_file, &real_dst).unwrap();
        assert!(!std::fs::symlink_metadata(&real_dst)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&real_dst).unwrap(), r#"{"real":true}"#);

        // Removing instance_dir via remove_dir_all never deletes host target files
        std::fs::remove_dir_all(&inst_dir).unwrap();
        assert!(!inst_dir.exists());
        assert_eq!(std::fs::read_to_string(&host_file).unwrap(), "line1\n");
        assert_eq!(std::fs::read_to_string(host_sub.join("s1.json")).unwrap(), "{}");
    }

    #[test]
    fn link_host_dev_env_symlinks_toolchains_and_leaves_agent_auth_isolated() {
        let tmp = tempdir().unwrap();
        let host = tmp.path().join("host-home");
        let isolated = tmp.path().join("inst-home");
        std::fs::create_dir_all(host.join(".cargo")).unwrap();
        std::fs::write(host.join(".cargo/config.toml"), "[net]\n").unwrap();
        std::fs::create_dir_all(host.join(".rustup")).unwrap();
        std::fs::write(host.join(".gitconfig"), "[user]\nname = Test\n").unwrap();
        std::fs::create_dir_all(host.join(".ssh")).unwrap();
        std::fs::create_dir_all(host.join(".local/bin")).unwrap();
        std::fs::write(host.join(".local/bin/hc"), "bin").unwrap();
        // Agent auth dirs must NEVER be linked by link_host_dev_env
        std::fs::create_dir_all(host.join(".gemini")).unwrap();
        std::fs::create_dir_all(host.join(".zcode")).unwrap();
        std::fs::create_dir_all(host.join(".claude")).unwrap();
        std::fs::create_dir_all(&isolated).unwrap();

        link_host_dev_env(&host, &isolated).unwrap();

        for linked in [".cargo", ".rustup", ".gitconfig", ".ssh", ".local/bin"] {
            assert!(
                std::fs::symlink_metadata(isolated.join(linked))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "expected {linked} to be symlinked"
            );
        }
        assert!(std::fs::symlink_metadata(isolated.join(".gemini")).is_err());
        assert!(std::fs::symlink_metadata(isolated.join(".zcode")).is_err());
        assert!(std::fs::symlink_metadata(isolated.join(".claude")).is_err());

        // Safe cleanup leaves host files intact
        std::fs::remove_dir_all(&isolated).unwrap();
        assert_eq!(
            std::fs::read_to_string(host.join(".cargo/config.toml")).unwrap(),
            "[net]\n"
        );
        assert_eq!(
            std::fs::read_to_string(host.join(".gitconfig")).unwrap(),
            "[user]\nname = Test\n"
        );
    }

    // Stage-088 S2b：`RuntimeApplyContext` 的新增非密上下文默认值，以及
    // agy 「基座 + 档位 → 官方展示名」的大小写/空白无关查询。
    #[test]
    fn runtime_apply_context_defaults_and_agy_label_lookup() {
        let default_ctx = RuntimeApplyContext::default();
        assert!(!default_ctx.is_third_party_api);
        assert!(default_ctx.provider_id.is_none());
        assert!(default_ctx.model_windows.is_empty());
        assert!(default_ctx.agy_model_labels.is_empty());
        assert_eq!(default_ctx.pi_subagents_installed, None);
        assert!(default_ctx
            .resolve_agy_display_label("gemini-4-neon", Some("high"))
            .is_none());

        let ctx = RuntimeApplyContext {
            agy_model_labels: HashMap::from([
                (
                    "gemini-4-neon::high".to_string(),
                    "Gemini 4 Neon (High)".to_string(),
                ),
                (
                    "gemini-pro-orchestrator-neon".to_string(),
                    "Orchestrator (Neon)".to_string(),
                ),
            ]),
            pi_subagents_installed: Some(false),
            ..Default::default()
        };
        // Base id and level match case-insensitively / whitespace-insensitively.
        assert_eq!(
            ctx.resolve_agy_display_label("gemini-4-neon", Some("high")),
            Some("Gemini 4 Neon (High)")
        );
        assert_eq!(
            ctx.resolve_agy_display_label("  Gemini-4-Neon ", Some(" HIGH ")),
            Some("Gemini 4 Neon (High)")
        );
        // An empty level falls back to the level-less key.
        assert_eq!(
            ctx.resolve_agy_display_label("Gemini-Pro-Orchestrator-Neon", Some("   ")),
            Some("Orchestrator (Neon)")
        );
        assert_eq!(
            ctx.resolve_agy_display_label("gemini-pro-orchestrator-neon", None),
            Some("Orchestrator (Neon)")
        );
        // A level-less entry never answers a leveled lookup.
        assert!(ctx
            .resolve_agy_display_label("gemini-pro-orchestrator-neon", Some("high"))
            .is_none());
        assert!(ctx.resolve_agy_display_label("", None).is_none());
        assert_eq!(ctx.pi_subagents_installed, Some(false));

        // Lookup-key normalization is shared with S5 (write) / S9 (read).
        assert_eq!(
            agy_label_lookup_key(" Gemini-4-Neon ", Some("High")),
            "gemini-4-neon::high"
        );
        assert_eq!(
            agy_label_lookup_key("Gemini-Pro-Orchestrator-Neon", Some("")),
            "gemini-pro-orchestrator-neon"
        );
        assert_eq!(
            agy_label_lookup_key("Gemini-Pro-Orchestrator-Neon", None),
            "gemini-pro-orchestrator-neon"
        );
    }

    // Stage-094 (S4a)：只摘软链自身，真实文件/目录与软链目标一律不动。
    #[test]
    fn unlink_symlink_only_removes_symlink_but_never_touches_real_entries() {
        let tmp = tempdir().unwrap();
        let host_target = tmp.path().join("host-target.txt");
        std::fs::write(&host_target, "host-data").unwrap();

        // 软链：仅摘链，目标原样。
        let link = tmp.path().join("link.txt");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&host_target, &link).unwrap();
            assert!(unlink_symlink_only(&link).unwrap());
            assert!(std::fs::symlink_metadata(&link).is_err());
            assert_eq!(std::fs::read_to_string(&host_target).unwrap(), "host-data");
        }

        // 真实文件：绝不删除。
        let real_file = tmp.path().join("real.txt");
        std::fs::write(&real_file, "keep-me").unwrap();
        assert!(!unlink_symlink_only(&real_file).unwrap());
        assert_eq!(std::fs::read_to_string(&real_file).unwrap(), "keep-me");

        // 真实目录：绝不删除。
        let real_dir = tmp.path().join("real-dir");
        std::fs::create_dir_all(real_dir.join("child")).unwrap();
        std::fs::write(real_dir.join("child").join("f"), "x").unwrap();
        assert!(!unlink_symlink_only(&real_dir).unwrap());
        assert!(real_dir.join("child").join("f").exists());

        // 不存在：no-op。
        assert!(!unlink_symlink_only(&tmp.path().join("missing")).unwrap());

        // 悬空软链同样只摘链。
        #[cfg(unix)]
        {
            let dangling = tmp.path().join("dangling");
            std::os::unix::fs::symlink(tmp.path().join("no-such-target"), &dangling).unwrap();
            assert!(unlink_symlink_only(&dangling).unwrap());
            assert!(std::fs::symlink_metadata(&dangling).is_err());
        }
    }

    // Stage-094 (S4a)：递归实体复制配置树——不产生软链、保留权限、嵌套软链
    // 跟随后实体化、悬空软链静默跳过、凭据保护词跳过、已存在真实副本不覆盖、
    // 旧软链先摘除且原始目标不受损。
    #[test]
    fn copy_path_materialized_makes_real_copies_and_keeps_existing_targets() {
        let tmp = tempdir().unwrap();
        let src = tmp.path().join("host-config");
        std::fs::create_dir_all(src.join("nested").join("deep")).unwrap();
        std::fs::write(src.join("CLAUDE.md"), "# rules").unwrap();
        std::fs::write(src.join("nested").join("a.json"), "{\"a\":1}").unwrap();
        std::fs::write(src.join("nested").join("deep").join("b.txt"), "b").unwrap();
        // 凭据保护词：绝不复制。
        std::fs::write(src.join("oauth-token.json"), "secret").unwrap();
        std::fs::write(src.join("nested").join("state.db"), "db").unwrap();
        std::fs::write(src.join("auth.json"), "host-auth").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let script = src.join("nested").join("run.sh");
            std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            // 嵌套软链 -> 常规文件：实体化为真实文件。
            std::os::unix::fs::symlink(script.clone(), src.join("nested").join("script-link.sh"))
                .unwrap();
            // 悬空软链：静默跳过。
            std::os::unix::fs::symlink(
                tmp.path().join("missing-target"),
                src.join("nested").join("dangling"),
            )
            .unwrap();
            // 成环软链：不得无限递归。
            std::os::unix::fs::symlink(&src, src.join("nested").join("loop")).unwrap();
        }

        let dst = tmp.path().join("instance");
        copy_path_materialized(&src, &dst).unwrap();

        // 真实副本（非软链），内容一致。
        assert!(!std::fs::symlink_metadata(dst.join("CLAUDE.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(dst.join("CLAUDE.md")).unwrap(), "# rules");
        assert_eq!(
            std::fs::read_to_string(dst.join("nested").join("deep").join("b.txt")).unwrap(),
            "b"
        );
        // 凭据保护词一律不落副本。
        assert!(!dst.join("oauth-token.json").exists());
        assert!(!dst.join("auth.json").exists());
        assert!(!dst.join("nested").join("state.db").exists());
        // 悬空软链不产生任何条目；成环不无限递归。
        assert!(!dst.join("nested").join("dangling").exists());
        assert!(dst.join("nested").join("loop").is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dst.join("nested").join("run.sh"))
                .unwrap()
                .permissions()
                .mode();
            assert_ne!(mode & 0o111, 0, "exec bit must survive materialization");
            // 嵌套软链 -> 真实文件副本。
            let link_copy = dst.join("nested").join("script-link.sh");
            assert!(!std::fs::symlink_metadata(&link_copy)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::read_to_string(&link_copy).unwrap(),
                "#!/bin/sh\necho ok\n"
            );
            // 整棵副本树内零软链。
            fn assert_no_symlinks(root: &Path) {
                for entry in std::fs::read_dir(root).unwrap() {
                    let path = entry.unwrap().path();
                    let meta = std::fs::symlink_metadata(&path).unwrap();
                    assert!(
                        !meta.file_type().is_symlink(),
                        "copy must not contain symlink {}",
                        path.display()
                    );
                    if meta.is_dir() {
                        assert_no_symlinks(&path);
                    }
                }
            }
            assert_no_symlinks(&dst);
        }

        // 已存在真实副本：绝不覆盖。
        std::fs::write(dst.join("CLAUDE.md"), "# instance-owned").unwrap();
        copy_path_materialized(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("CLAUDE.md")).unwrap(),
            "# instance-owned"
        );

        // 目标为旧软链：先摘链再实体复制，宿主目标原样。
        let linked_dst = tmp.path().join("linked-instance");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&src, &linked_dst).unwrap();
            copy_path_materialized(&src, &linked_dst).unwrap();
            assert!(!std::fs::symlink_metadata(&linked_dst)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                std::fs::read_to_string(linked_dst.join("nested").join("deep").join("b.txt"))
                    .unwrap(),
                "b"
            );
            assert_eq!(
                std::fs::read_to_string(src.join("nested").join("deep").join("b.txt")).unwrap(),
                "b"
            );
        }

        // 目标已存在真实目录时保留原目录（不合并、不覆盖）。
        let dir_dst = tmp.path().join("dir-instance");
        std::fs::create_dir_all(dir_dst.join("nested")).unwrap();
        std::fs::write(dir_dst.join("nested").join("keep.txt"), "instance").unwrap();
        copy_path_materialized(&src.join("nested"), &dir_dst.join("nested")).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir_dst.join("nested").join("keep.txt")).unwrap(),
            "instance"
        );
        assert!(!dir_dst.join("nested").join("a.json").exists());
    }

    // Stage-094 (S4a)：会话数据类建空真实目录/文件，摘掉旧软链但绝不复制宿主数据。
    #[test]
    fn empty_materialized_helpers_unlink_symlinks_and_skip_host_data() {
        let tmp = tempdir().unwrap();
        let host = tmp.path().join("host");
        std::fs::create_dir_all(host.join("sessions")).unwrap();
        std::fs::write(host.join("sessions").join("s1.jsonl"), "host-history").unwrap();
        std::fs::write(host.join("history.jsonl"), "host-history\n").unwrap();

        let inst = tmp.path().join("inst");
        std::fs::create_dir_all(&inst).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(host.join("sessions"), inst.join("sessions")).unwrap();
            std::os::unix::fs::symlink(host.join("history.jsonl"), inst.join("history.jsonl"))
                .unwrap();
        }

        ensure_empty_dir_materialized(&inst.join("sessions")).unwrap();
        ensure_empty_file_materialized(&inst.join("history.jsonl")).unwrap();

        let sessions_meta = std::fs::symlink_metadata(inst.join("sessions")).unwrap();
        assert!(sessions_meta.is_dir());
        assert!(!sessions_meta.file_type().is_symlink());
        assert_eq!(std::fs::read_dir(inst.join("sessions")).unwrap().count(), 0);
        let history_meta = std::fs::symlink_metadata(inst.join("history.jsonl")).unwrap();
        assert!(history_meta.is_file());
        assert!(!history_meta.file_type().is_symlink());
        assert_eq!(std::fs::metadata(inst.join("history.jsonl")).unwrap().len(), 0);

        // 已有真实目录/文件保留；宿主数据原样。
        std::fs::write(inst.join("sessions").join("mine.jsonl"), "mine").unwrap();
        std::fs::write(inst.join("history.jsonl"), "mine\n").unwrap();
        ensure_empty_dir_materialized(&inst.join("sessions")).unwrap();
        ensure_empty_file_materialized(&inst.join("history.jsonl")).unwrap();
        assert_eq!(
            std::fs::read_to_string(inst.join("sessions").join("mine.jsonl")).unwrap(),
            "mine"
        );
        assert_eq!(std::fs::read_to_string(inst.join("history.jsonl")).unwrap(), "mine\n");
        assert_eq!(
            std::fs::read_to_string(host.join("sessions").join("s1.jsonl")).unwrap(),
            "host-history"
        );
        assert_eq!(
            std::fs::read_to_string(host.join("history.jsonl")).unwrap(),
            "host-history\n"
        );
    }
}
