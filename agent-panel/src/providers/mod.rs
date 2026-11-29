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
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

/// Non-secret context passed to runtime-settings application (never carries credentials).
/// Callers arrive with stage-026 S2 (`apply_runtime_settings_only` / isolated-dir wiring).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RuntimeApplyContext {
    /// Whether the profile drives a third-party API preset instead of official auth.
    pub is_third_party_api: bool,
    /// Selected third-party provider preset id, when applicable.
    pub provider_id: Option<String>,
    /// Model ID -> context window tokens, so Pi/OpenCode can auto-derive
    /// `reserveTokens` caps from the configured trigger limit.
    pub model_windows: HashMap<String, u64>,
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
}
