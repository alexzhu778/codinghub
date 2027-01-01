use crate::models::{AgentKind, CliStatus};
use crate::net_access::{IpAllowlist, DEFAULT_ALLOWED_CIDRS};
use anyhow::{Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub data_dir: PathBuf,
    pub user_home: PathBuf,
    pub host: String,
    pub port: u16,
    pub token: Option<String>,
    pub allowlist: IpAllowlist,
}

impl AppConfig {
    pub fn resolve(
        data_dir: Option<PathBuf>,
        user_home: Option<PathBuf>,
        host: String,
        port: u16,
        token: Option<String>,
        allow_cidrs: Vec<String>,
    ) -> Result<Self> {
        let resolved_home = match user_home {
            Some(home) => home,
            None => resolve_user_home()?,
        };

        let resolved_data_dir = match data_dir {
            Some(dir) => dir,
            None => std::env::var_os("AGENT_PANEL_DATA_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| resolved_home.join(".agent-panel")),
        };

        let resolved_token = token
            .or_else(|| std::env::var("AGENT_PANEL_TOKEN").ok())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        let cli_cidrs: Vec<String> = allow_cidrs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let resolved_cidrs = if !cli_cidrs.is_empty() {
            cli_cidrs
        } else {
            let env_cidrs: Vec<String> = std::env::var("AGENT_PANEL_ALLOW_CIDRS")
                .ok()
                .map(|raw| {
                    raw.split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            if !env_cidrs.is_empty() {
                env_cidrs
            } else {
                DEFAULT_ALLOWED_CIDRS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            }
        };

        let allowlist = IpAllowlist::parse(&resolved_cidrs)?;

        Ok(Self {
            data_dir: resolved_data_dir,
            user_home: resolved_home,
            host,
            port,
            token: resolved_token,
            allowlist,
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("agent_panel.db")
    }

    pub fn instances_dir(&self) -> PathBuf {
        self.data_dir.join("instances")
    }

    /// D-015 方案 A1：Antigravity 独立副号账号目录根（零拷贝；副号 target_home
    /// 必须严格位于此目录下才允许删除）。
    pub fn antigravity_accounts_dir(&self) -> PathBuf {
        self.data_dir.join("antigravity-accounts")
    }

    /// D-104：Claude 第三方 API 共享副本根（与 antigravity 同构）。
    pub fn claude_accounts_dir(&self) -> PathBuf {
        self.data_dir.join("claude-accounts")
    }

    /// D-104：Codex 第三方 API 共享副本根（与 antigravity 同构）。
    pub fn codex_accounts_dir(&self) -> PathBuf {
        self.data_dir.join("codex-accounts")
    }

    /// Antigravity 当前默认账号指针文件（内容为 target_home 路径 + `\n`）。
    pub fn antigravity_default_home_file(&self) -> PathBuf {
        self.data_dir.join("antigravity-default-home")
    }

    /// D-017：五平台统一声明式账号目录根（`accounts/`）。
    // S3（api/profiles 激活与建号接线）将调用；接线前以 allow(dead_code)
    // 保持零新增 warning，范式同 `agy_usage.rs`。
    #[allow(dead_code)]
    pub fn accounts_root_dir(&self) -> PathBuf {
        self.data_dir.join("accounts")
    }

    /// D-017：单平台账号目录根。`Antigravity` 沿用既有 `antigravity-accounts/`
    /// 100% 兼容存量；其余平台为 `accounts/<agent>`。
    #[allow(dead_code)]
    pub fn agent_accounts_dir(&self, agent: AgentKind) -> PathBuf {
        match agent {
            AgentKind::Antigravity => self.antigravity_accounts_dir(),
            other => self.accounts_root_dir().join(other.as_str()),
        }
    }

    /// D-017：每平台一份落盘可热更新清单 JSON 目录（`account-manifests/`）。
    #[allow(dead_code)]
    pub fn account_manifests_dir(&self) -> PathBuf {
        self.data_dir.join("account-manifests")
    }

    /// D-017：非 Antigravity 平台的当前默认账号指针文件
    /// （`accounts/<agent>-default-dir`）；`Antigravity` 沿用既有
    /// `antigravity-default-home` 指针 100% 兼容存量。
    #[allow(dead_code)]
    pub fn account_default_pointer_file(&self, agent: AgentKind) -> PathBuf {
        match agent {
            AgentKind::Antigravity => self.antigravity_default_home_file(),
            other => self
                .accounts_root_dir()
                .join(format!("{}-default-dir", other.as_str())),
        }
    }

    /// D-021 + D-104：零拷贝平台统一的第三方 API 共享副本目录（Shared API Replica）。
    /// 支持第三方 API Key 的四平台（Claude/Codex/Kimi/Grok）激活任意
    /// `AuthKind::ApiKey` 卡时，全部 API 覆盖统一落盘到这唯一一份共享副本目录
    /// （随切随覆写、绝不产生 N 个目录），宿主默认目录（`~/.claude/`、`~/.codex/`、
    /// `~/.kimi-code/`、`~/.grok/`）字节与 mtime 零触碰。
    /// D-104 定名：Claude→`claude-accounts/account-api`、Codex→`codex-accounts/account-api`
    /// （与 `antigravity-accounts/account-api` 同构）；Kimi/Grok 沿旧根
    /// `accounts/<agent>/account-api`（165/C928 后其 API 卡改走自有副号，此目录仅兜底读）。
    /// `Antigravity` 仅保留统一路径约定，不解锁其纯 OAuth 禁 API 注入。
    // S2（api/profiles 激活接线）将调用；接线前以 allow(dead_code) 保持零新增
    // warning，范式同 `agent_accounts_dir`。
    #[allow(dead_code)]
    pub fn agent_api_shared_dir(&self, agent: AgentKind) -> PathBuf {
        match agent {
            AgentKind::Claude => self.claude_accounts_dir().join("account-api"),
            AgentKind::Codex => self.codex_accounts_dir().join("account-api"),
            AgentKind::Antigravity => self.antigravity_accounts_dir().join("account-api"),
            _ => self.agent_accounts_dir(agent).join("account-api"),
        }
    }

    /// Clear any configured access token when `--no-auth` / `AGENT_PANEL_NO_AUTH=1` is set.
    /// By default (`token: None`), token authentication is disabled and the panel relies on
    /// the LAN IP CIDR allowlist (designed for seamless embedding into `multi_cli` / `initializer`).
    pub fn apply_no_auth(&mut self, no_auth: bool) {
        if no_auth {
            self.token = None;
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.data_dir)
            .with_context(|| format!("failed to create data dir {}", self.data_dir.display()))?;
        std::fs::create_dir_all(self.data_dir.join("backups"))
            .context("failed to create backups dir")?;
        std::fs::create_dir_all(self.instances_dir()).context("failed to create instances dir")?;
        std::fs::create_dir_all(self.antigravity_accounts_dir())
            .context("failed to create antigravity accounts dir")?;
        // Stage 165 (A1) + D-104 (C931): 启动即预建 Claude / Codex 专用共享 API 副本目录
        // `<data_dir>/<agent>-accounts/account-api/`。
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            std::fs::create_dir_all(self.agent_api_shared_dir(agent)).with_context(|| {
                format!("failed to create shared api replica dir for {agent}")
            })?;
        }
        Ok(())
    }
}

pub fn resolve_user_home() -> Result<PathBuf> {
    if let Some(override_home) = std::env::var_os("AGENT_PANEL_USER_HOME") {
        if !override_home.is_empty() {
            return Ok(PathBuf::from(override_home));
        }
    }
    dirs::home_dir().context("could not determine user home directory")
}

/// Probe locally installed agent & herdr CLIs via `which` (with the Kimi Code
/// v2 bundled-binary fallback).
pub fn detect_clis() -> Vec<CliStatus> {
    let targets = [
        ("Claude Code", "claude"),
        ("Codex CLI", "codex"),
        ("Antigravity", "agy"),
        ("Gemini CLI", "gemini"),
        ("Grok CLI", "grok"),
        ("GitHub Copilot", "copilot"),
        ("Kimi CLI", "kimi"),
        ("Pi", "pi"),
        ("Oh My Pi", "omp"),
        ("OpenCode", "opencode"),
        ("Devin CLI", "devin"),
        ("Muse", "muse"),
        ("herdr-core", "herdr-core"),
        ("hc", "hc"),
    ];

    // I-044: probe every CLI concurrently with scoped threads, then join the
    // handles strictly in the original `targets` order so the returned Vec
    // order never changes (`detect_clis_returns_expected_entries` relies on
    // it). A probe thread that panics degrades gracefully to an
    // `installed: false` entry instead of unwinding the whole process.
    std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .map(|&(name, binary)| {
                scope.spawn(move || {
                    let found = resolve_cli_binary(binary);
                    let path = found.as_ref().map(|p| p.display().to_string());
                    let version = found.as_deref().and_then(probe_version);
                    CliStatus {
                        name: name.to_string(),
                        binary: binary.to_string(),
                        installed: found.is_some(),
                        path,
                        version,
                    }
                })
            })
            .collect();

        targets
            .iter()
            .zip(handles)
            .map(|(&(name, binary), handle)| match handle.join() {
                Ok(status) => status,
                Err(_) => CliStatus {
                    name: name.to_string(),
                    binary: binary.to_string(),
                    installed: false,
                    path: None,
                    version: None,
                },
            })
            .collect()
    })
}

/// I-041: whether `agent`'s CLI binary is locally installed. Uses the same
/// binary-name mapping as `detect_clis()` (`AgentKind::default_binary()`),
/// so the activation guard and the CLI status panel never disagree.
pub fn is_agent_cli_installed(agent: AgentKind) -> bool {
    resolve_cli_binary(agent.default_binary()).is_some()
}

/// I-301: CodingHub's own thin-shim directories. A shim alone must never
/// count as "the CLI is installed" — the shim only forwards to a real
/// binary, so install detection skips these directories entirely (launch
/// `PATH` handling is untouched). Candidates, in order: the explicit
/// `CODINGHUB_DEPLOY_SHIMS_DIR` override, `$CODINGHUB_PREFIX/share/codinghub/shims`,
/// `$XDG_DATA_HOME/codinghub/shims`, and `<user_home>/.local/share/codinghub/shims`.
pub fn codinghub_shims_dirs(user_home: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Ok(v) = std::env::var("CODINGHUB_DEPLOY_SHIMS_DIR") {
        let v = v.trim();
        if !v.is_empty() {
            push(PathBuf::from(v));
        }
    }
    if let Ok(v) = std::env::var("CODINGHUB_PREFIX") {
        let v = v.trim();
        if !v.is_empty() {
            push(
                PathBuf::from(v)
                    .join("share")
                    .join("codinghub")
                    .join("shims"),
            );
        }
    }
    if let Ok(v) = std::env::var("XDG_DATA_HOME") {
        let v = v.trim();
        if !v.is_empty() {
            push(PathBuf::from(v).join("codinghub").join("shims"));
        }
    }
    push(
        user_home
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("shims"),
    );
    dirs
}

fn canonical_dir_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// True when `candidate`'s parent directory is (by real path) one of the
/// CodingHub shim directories. Comparison goes through `canonicalize` on
/// both sides so a symlinked alias of the shims dir is still skipped.
fn path_is_in_shims_dir(candidate: &Path, shims_dirs: &[PathBuf]) -> bool {
    let Some(parent) = candidate.parent() else {
        return false;
    };
    if parent.as_os_str().is_empty() {
        return false;
    }
    let parent_key = canonical_dir_key(parent);
    shims_dirs
        .iter()
        .any(|dir| !dir.as_os_str().is_empty() && canonical_dir_key(dir) == parent_key)
}

/// Manual `PATH` walk: first executable `binary` whose directory is NOT a
/// CodingHub shims dir. Empty entries mean the current directory (POSIC
/// `PATH` semantics, matching `which`).
fn find_binary_in_path_dirs(
    binary: &str,
    path_dirs: &[PathBuf],
    shims_dirs: &[PathBuf],
) -> Option<PathBuf> {
    if binary.trim().is_empty() {
        return None;
    }
    for dir in path_dirs {
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir.clone()
        };
        let candidate = dir.join(binary);
        if path_is_executable(&candidate) && !path_is_in_shims_dir(&candidate, shims_dirs) {
            return Some(candidate);
        }
    }
    None
}

/// Pure, injectable core of [`resolve_cli_binary`] (explicit `PATH` dirs,
/// home and shims dirs) so tests never mutate process env or consult the
/// real host `PATH`. Bundled fallbacks (Kimi v2 / OpenCode standalone) still
/// apply when no real `PATH` binary exists.
pub(crate) fn resolve_cli_binary_in_dirs(
    binary: &str,
    path_dirs: &[PathBuf],
    user_home: &Path,
    shims_dirs: &[PathBuf],
) -> Option<PathBuf> {
    find_binary_in_path_dirs(binary, path_dirs, shims_dirs)
        .or_else(|| kimi_bundled_binary(binary, user_home))
        .or_else(|| opencode_bundled_binary(binary, user_home))
}

/// Shared CLI resolution for `detect_clis()` / `is_agent_cli_installed()`:
/// `PATH` lookup first (skipping CodingHub's own shims dirs, I-301), then —
/// for Kimi Code CLI v2 only — the bundled binary at
/// `<user_home>/.kimi-code/bin/kimi` when the launcher is not on `PATH`.
/// The global `PATH` is never modified; this only affects the
/// installed/not-installed verdict, never the launch `PATH`.
pub fn resolve_cli_binary(binary: &str) -> Option<PathBuf> {
    let home = resolve_user_home().ok();
    let shims_dirs: Vec<PathBuf> = match home.as_deref() {
        Some(home) => codinghub_shims_dirs(home),
        None => codinghub_shims_dirs(Path::new("")),
    };
    let path_var = std::env::var_os("PATH");
    let path_dirs: Vec<PathBuf> = path_var
        .as_deref()
        .map(|v| std::env::split_paths(v).collect())
        .unwrap_or_default();
    if let Some(found) = find_binary_in_path_dirs(binary, &path_dirs, &shims_dirs) {
        return Some(found);
    }
    // `which` fallback for shapes the manual walk cannot see (e.g. Windows
    // `PATHEXT` extensions); a shim hit from `which` is still skipped.
    if let Ok(found) = which::which(binary) {
        if !path_is_in_shims_dir(&found, &shims_dirs) {
            return Some(found);
        }
    }
    let home = home?;
    kimi_bundled_binary(binary, &home).or_else(|| opencode_bundled_binary(binary, &home))
}

/// Kimi Code v2 fallback: `<home>/.kimi-code/bin/kimi` when it exists as a
/// non-directory file with an executable bit. Non-kimi binaries never use this
/// fallback.
fn kimi_bundled_binary(binary: &str, home: &Path) -> Option<PathBuf> {
    if binary != "kimi" {
        return None;
    }
    let candidate = home.join(".kimi-code/bin/kimi");
    path_is_executable(&candidate).then_some(candidate)
}

/// OpenCode standalone installer fallback: `<home>/.opencode/bin/opencode`
/// when `opencode` is absent from PATH (I-117).
fn opencode_bundled_binary(binary: &str, home: &Path) -> Option<PathBuf> {
    if binary != "opencode" {
        return None;
    }
    let candidate = home.join(".opencode/bin/opencode");
    path_is_executable(&candidate).then_some(candidate)
}

fn path_is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Version probes spawn host CLIs; the Kimi Code v2 binary (a ~190MB
/// self-extracting bundle) starts noticeably slower than plain launchers, so
/// the deadline is 3500ms (I-047).
const PROBE_VERSION_TIMEOUT_MS: u64 = 3500;

fn probe_version(bin: &Path) -> Option<String> {
    let mut child = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    // Drain stdout and stderr concurrently: a child flooding either pipe
    // would otherwise block on a full pipe buffer while we poll try_wait,
    // deadlocking until the deadline. Stdout capture is capped (the version
    // line is first) while draining continues; stderr is discarded.
    let mut stdout_pipe = child.stdout.take()?;
    let stdout_handle = std::thread::spawn(move || {
        let mut captured: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stdout_pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if captured.len() < 65536 {
                        let take = n.min(65536 - captured.len());
                        captured.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        captured
    });
    let mut stderr_pipe = child.stderr.take()?;
    let stderr_handle = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match stderr_pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });

    let deadline = Instant::now() + Duration::from_millis(PROBE_VERSION_TIMEOUT_MS);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let output = stdout_handle.join().unwrap_or_default();
                let _ = stderr_handle.join();
                if !status.success() {
                    return None;
                }
                let text = String::from_utf8_lossy(&output);
                let line = text.lines().next()?.trim();
                if line.is_empty() {
                    return None;
                }
                return Some(line.chars().take(64).collect());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn resolve_with_explicit_paths_uses_isolated_dirs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("fake-home");
        let data = tmp.path().join("fake-data");
        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            7890,
            Some("secret".into()),
            Vec::new(),
        )
        .unwrap();

