//! 阶段 134 S2b：宿主进程判活模块（I-275 ④，基于 `evidence/liveness-matrix.md` 实测矩阵）。
//!
//! 引擎主标记（与现有 herdr 判活取并集；会话列表标记、删除检查、回收站恢复检查三处共用）：
//! - `claude`（可靠 · 24h）：③ `<配置目录>/sessions/<pid>.json`（校验 pid 存活 + `procStart`
//!   与 `/proc/<pid>/stat` 第 22 字段 `starttime` 一致防 PID 复用，覆盖宿主及全部副本/实例目录）
//!   ∪ ① 命令行 `--resume` / `-r`
//! - `codex`（可靠 · 24h）：② `/proc/<pid>/fd` 打开的 `thread-writer-locks/<id>.lock`
//!   ∪ `rollout-*-<id>.jsonl` ∪ ① 命令行 `resume <id>`
//! - `antigravity`（可靠 · 24h）：② `/proc/<pid>/fd` 打开的 `presence/<id>.lock`
//!   ∪ `conversations/<id>.db*` ∪ ① 命令行 `--conversation` / `--resume` / `-r`
//! - `opencode`（兜底 · 7d）：① 命令行 `--session` / `-s` ∪ ④ 同引擎同 cwd + 近期写入
//! - `pi`（兜底 · 7d）：④ 同引擎（含被覆写为 `["pi"]` 的 cmdline）同 cwd + 近期写入
//! - 其他引擎（兜底 · 7d）：① 命令行 ∪ ② 已知锁 fd ∪ ④ 同引擎同 cwd + 近期写入
//!
//! Fail-Closed 约束：
//! - 无法枚举 `/proc` 根目录时返回 `Err`，调用方必须拒绝删除/恢复（按「活着」处理）；
//! - 命令行识别为某引擎但 `/proc/<pid>/fd` 不可读（如 EACCES）时，按该引擎同 cwd 保守判活。

use crate::models::AgentKind;
use crate::sessions::{validate_session_id, ZeroCopyAccountRoot};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const DEFAULT_RELIABLE_RETENTION_HOURS: u64 = 24;
pub const DEFAULT_FALLBACK_RETENTION_DAYS: u64 = 7;
pub const DEFAULT_FALLBACK_RECENT_WRITE_MINUTES: u64 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrashConfig {
    #[serde(default = "default_reliable_retention_hours")]
    pub reliable_retention_hours: u64,
    #[serde(default = "default_fallback_retention_days")]
    pub fallback_retention_days: u64,
    #[serde(default = "default_fallback_recent_write_minutes")]
    pub fallback_recent_write_minutes: u64,
}

fn default_reliable_retention_hours() -> u64 {
    DEFAULT_RELIABLE_RETENTION_HOURS
}

fn default_fallback_retention_days() -> u64 {
    DEFAULT_FALLBACK_RETENTION_DAYS
}

fn default_fallback_recent_write_minutes() -> u64 {
    DEFAULT_FALLBACK_RECENT_WRITE_MINUTES
}

impl Default for TrashConfig {
    fn default() -> Self {
        Self {
            reliable_retention_hours: DEFAULT_RELIABLE_RETENTION_HOURS,
            fallback_retention_days: DEFAULT_FALLBACK_RETENTION_DAYS,
            fallback_recent_write_minutes: DEFAULT_FALLBACK_RECENT_WRITE_MINUTES,
        }
    }
}

/// 读取 `<data_dir>/trash-config.json`；缺失或解析失败时静默返回默认值（24h / 7d / 10m）。
pub fn load_trash_config(data_dir: &Path) -> TrashConfig {
    let path = data_dir.join("trash-config.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return TrashConfig::default();
    };
    let mut cfg: TrashConfig = serde_json::from_str(&raw).unwrap_or_default();
    if cfg.reliable_retention_hours == 0 {
        cfg.reliable_retention_hours = DEFAULT_RELIABLE_RETENTION_HOURS;
    }
    if cfg.fallback_retention_days == 0 {
        cfg.fallback_retention_days = DEFAULT_FALLBACK_RETENTION_DAYS;
    }
    if cfg.fallback_recent_write_minutes == 0 {
        cfg.fallback_recent_write_minutes = DEFAULT_FALLBACK_RECENT_WRITE_MINUTES;
    }
    cfg
}

/// 经实测矩阵确认具备可靠跨拉起方式主标记的引擎（回收站保留 24 小时；其余兜底型保留 7 天）。
pub fn is_reliable_liveness_engine(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Claude | AgentKind::Codex | AgentKind::Antigravity
    )
}

pub fn retention_duration_for_agent(agent: AgentKind, cfg: &TrashConfig) -> (Duration, &'static str) {
    if is_reliable_liveness_engine(agent) {
        (
            Duration::hours(cfg.reliable_retention_hours.min(24 * 365) as i64),
            "reliable_24h",
        )
    } else {
        (
            Duration::days(cfg.fallback_retention_days.min(365) as i64),
            "fallback_7d",
        )
    }
}

pub fn liveness_basis_summary(agent: AgentKind, cfg: &TrashConfig) -> String {
    match agent {
        AgentKind::Claude => "herdr+host-proc(reliable:claude-registry+cmdline)".to_string(),
        AgentKind::Codex => "herdr+host-proc(reliable:codex-fd-lock/rollout+cmdline)".to_string(),
        AgentKind::Antigravity => {
            "herdr+host-proc(reliable:agy-fd-presence/conv-db+cmdline)".to_string()
        }
        AgentKind::Opencode => format!(
            "herdr+host-proc(fallback:cmdline+cwd-recent-{}m)",
            cfg.fallback_recent_write_minutes
        ),
        AgentKind::Pi => format!(
            "herdr+host-proc(fallback:pi-cwd-recent-{}m)",
            cfg.fallback_recent_write_minutes
        ),
        _ => format!(
            "herdr+host-proc(fallback:cmdline/fd+cwd-recent-{}m)",
            cfg.fallback_recent_write_minutes
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSessionHit {
    pub pid: u32,
    pub basis: String,
}

#[derive(Debug, Clone, Default)]
pub struct HostLivenessReport {
    /// 精确命中的活会话：`(agent, session_id) -> LiveSessionHit`
    pub live_sessions: HashMap<(AgentKind, String), LiveSessionHit>,
    /// 进程已识别为某引擎但 `/proc/<pid>/fd` / `cmdline` / `environ` 不可读（EACCES 等）→ Fail-Closed 同 cwd 保守保护
    pub unreadable_fd_cwds: HashMap<AgentKind, Vec<(Option<String>, u32)>>,
    /// 兜底 ④ 引擎在跑进程的归一化 cwd 列表
    pub fallback_proc_cwds: HashMap<AgentKind, Vec<(String, u32)>>,
    /// C554：`/proc/<pid>/cmdline` 不可读且无法判断归属引擎的扫描告警（删除/恢复入口见告警必拒删 503）
    pub scan_warnings: Vec<String>,
}

impl HostLivenessReport {
    pub fn has_scan_warnings(&self) -> bool {
        !self.scan_warnings.is_empty()
    }

    pub fn check_session_live(
        &self,
        agent: AgentKind,
        session_id: &str,
        session_cwd: Option<&str>,
        session_updated_at: Option<&str>,
        now: DateTime<Utc>,
        recent_write_minutes: u64,
    ) -> Option<LiveSessionHit> {
        if let Some(hit) = self.live_sessions.get(&(agent, session_id.to_string())) {
            return Some(hit.clone());
        }

        let norm_session_cwd = session_cwd.map(normalize_dir_str).filter(|s| !s.is_empty());

        // C541 §二.3 Fail-Closed：该引擎有进程无法读 `/proc/<pid>/fd` 时，同 cwd 会话一律按活处理
        // （若连进程 cwd 也读不到，则保守保护该引擎全部会话）。
        if let Some(entries) = self.unreadable_fd_cwds.get(&agent) {
            for (proc_cwd, pid) in entries {
                let matches = match (proc_cwd.as_deref(), norm_session_cwd.as_deref()) {
                    (None, _) => true,
                    (Some(_), None) => true,
                    (Some(pc), Some(sc)) => paths_match_cwd(pc, sc),
                };
                if matches {
                    return Some(LiveSessionHit {
                        pid: *pid,
                        basis: format!("unreadable-proc-fd-fail-closed(pid={pid})"),
                    });
                }
            }
        }

        // 兜底 ④：仅对非可靠主标记引擎启用（同引擎同目录且近期有写入）
        if !is_reliable_liveness_engine(agent) {
            if let (Some(entries), Some(sc)) =
                (self.fallback_proc_cwds.get(&agent), norm_session_cwd.as_deref())
            {
                let is_recent = session_updated_at
                    .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                    .map(|dt| {
                        let age = now.signed_duration_since(dt.with_timezone(&Utc));
                        age <= Duration::minutes(recent_write_minutes as i64)
                    })
                    .unwrap_or(false);
                if is_recent {
                    for (proc_cwd, pid) in entries {
                        if paths_match_cwd(proc_cwd, sc) {
                            return Some(LiveSessionHit {
                                pid: *pid,
                                basis: format!("fallback-cwd-recent-write(pid={pid})"),
                            });
                        }
                    }
                }
            }
        }

        None
    }
}

fn normalize_dir_str(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn paths_match_cwd(proc_cwd: &str, session_cwd: &str) -> bool {
    if proc_cwd.is_empty() || session_cwd.is_empty() {
        return false;
    }
    proc_cwd == session_cwd
}

/// 从 `/proc/<pid>/stat` 提取 `(comm, starttime)`；正确处理 `comm` 内含空格或括号。
fn parse_proc_stat(stat_text: &str) -> Option<(String, String)> {
    let lparen = stat_text.find('(')?;
    let rparen = stat_text.rfind(')')?;
    if rparen <= lparen {
        return None;
    }
    let comm = stat_text[lparen + 1..rparen].to_string();
    let after = stat_text.get(rparen + 1..)?.trim();
    // field 3 (state) is index 0; field 22 (starttime) is index 19.
    let fields: Vec<&str> = after.split_whitespace().collect();
    let starttime = fields.get(19)?.to_string();
    Some((comm, starttime))
}

fn is_proc_gone_error(err: &std::io::Error) -> bool {
    err.kind() == ErrorKind::NotFound || err.raw_os_error() == Some(3) /* ESRCH */
}

fn read_proc_cmdline(proc_pid_dir: &Path) -> std::io::Result<Vec<String>> {
    let raw = fs::read(proc_pid_dir.join("cmdline"))?;
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let parts: Vec<String> = raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    Ok(parts)
}

fn basename_lower(tok: &str) -> String {
    Path::new(tok)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(tok)
        .trim()
        .to_ascii_lowercase()
}

fn classify_process_agent(cmdline: &[String], comm: Option<&str>) -> Option<AgentKind> {
    if cmdline.is_empty() {
        return match comm.map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("claude") | Some("claude-code") => Some(AgentKind::Claude),
            Some("codex") => Some(AgentKind::Codex),
            Some("agy") | Some("antigravity") => Some(AgentKind::Antigravity),
            Some("opencode") => Some(AgentKind::Opencode),
            Some("pi") => Some(AgentKind::Pi),
            Some("kimi") | Some("kimi-code") => Some(AgentKind::Kimi),
            Some("omp") => Some(AgentKind::Omp),
            Some("zcode") => Some(AgentKind::Zcode),
            _ => None,
        };
    }

    let first = basename_lower(&cmdline[0]);
    let second = cmdline.get(1).map(|s| basename_lower(s));

    // Ignore codex helper binaries (mcp/code-mode-host) that don't own sessions
    if first.starts_with("codex-computer-use") || first.starts_with("codex-code-mode") {
        return None;
    }

    // Shell / runtime wrappers: e.g. `node /path/to/pi ...` or `bash .../codex-pane-launch.sh ...`
    let target = if matches!(first.as_str(), "node" | "bun" | "deno" | "python" | "python3") {
        second.as_deref().unwrap_or(first.as_str())
    } else {
        first.as_str()
    };

    match target {
        "claude" | "claude-code" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "agy" | "antigravity" => Some(AgentKind::Antigravity),
        "opencode" => Some(AgentKind::Opencode),
        "pi" => Some(AgentKind::Pi),
        "kimi" | "kimi-code" => Some(AgentKind::Kimi),
        "omp" => Some(AgentKind::Omp),
        "zcode" => Some(AgentKind::Zcode),
        _ => None,
    }
}

fn extract_flag_value(argv: &[String], flags: &[&str]) -> Option<String> {
    let mut i = 1usize;
    while i < argv.len() {
        let tok = argv[i].trim();
        for &flag in flags {
            if tok == flag {
                if let Some(next) = argv.get(i + 1) {
                    let val = next.trim();
                    if !val.is_empty() && !val.starts_with('-') {
                        return Some(val.to_string());
                    }
                }
            } else if let Some(rest) = tok.strip_prefix(&format!("{flag}=")) {
                let val = rest.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
        i += 1;
    }
    None
}

fn looks_like_uuid(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        let expected_dash = matches!(idx, 8 | 13 | 18 | 23);
        if expected_dash {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn extract_trailing_uuid(stem: &str) -> Option<String> {
    if stem.len() < 36 {
        return None;
    }
    let tail = &stem[stem.len() - 36..];
    if looks_like_uuid(tail) {
        Some(tail.to_string())
    } else {
        None
    }
}

fn extract_cmdline_session_id(agent: AgentKind, argv: &[String]) -> Option<String> {
    let raw = match agent {
        AgentKind::Claude => extract_flag_value(argv, &["--resume", "-r"]),
        AgentKind::Antigravity => {
            extract_flag_value(argv, &["--conversation", "--resume", "-r"])
        }
        AgentKind::Opencode => extract_flag_value(argv, &["--session", "-s"]),
        AgentKind::Kimi => extract_flag_value(argv, &["--session", "-S"]),
        AgentKind::Pi => extract_flag_value(argv, &["--session", "--session-id"]).map(|v| {
            // `--session` may be a path to `<ts>_<uuid>.jsonl` or a bare id
            let stem = Path::new(&v)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&v);
            extract_trailing_uuid(stem).unwrap_or_else(|| stem.to_string())
        }),
        AgentKind::Codex => {
            let mut found = None;
            let mut saw_resume = false;
            for tok in argv.iter().skip(1) {
                if !saw_resume {
                    if tok == "resume" {
                        saw_resume = true;
                    }
                    continue;
                }
                if !tok.starts_with('-') && looks_like_uuid(tok) {
                    found = Some(tok.clone());
                    break;
                }
            }
            found
        }
        _ => None,
    }?;
    validate_session_id(&raw).ok()
}

fn extract_fd_session_hit(agent: AgentKind, target_path: &Path) -> Option<(String, &'static str)> {
    let normalized = target_path.to_string_lossy().replace('\\', "/");
    let file_name = target_path.file_name()?.to_str()?;
    match agent {
        AgentKind::Codex => {
            if normalized.contains("/thread-writer-locks/") && file_name.ends_with(".lock") {
                let stem = file_name.strip_suffix(".lock")?;
                let sid = validate_session_id(stem).ok()?;
                return Some((sid, "codex-fd-lock"));
            }
            if file_name.starts_with("rollout-") && file_name.ends_with(".jsonl") {
                let stem = file_name.strip_suffix(".jsonl")?;
                let uuid = extract_trailing_uuid(stem)?;
                let sid = validate_session_id(&uuid).ok()?;
                return Some((sid, "codex-fd-rollout"));
            }
            None
        }
        AgentKind::Antigravity => {
            if normalized.contains("/presence/") && file_name.ends_with(".lock") {
                let stem = file_name.strip_suffix(".lock")?;
                let sid = validate_session_id(stem).ok()?;
                return Some((sid, "agy-fd-presence"));
            }
            if normalized.contains("/conversations/") {
                let stem = file_name
                    .strip_suffix(".db-wal")
                    .or_else(|| file_name.strip_suffix(".db-shm"))
                    .or_else(|| file_name.strip_suffix(".db"))?;
                let sid = validate_session_id(stem).ok()?;
                return Some((sid, "agy-fd-conversation-db"));
            }
            None
        }
        AgentKind::Kimi => {
            if normalized.contains("/locks/sessions/") && file_name.ends_with(".lock") {
                let stem = file_name.strip_suffix(".lock")?;
                let sid = validate_session_id(stem).ok()?;
                return Some((sid, "kimi-fd-lock"));
            }
            None
        }
        _ => None,
    }
}

fn extract_fd_session_hit_any(target_path: &Path) -> Option<(AgentKind, String, &'static str)> {
    for agent in [AgentKind::Codex, AgentKind::Antigravity, AgentKind::Kimi] {
        if let Some((sid, kind)) = extract_fd_session_hit(agent, target_path) {
            return Some((agent, sid, kind));
        }
    }
    None
}

fn read_proc_env_var_from_dir(proc_pid_dir: &Path, key: &str) -> std::io::Result<Option<String>> {
    let raw = fs::read(proc_pid_dir.join("environ"))?;
    let prefix = format!("{key}=");
    for part in raw.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(part);
        if let Some(val) = s.strip_prefix(&prefix) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_string()));
            }
        }
    }
    Ok(None)
}

/// 扫描宿主进程与 Claude 进程登记文件，产出统一判活快照。
/// - `proc_root` 可注入 fake `/proc` 根用于单测；生产传入 `Path::new("/proc")`。
/// - 读取 `proc_root` 失败返回 `Err`（Fail-Closed）。
pub fn scan_host_liveness(
    proc_root: &Path,
    user_home: &Path,
    account_roots: &[ZeroCopyAccountRoot],
    instance_dirs: &[PathBuf],
) -> Result<HostLivenessReport> {
    let entries = fs::read_dir(proc_root)
        .with_context(|| format!("无法读取进程目录 {}（Fail-Closed）", proc_root.display()))?;

    let mut report = HostLivenessReport::default();
    let mut pid_starttimes: HashMap<u32, String> = HashMap::new();
    let mut proc_claude_config_dirs: Vec<PathBuf> = Vec::new();

    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        let Ok(pid) = fname_str.parse::<u32>() else {
            continue;
        };
        let pid_dir = entry.path();

        let stat_info = fs::read_to_string(pid_dir.join("stat"))
            .ok()
            .and_then(|s| parse_proc_stat(&s));
        if let Some((_, ref start)) = stat_info {
            pid_starttimes.insert(pid, start.clone());
        }

        let (cmdline, cmdline_unreadable_err) = match read_proc_cmdline(&pid_dir) {
            Ok(parts) => (parts, None),
            Err(err) if is_proc_gone_error(&err) => continue,
            Err(err) => (Vec::new(), Some(err)),
        };
        let comm = stat_info.as_ref().map(|(c, _)| c.as_str());
        let Some(agent) = classify_process_agent(&cmdline, comm) else {
            // C554：cmdline 不可读且连引擎也无法识别时，不得静默跳过：
            // 仍扫描可读 fd 提取已知锁/会话文件，并记入 scan_warnings 使删除/恢复入口 503 Fail-Closed。
            if let Some(err) = cmdline_unreadable_err {
                if let Ok(fd_entries) = fs::read_dir(pid_dir.join("fd")) {
                    for fd_entry in fd_entries.flatten() {
                        if let Ok(target) = fs::read_link(fd_entry.path()) {
                            if let Some((fd_agent, sid, kind)) = extract_fd_session_hit_any(&target)
                            {
                                report
                                    .live_sessions
                                    .entry((fd_agent, sid))
                                    .or_insert_with(|| LiveSessionHit {
                                        pid,
                                        basis: format!("{kind}(pid={pid})"),
                                    });
                            }
                        }
                    }
                }
                report
                    .scan_warnings
                    .push(format!("pid={pid} cmdline 不可读且无法判断归属引擎: {err}"));
            }
            continue;
        };

        let proc_cwd = fs::read_link(pid_dir.join("cwd"))
            .ok()
            .map(|p| normalize_dir_str(&p.to_string_lossy()))
            .filter(|s| !s.is_empty());

        // C554：已确认引擎但 cmdline 不可读 → 按同 cwd 保守判活（Fail-Closed），且不跳过后续 fd/environ 检查
        if cmdline_unreadable_err.is_some() {
            report
                .unreadable_fd_cwds
                .entry(agent)
                .or_default()
                .push((proc_cwd.clone(), pid));
        }

        // ① 命令行提取会话 id
        if !cmdline.is_empty() {
            if let Some(sid) = extract_cmdline_session_id(agent, &cmdline) {
                report
                    .live_sessions
                    .entry((agent, sid))
                    .or_insert_with(|| LiveSessionHit {
                        pid,
                        basis: format!("cmdline(pid={pid})"),
                    });
            }
        }

        // ② 扫描 `/proc/<pid>/fd`；若不可读（EACCES 等）则按 C541 §二.3 登记 Fail-Closed 保护
        let fd_dir = pid_dir.join("fd");
        match fs::read_dir(&fd_dir) {
            Ok(fd_entries) => {
                for fd_entry in fd_entries.flatten() {
                    if let Ok(target) = fs::read_link(fd_entry.path()) {
                        if let Some((sid, kind)) = extract_fd_session_hit(agent, &target) {
                            report
                                .live_sessions
                                .entry((agent, sid))
                                .or_insert_with(|| LiveSessionHit {
                                    pid,
                                    basis: format!("{kind}(pid={pid})"),
                                });
                        }
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                // 进程瞬间退出或未建 fd 目录，跳过
            }
            Err(_) => {
                // 权限不足等无法读取 fd：对该引擎同 cwd 会话按活处理（Fail-Closed）
                report
                    .unreadable_fd_cwds
                    .entry(agent)
                    .or_default()
                    .push((proc_cwd.clone(), pid));
            }
        }

        // C547：对识别为 claude 的进程读取 `/proc/<pid>/environ` 中的 `CLAUDE_CONFIG_DIR`，
        // 覆盖 Ovis `~/.claude-<名字>` 或用户手动设置的未登记配置目录；读不到 environ 时 Fail-Closed。
        if agent == AgentKind::Claude {
            match read_proc_env_var_from_dir(&pid_dir, "CLAUDE_CONFIG_DIR") {
                Ok(Some(dir)) => proc_claude_config_dirs.push(PathBuf::from(dir)),
                Ok(None) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(_) => {
                    report
                        .unreadable_fd_cwds
                        .entry(AgentKind::Claude)
                        .or_default()
                        .push((proc_cwd.clone(), pid));
                }
            }
        }

        // ④ 兜底型引擎记录在跑进程 cwd
        if !is_reliable_liveness_engine(agent) {
            if let Some(cwd) = proc_cwd {
                report
                    .fallback_proc_cwds
                    .entry(agent)
                    .or_default()
                    .push((cwd, pid));
            }
        }
    }

    // ③ Claude 进程登记文件 `<config_dir>/sessions/<pid>.json`（覆盖宿主 + 全部副本 + 隔离实例目录）
    let mut claude_dirs: Vec<PathBuf> = vec![
        user_home.join(".claude"),
        user_home.join(".config").join("claude"),
    ];
    for r in account_roots {
        if r.agent == AgentKind::Claude {
            claude_dirs.push(r.account_dir.clone());
        }
    }
    for dir in instance_dirs {
        claude_dirs.push(dir.clone());
    }
    claude_dirs.extend(proc_claude_config_dirs);
    let mut seen_dirs: HashSet<String> = HashSet::new();
    for claude_dir in claude_dirs {
        let norm = normalize_dir_str(&claude_dir.to_string_lossy());
        if !seen_dirs.insert(norm) {
            continue;
        }
        let sessions_dir = claude_dir.join("sessions");
        let Ok(reg_entries) = fs::read_dir(&sessions_dir) else {
            continue;
        };
        for reg_entry in reg_entries.flatten() {
            let path = reg_entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(pid_u64) = val.get("pid").and_then(Value::as_u64) else {
                continue;
            };
            let Ok(pid) = u32::try_from(pid_u64) else {
                continue;
            };
            let Some(sid_raw) = val.get("sessionId").and_then(Value::as_str) else {
                continue;
            };
            let Ok(sid) = validate_session_id(sid_raw) else {
                continue;
            };
            let reg_proc_start = val
                .get("procStart")
                .and_then(|v| {
                    v.as_str()
                        .map(|s| s.trim().to_string())
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty());

            // 严格核对 pid 存活且 `procStart` 与 `/proc/<pid>/stat` 第 22 字段一致（防 PID 复用）
            let Some(actual_start) = pid_starttimes.get(&pid) else {
                continue;
            };
            if let Some(expected_start) = reg_proc_start {
                if expected_start != *actual_start {
                    continue;
                }
            } else {
                continue;
            }

            report
                .live_sessions
                .entry((AgentKind::Claude, sid))
                .or_insert_with(|| LiveSessionHit {
                    pid,
                    basis: format!("claude-registry(pid={pid})"),
                });
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::tempdir;

    fn make_fake_stat(pid: u32, comm: &str, starttime: &str) -> String {
        // pid (comm) state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime cutime cstime priority nice num_threads itrealvalue starttime
        format!("{pid} ({comm}) S 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {starttime} 0 0")
    }

    fn create_fake_proc(
        proc_root: &Path,
        pid: u32,
        comm: &str,
        starttime: &str,
        cmdline: &[&str],
        cwd: &Path,
        fds: &[(&str, &Path)],
    ) {
        let dir = proc_root.join(pid.to_string());
        fs::create_dir_all(dir.join("fd")).unwrap();
        fs::write(dir.join("stat"), make_fake_stat(pid, comm, starttime)).unwrap();
        let mut cmd_bytes = Vec::new();
        for tok in cmdline {
            cmd_bytes.extend_from_slice(tok.as_bytes());
            cmd_bytes.push(0);
        }
        fs::write(dir.join("cmdline"), cmd_bytes).unwrap();
        symlink(cwd, dir.join("cwd")).unwrap();
        for (fd_num, target) in fds {
            symlink(target, dir.join("fd").join(fd_num)).unwrap();
        }
    }

    #[test]
    fn claude_registry_matches_live_pid_rejects_pid_reuse_and_tracks_in_process_sid_change() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let sub_acct = tmp.path().join("accounts/claude-sub");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        fs::create_dir_all(sub_acct.join("sessions")).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        // 宿主活进程 pid 1001，procStart=55555
        create_fake_proc(
            &proc_root,
            1001,
            "claude",
            "55555",
            &["/usr/local/bin/claude", "--model", "haiku"],
            &workdir,
            &[],
        );
        // 副号活进程 pid 1002，procStart=66666（SDK 方式）
        create_fake_proc(
            &proc_root,
            1002,
            "claude",
            "66666",
            &["/usr/local/bin/claude", "--input-format", "stream-json"],
            &workdir,
            &[],
        );
        // PID 复用进程 pid 1003：新进程 starttime=99999，登记文件仍是旧的 11111
        create_fake_proc(
            &proc_root,
            1003,
            "claude",
            "99999",
            &["/usr/local/bin/claude"],
            &workdir,
            &[],
        );

        let reg_1001 = home.join(".claude/sessions/1001.json");
        fs::write(
            &reg_1001,
            r#"{"pid":1001,"sessionId":"sid-old-1001","procStart":"55555","entrypoint":"cli"}"#,
        )
        .unwrap();
        fs::write(
            sub_acct.join("sessions/1002.json"),
            r#"{"pid":1002,"sessionId":"sid-sub-sdk","procStart":"66666","entrypoint":"sdk-ts"}"#,
        )
        .unwrap();
        fs::write(
            home.join(".claude/sessions/1003.json"),
            r#"{"pid":1003,"sessionId":"sid-reused-pid","procStart":"11111"}"#,
        )
        .unwrap();

        let roots = vec![ZeroCopyAccountRoot {
            agent: AgentKind::Claude,
            account_dir: sub_acct.clone(),
            is_host_default: false,
            profile_id: Some("p-sub-1".to_string()),
            profile_name: "Claude Sub".to_string(),
        }];
        let report = scan_host_liveness(&proc_root, &home, &roots, &[]).unwrap();
        let now = Utc::now();
        assert!(report
            .check_session_live(AgentKind::Claude, "sid-old-1001", None, None, now, 10)
            .is_some());
        assert!(report
            .check_session_live(AgentKind::Claude, "sid-sub-sdk", None, None, now, 10)
            .is_some());
        // PID 复用：procStart 不一致必须判死
        assert!(report
            .check_session_live(AgentKind::Claude, "sid-reused-pid", None, None, now, 10)
            .is_none());

        // C541 §二.2：同一进程内 /clear 或 /resume 改写 sessionId 后，仅新 id 算活、旧 id 不再算活
        fs::write(
            &reg_1001,
            r#"{"pid":1001,"sessionId":"sid-new-after-clear","procStart":"55555"}"#,
        )
        .unwrap();
        let report2 = scan_host_liveness(&proc_root, &home, &roots, &[]).unwrap();
        assert!(report2
            .check_session_live(AgentKind::Claude, "sid-old-1001", None, None, now, 10)
            .is_none());
        assert!(report2
            .check_session_live(AgentKind::Claude, "sid-new-after-clear", None, None, now, 10)
            .is_some());
    }

    #[test]
    fn codex_and_agy_detect_fd_locks_rollouts_acp_db_and_cmdline() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        let cx_t1 = "01a26599-c2f9-7062-84b3-aa7562beb422";
        let cx_t2 = "01a26599-ebbf-7740-9043-1f874b380591";
        let cx_remote = "01a25304-a9a0-7cb0-98bb-6a2c6ff48519";
        let agy_tui = "ff0ec51b-1ea6-48e1-943c-17e0d6da64c1";
        let agy_acp = "9014da50-7052-476c-829d-fb4d42e4df5b";

        let lock1 = home.join(format!(".codex/thread-writer-locks/{cx_t1}.lock"));
        let rollout2 = home.join(format!(
            ".codex/sessions/2026/12/11/rollout-2026-12-11T22-55-15-{cx_t2}.jsonl"
        ));
        let presence = home.join(format!(".gemini/antigravity-cli/presence/{agy_tui}.lock"));
        let conv_db = home.join(format!(".gemini/antigravity-cli/conversations/{agy_acp}.db"));

        create_fake_proc(
            &proc_root,
            2001,
            "codex",
            "100",
            &["/usr/local/bin/codex", "app-server"],
            &workdir,
            &[("39", &lock1), ("61", &rollout2)],
        );
        create_fake_proc(
            &proc_root,
            2002,
            "codex",
            "101",
            &["/usr/local/bin/codex", "--remote", "unix:///tmp/c.sock", "resume", cx_remote],
            &workdir,
            &[],
        );
        create_fake_proc(
            &proc_root,
            2003,
            "agy",
            "102",
            &["/usr/local/bin/agy"],
            &workdir,
            &[("54", &presence)],
        );
        create_fake_proc(
            &proc_root,
            2004,
            "agy",
            "103",
            &["/usr/local/bin/agy", "acp"],
            &workdir,
            &[("43", &conv_db)],
        );

        let report = scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
        let now = Utc::now();
        assert!(report.check_session_live(AgentKind::Codex, cx_t1, None, None, now, 10).is_some());
        assert!(report.check_session_live(AgentKind::Codex, cx_t2, None, None, now, 10).is_some());
        assert!(report.check_session_live(AgentKind::Codex, cx_remote, None, None, now, 10).is_some());
        assert!(report.check_session_live(AgentKind::Antigravity, agy_tui, None, None, now, 10).is_some());
        assert!(report.check_session_live(AgentKind::Antigravity, agy_acp, None, None, now, 10).is_some());
        assert!(report.check_session_live(AgentKind::Codex, "01a20000-0000-0000-0000-000000000000", None, None, now, 10).is_none());
    }

    #[test]
    fn pi_fallback_recent_write_and_unreadable_fd_fail_closed() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let workdir = tmp.path().join("work-pi");
        let otherdir = tmp.path().join("other");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        fs::create_dir_all(&otherdir).unwrap();

        // pi 覆写 process.title 后 cmdline 仅剩 ["pi"]
        create_fake_proc(&proc_root, 3001, "pi", "200", &["pi"], &workdir, &[]);
        // codex 进程 fd 目录不可读（模拟 EACCES）→ Fail-Closed 保护同 cwd 会话
        create_fake_proc(&proc_root, 3002, "codex", "201", &["codex"], &workdir, &[]);
        let fd_dir = proc_root.join("3002/fd");
        fs::set_permissions(&fd_dir, fs::Permissions::from_mode(0o000)).unwrap();

        let report = scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
        // 恢复权限以便 tempdir 清理
        let _ = fs::set_permissions(&fd_dir, fs::Permissions::from_mode(0o700));

        let now = Utc::now();
        let recent = (now - Duration::minutes(3)).to_rfc3339();
        let stale = (now - Duration::minutes(30)).to_rfc3339();

        // Pi 同 cwd + 3 分钟内写入 → 判活；30 分钟前写入 → 判死；不同 cwd → 判死
        assert!(report
            .check_session_live(AgentKind::Pi, "pi-sid-1", Some(&workdir.to_string_lossy()), Some(&recent), now, 10)
            .is_some());
        assert!(report
            .check_session_live(AgentKind::Pi, "pi-sid-2", Some(&workdir.to_string_lossy()), Some(&stale), now, 10)
            .is_none());
        assert!(report
            .check_session_live(AgentKind::Pi, "pi-sid-3", Some(&otherdir.to_string_lossy()), Some(&recent), now, 10)
            .is_none());

        // Codex fd 不可读 → 同 cwd 保守判活，不同 cwd 不误伤
        assert!(report
            .check_session_live(AgentKind::Codex, "cx-any", Some(&workdir.to_string_lossy()), None, now, 10)
            .is_some());
        assert!(report
            .check_session_live(AgentKind::Codex, "cx-other", Some(&otherdir.to_string_lossy()), None, now, 10)
            .is_none());
    }

    #[test]
    fn missing_proc_root_returns_err_fail_closed() {
        let tmp = tempdir().unwrap();
        let missing = tmp.path().join("no-such-proc");
        assert!(scan_host_liveness(&missing, tmp.path(), &[], &[]).is_err());
    }

    #[test]
    fn claude_unregistered_config_dir_from_proc_environ_is_detected_live() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let unreg_dir = tmp.path().join("ovis-claude-work");
        let workdir = tmp.path().join("work");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(unreg_dir.join("sessions")).unwrap();
        fs::create_dir_all(&workdir).unwrap();

        create_fake_proc(
            &proc_root,
            4001,
            "claude",
            "77777",
            &["/usr/local/bin/claude"],
            &workdir,
            &[],
        );
        let env_bytes = format!("HOME={}\0CLAUDE_CONFIG_DIR={}\0", home.display(), unreg_dir.display());
        fs::write(proc_root.join("4001/environ"), env_bytes.as_bytes()).unwrap();
        fs::write(
            unreg_dir.join("sessions/4001.json"),
            r#"{"pid":4001,"sessionId":"sid-unreg-ovis","procStart":"77777","entrypoint":"cli"}"#,
        )
        .unwrap();

        let report = scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
        assert!(report
            .check_session_live(AgentKind::Claude, "sid-unreg-ovis", None, None, Utc::now(), 10)
            .is_some());
    }

    #[test]
    fn unreadable_cmdline_checks_fd_protects_known_cwd_and_warns_unknown_engine() {
        let tmp = tempdir().unwrap();
        let proc_root = tmp.path().join("proc");
        let home = tmp.path().join("home");
        let work_cx = tmp.path().join("work-codex");
        let other_dir = tmp.path().join("other-dir");
        fs::create_dir_all(&proc_root).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work_cx).unwrap();
        fs::create_dir_all(&other_dir).unwrap();

        let cx_locked = "019d0000-0000-7000-8000-000000001111";
        let unknown_locked = "019d0000-0000-7000-8000-000000002222";

        // 1. 已知引擎（stat comm = codex），cmdline 不可读但 fd 锁可读
        let cx_lock_path = home.join(format!(".codex/thread-writer-locks/{cx_locked}.lock"));
        create_fake_proc(
            &proc_root,
            5001,
            "codex",
            "88881",
            &["codex"],
            &work_cx,
            &[("10", cx_lock_path.as_path())],
        );
        let cmd1 = proc_root.join("5001/cmdline");
        fs::set_permissions(&cmd1, fs::Permissions::from_mode(0o000)).unwrap();

        let report_known = scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
        let _ = fs::set_permissions(&cmd1, fs::Permissions::from_mode(0o600));

        let now = Utc::now();
        // fd 主标记直接命中
        assert!(report_known
            .check_session_live(AgentKind::Codex, cx_locked, None, None, now, 10)
            .is_some());
        // 同 cwd 其他 codex 会话因 cmdline 不可读也受 Fail-Closed 保护
        assert!(report_known
            .check_session_live(
                AgentKind::Codex,
                "019d0000-0000-7000-8000-000000009999",
                Some(&work_cx.to_string_lossy()),
                None,
                now,
                10
            )
            .is_some());
        // 不同 cwd 不误伤，且已知引擎不产生未知告警
        assert!(report_known
            .check_session_live(
                AgentKind::Codex,
                "019d0000-0000-7000-8000-000000009999",
                Some(&other_dir.to_string_lossy()),
                None,
                now,
                10
            )
            .is_none());
        assert!(!report_known.has_scan_warnings());

        // 2. 连引擎都判断不了（stat comm = node），cmdline 不可读 → 既扫出可读 fd，又记 scan_warnings
        let unk_lock_path = home.join(format!(".codex/thread-writer-locks/{unknown_locked}.lock"));
        create_fake_proc(
            &proc_root,
            5002,
            "node",
            "88882",
            &["node", "wrapped"],
            &other_dir,
            &[("10", unk_lock_path.as_path())],
        );
        let cmd2 = proc_root.join("5002/cmdline");
        fs::set_permissions(&cmd2, fs::Permissions::from_mode(0o000)).unwrap();

        let report_unknown = scan_host_liveness(&proc_root, &home, &[], &[]).unwrap();
        let _ = fs::set_permissions(&cmd2, fs::Permissions::from_mode(0o600));

        assert!(report_unknown
            .check_session_live(AgentKind::Codex, unknown_locked, None, None, now, 10)
            .is_some());
        assert!(
            report_unknown.has_scan_warnings(),
            "未知引擎 cmdline 不可读必须记入 scan_warnings"
        );
    }
}