        assert_eq!(cfg.user_home, home);
        assert_eq!(cfg.data_dir, data);
        assert_eq!(cfg.token.as_deref(), Some("secret"));
        assert!(cfg.allowlist.is_allowed("192.168.1.10".parse().unwrap()));
        assert!(!cfg.allowlist.is_allowed("8.8.8.8".parse().unwrap()));

        cfg.ensure_dirs().unwrap();
        assert!(cfg.data_dir.join("backups").is_dir());
        assert!(cfg.instances_dir().is_dir());
        assert_eq!(
            cfg.antigravity_accounts_dir(),
            cfg.data_dir.join("antigravity-accounts")
        );
        assert_eq!(
            cfg.antigravity_default_home_file(),
            cfg.data_dir.join("antigravity-default-home")
        );
        assert!(cfg.antigravity_accounts_dir().is_dir());
    }

    #[test]
    fn resolve_with_custom_allow_cidrs_overrides_default() {
        let tmp = tempdir().unwrap();
        let cfg = AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(tmp.path().join("home")),
            "0.0.0.0".into(),
            7890,
            None,
            vec!["192.168.10.0/24".to_string()],
        )
        .unwrap();

        assert!(cfg.allowlist.is_allowed("192.168.10.5".parse().unwrap()));
        assert!(!cfg.allowlist.is_allowed("192.168.50.5".parse().unwrap()));
        assert!(!cfg.allowlist.is_allowed("127.0.0.1".parse().unwrap()));
    }

    #[test]
    fn detect_clis_returns_expected_entries() {
        let clis = detect_clis();
        let binaries: Vec<&str> = clis.iter().map(|c| c.binary.as_str()).collect();
        assert_eq!(
            binaries,
            vec![
                "claude",
                "codex",
                "agy",
                "gemini",
                "grok",
                "copilot",
                "kimi",
                "pi",
                "omp",
                "opencode",
                "devin",
                "muse",
                "herdr-core",
                "hc"
            ]
        );
    }

    // I-047: the Kimi Code v2 bundled binary is only accepted when it exists
    // as a non-directory file with an executable bit; non-kimi binaries and
    // missing/non-executable/plain-directory candidates must all fall through
    // to None (pure path logic, no process spawn, no PATH mutation).
    #[test]
    fn kimi_bundled_binary_fallback_checks_existence_and_exec_bit() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();

        // Missing binary -> None.
        assert_eq!(kimi_bundled_binary("kimi", home), None);
        // Other binaries never use the fallback.
        assert_eq!(kimi_bundled_binary("claude", home), None);

        let bin_dir = home.join(".kimi-code/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("kimi");

        // Non-executable file -> None (unix only checks the exec bit).
        fs::write(&bin, "#!/bin/sh\necho kimi\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(kimi_bundled_binary("kimi", home), None);
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(not(unix))]
        assert_eq!(kimi_bundled_binary("kimi", home), Some(bin.clone()));

        // Executable file -> resolved path.
        assert_eq!(kimi_bundled_binary("kimi", home), Some(bin.clone()));

        // A directory at the candidate path is not a binary.
        fs::remove_file(&bin).unwrap();
        fs::create_dir(&bin).unwrap();
        assert_eq!(kimi_bundled_binary("kimi", home), None);
    }

    #[test]
    fn opencode_bundled_binary_fallback_checks_existence_and_exec_bit() {
        let tmp = tempdir().unwrap();
        let home = tmp.path();

        assert_eq!(opencode_bundled_binary("opencode", home), None);
        assert_eq!(opencode_bundled_binary("claude", home), None);

        let bin_dir = home.join(".opencode/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let bin = bin_dir.join("opencode");

        fs::write(&bin, "#!/bin/sh\necho opencode\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(opencode_bundled_binary("opencode", home), None);
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(opencode_bundled_binary("opencode", home), Some(bin.clone()));

        fs::remove_file(&bin).unwrap();
        fs::create_dir(&bin).unwrap();
        assert_eq!(opencode_bundled_binary("opencode", home), None);
    }

    fn write_executable(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "#!/bin/sh\necho fake-cli\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    // I-301: PATH containing only a CodingHub shim -> not installed (None).
    #[test]
    fn resolve_cli_binary_skips_shims_only_path() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let shims = home
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("shims");
        write_executable(&shims.join("fake-agent-cli"));

        let shims_dirs = vec![shims.clone()];
        assert_eq!(
            resolve_cli_binary_in_dirs("fake-agent-cli", &[shims.clone()], &home, &shims_dirs),
            None,
            "a lone CodingHub shim must not count as installed"
        );
        // The default shims-dir derivation for this home points at the same dir.
        assert!(codinghub_shims_dirs(&home).contains(&shims));
    }

    // I-301: shim first, real binary later on PATH -> the real binary wins.
    #[test]
    fn resolve_cli_binary_shim_first_real_binary_later_wins() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let shims = home
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("shims");
        write_executable(&shims.join("fake-agent-cli"));
        let real_dir = tmp.path().join("real-bin");
        let real_bin = real_dir.join("fake-agent-cli");
        write_executable(&real_bin);

        let shims_dirs = vec![shims.clone()];
        assert_eq!(
            resolve_cli_binary_in_dirs(
                "fake-agent-cli",
                &[shims, real_dir.clone()],
                &home,
                &shims_dirs,
            ),
            Some(real_bin),
            "a real binary behind the shim must count as installed"
        );
    }

    // I-301: a symlinked alias of the shims dir is still skipped (canonical
    // real-path comparison), and a symlinked alias of the real dir is found.
    #[cfg(unix)]
    #[test]
    fn resolve_cli_binary_skips_symlinked_shims_alias() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let shims = home
            .join(".local")
            .join("share")
            .join("codinghub")
            .join("shims");
        write_executable(&shims.join("fake-agent-cli"));
        let alias = tmp.path().join("shims-alias");
        std::os::unix::fs::symlink(&shims, &alias).unwrap();

        let shims_dirs = vec![shims.clone()];
        assert_eq!(
            resolve_cli_binary_in_dirs("fake-agent-cli", &[alias.clone()], &home, &shims_dirs),
            None
        );

        let real_dir = tmp.path().join("real-bin");
        let real_bin = real_dir.join("fake-agent-cli");
        write_executable(&real_bin);
        let real_alias = tmp.path().join("real-alias");
        std::os::unix::fs::symlink(&real_dir, &real_alias).unwrap();
        assert_eq!(
            resolve_cli_binary_in_dirs(
                "fake-agent-cli",
                &[alias, real_alias.clone()],
                &home,
                &shims_dirs,
            ),
            Some(real_alias.join("fake-agent-cli"))
        );
    }

    // I-047: the probe deadline is relaxed to 3500ms for the Kimi Code v2
    // bundled binary (contract-fixed constant).
    #[test]
    fn probe_version_timeout_is_3500ms() {
        assert_eq!(PROBE_VERSION_TIMEOUT_MS, 3500);
    }

    #[cfg(unix)]
    #[test]
    fn probe_version_drains_flooded_pipes_without_deadlock() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().unwrap();
        let script = tmp.path().join("fake-version");
        // First stdout line is the version; both pipes then flood well past
        // the 64KiB pipe buffer, which deadlocked the old wait-then-read
        // implementation until the probe deadline.
        fs::write(
            &script,
            "#!/bin/sh\n\
             echo probe-test-version-1.0\n\
             i=0\n\
             while [ $i -lt 6000 ]; do echo \"stderr flood padding padding padding $i\" >&2; i=$((i+1)); done\n\
             i=0\n\
             while [ $i -lt 6000 ]; do echo \"stdout flood padding padding padding $i\"; i=$((i+1)); done\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_version(&script).as_deref(),
            Some("probe-test-version-1.0")
        );
    }

    #[test]
    fn default_mode_has_no_token_and_apply_no_auth_clears_explicit_token() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");

        let cfg_default = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            7890,
            None,
            Vec::new(),
        )
        .unwrap();
        assert!(cfg_default.token.is_none());

        let mut cfg_no_auth = AppConfig::resolve(
            Some(data.clone()),
            Some(home.clone()),
            "127.0.0.1".into(),
            7890,
            Some("ignored-secret".into()),
            Vec::new(),
        )
        .unwrap();
        cfg_no_auth.apply_no_auth(true);
        assert!(cfg_no_auth.token.is_none());

        let mut cfg_explicit = AppConfig::resolve(
            Some(data),
            Some(home),
            "127.0.0.1".into(),
            7890,
            Some("explicit-tok".into()),
            Vec::new(),
        )
        .unwrap();
        cfg_explicit.apply_no_auth(false);
        assert_eq!(cfg_explicit.token.as_deref(), Some("explicit-tok"));
    }

    // D-017 (stage 060 S1): declarative account-dir helpers keep the existing
    // antigravity layout 100% compatible while routing the other four
    // zero-copy platforms under `accounts/<agent>`.
    #[test]
    fn d017_account_dir_helpers_keep_antigravity_compat() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home),
            "127.0.0.1".into(),
            7890,
            None,
            Vec::new(),
        )
        .unwrap();

        assert_eq!(cfg.accounts_root_dir(), data.join("accounts"));
        assert_eq!(cfg.account_manifests_dir(), data.join("account-manifests"));

        // Antigravity keeps the pre-D-017 layout untouched (100% compat).
        assert_eq!(
            cfg.agent_accounts_dir(AgentKind::Antigravity),
            data.join("antigravity-accounts")
        );
        assert_eq!(
            cfg.account_default_pointer_file(AgentKind::Antigravity),
            data.join("antigravity-default-home")
        );

        // The other four zero-copy platforms live under accounts/<agent>
        // with per-agent `-default-dir` pointer files.
        for agent in crate::account_dirs::ZERO_COPY_AGENTS {
            if *agent == AgentKind::Antigravity {
                continue;
            }
            assert_eq!(
                cfg.agent_accounts_dir(*agent),
                data.join("accounts").join(agent.as_str())
            );
            assert_eq!(
                cfg.account_default_pointer_file(*agent),
                data
                    .join("accounts")
                    .join(format!("{}-default-dir", agent.as_str()))
            );
        }
    }

    // D-021 (stage 073 S1) + D-104 (C931): the unified shared API replica dir
    // is `<data_dir>/<agent>-accounts/account-api` for Claude/Codex (renamed
    // per D-104), stays `<data_dir>/accounts/<agent>/account-api` for
    // Kimi/Grok, while Antigravity only keeps the uniform path convention
    // under its legacy `antigravity-accounts/` root (API injection stays
    // locked out there).
    #[test]
    fn agent_api_shared_dir_layout_matches_d021_contract() {
        let tmp = tempdir().unwrap();
        let data = tmp.path().join("data");
        let home = tmp.path().join("home");
        let cfg = AppConfig::resolve(
            Some(data.clone()),
            Some(home),
            "127.0.0.1".into(),
            7890,
            None,
            Vec::new(),
        )
        .unwrap();

        // D-104 (C931): Claude/Codex 改 `<agent>-accounts/account-api`；
        // Kimi/Grok 仍在旧根 `accounts/<agent>/account-api`。
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            assert_eq!(
                cfg.agent_api_shared_dir(agent),
                data
                    .join(format!("{}-accounts", agent.as_str()))
                    .join("account-api")
            );
        }
        for agent in [AgentKind::Kimi, AgentKind::Grok] {
            assert_eq!(
                cfg.agent_api_shared_dir(agent),
                data
                    .join("accounts")
                    .join(agent.as_str())
                    .join("account-api")
            );
        }
        assert_eq!(
            cfg.agent_api_shared_dir(AgentKind::Antigravity),
            data.join("antigravity-accounts").join("account-api")
        );
    }
}
