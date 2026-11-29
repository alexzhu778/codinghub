//! 阶段 064 S1 — Antigravity 隐藏 `tmux` 额度监控：CodingHub 私有四级树与
//! 热更新名单单看门狗（D-018）+ `/usage` 抓屏解析（I-101 真值重绘判定）。
//!
//! 全部已登录 Antigravity 账号卡共享一个 CodingHub 私有 tmux 簇四级树：
//! socket `-L codinghub`（[`TMUX_SOCKET`]）→ session `quota`
//!（[`TMUX_QUOTA_SESSION`]）→ window `agy`（[`TMUX_AGY_WINDOW`]）→ 每账号
//! 1 个 pane，以 pane 用户变量 `@codinghub_account=<id8>` 精确绑定；窗口恒
//! `window-size manual` + `even-vertical`，高度 `40*N + (N-1)`，保证每个
//! pane 恒 `200×40` 零折行。任何建窗/建 pane 前先干净
//! `start-server \; set-option -s exit-empty off`（[`ensure_clean_tmux_server`]），
//! 使共享 tmux server 自身 `/proc/<pid>/cmdline` 永不含账号目录：关单个
//! pane 后即可安全删账号目录，**绝不对主 `-L codinghub` 执行 `kill-server`**。
//! 唯一 1 个后台看门狗协程每轮热读 `tmux-quota-roster.json`（0600 原子
//! 读写，零凭据/零邮箱）做 pane 级误删自愈；正常删卡走「① 摘名单+内存守卫
//! → ② 精准杀 pane（同步 best-effort 清旧版 `codinghub-quota-*` 残留）→
//! ③ `/proc` 占用检查 → ④ 删目录与 DB」四步序防竞态
//!（[`begin_profile_deletion`] + `api/profiles.rs::delete_profile`）。
//! 配额快照仅由用户触发的配额查询按需抓屏：`send-keys "/usage"` +
//! `capture-pane -p` + 纯函数解析（I-101：真值重绘稳定观察与过期旧缓存
//! 静默补刷）。全程零外部网络、绝不触碰 OAuth 刷新链路。

use crate::api::AppState;
use crate::db::ProfileRow;
use crate::models::{
    AgentKind, AgyQuotaMonitorSession, QuotaSnapshot, QuotaWindow, SecretPayload,
};
use crate::providers::antigravity::{
    build_account_env, inspect_account_home, resolve_account_home,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as TokioMutex;

/// CodingHub 私有 tmux 簇 socket 名（D-018 四级树第 1 级 `-L`；旧版
/// `codinghub-quota-<id8>` / `codinghub-quota` 同名残留仅作升级清理目标）。
pub const TMUX_SOCKET: &str = "codinghub";
/// 单测隔离用主环境变量：覆盖 tmux socket 名（064 S1 优先级最高）。
const TMUX_SOCKET_ENV: &str = "AGENT_PANEL_TMUX_SOCKET";
/// 兼容旧版（062）单测隔离环境变量：`AGENT_PANEL_TMUX_SOCKET` 未设置时回退。
const LEGACY_TMUX_SOCKET_ENV: &str = "AGENT_PANEL_AGY_TMUX_SOCKET";
/// 功能层 session 名（四级树第 2 级）：专职会话额度查询；未来其他功能可同级
/// 新增 session。
pub const TMUX_QUOTA_SESSION: &str = "quota";
/// Agent 层 window 名（四级树第 3 级）：Antigravity 监控窗口；未来其他需
/// tmux 监控的 Agent 同级新增 window。
pub const TMUX_AGY_WINDOW: &str = "agy";
/// pane 账号绑定用户变量（四级树第 4 级）：`@codinghub_account=<id8>` 精确
/// 绑定账号，pane 级精准路由/摘除全靠它。
pub const TMUX_PANE_ACCOUNT_OPTION: &str = "@codinghub_account";
/// 热更新名单文件名（位于 data_dir 下，`0600` 原子读写，零凭据/零邮箱）。
pub const QUOTA_ROSTER_FILE: &str = "tmux-quota-roster.json";
/// 旧版（062）每账号独立 socket 前缀 `codinghub-quota-<id8>`；更早期共享
/// socket 同名（无 `-<id8>` 后缀）。仅用于平滑升级残留清理，绝不经它建会话。
const LEGACY_QUOTA_SOCKET_PREFIX: &str = "codinghub-quota";
/// agy TUI 主界面就绪标志：单独的输入提示行，或底部 `… for shortcuts` 说明。
const READY_PROMPT_LINE: &str = ">";
const READY_FOOTER_HINT: &str = "for shortcuts";
/// `/usage` 面板标题行（抓屏有效性判定）。
const USAGE_PANEL_TITLE: &str = "Models & Quota";
/// 抓屏成功标志：任一出现即视为拿到了配额面板（含未来新增分组的情况）。
const SCREEN_READY_MARKERS: [&str; 3] = ["Weekly Limit", "Five Hour Limit", "Models & Quota"];
/// 监控会话窗格尺寸（200×40：放宽列宽，减少 /usage 详情长句折行截断）。
const MONITOR_PANE_WIDTH: &str = "200";
const MONITOR_PANE_HEIGHT: &str = "40";
/// I-101（C050）：`/usage` 真值重绘稳定观察参数（生产值）——未观测到重绘
/// 前至少观察 `USAGE_STABILIZE_MIN_WAIT_MS`（根治 2×300ms=600ms 早退误吃
/// 旧缓存帧），到 `USAGE_STABILIZE_MAX_WAIT_MS` 兑底。
const USAGE_STABILIZE_STEP_MS: u64 = 300;
const USAGE_STABILIZE_MIN_WAIT_MS: u64 = 2_500;
const USAGE_STABILIZE_MAX_WAIT_MS: u64 = 4_500;
/// I-101：命中过期旧缓存特征时同次查询内静默补刷一次的总等待上限。
const USAGE_REFILL_BUDGET_MS: u64 = 2_500;
/// I-101（C050 修正）：补刷后稳定观察的真值重绘最小观察（min_wait 基准）。
/// 自补发 `/usage` 起算——等面板阶段已计入最小观察，面板出现后剩余的
/// min_wait = 本值饱和减去面板等待耗时（见 [`refill_stabilize_window`]）。
const USAGE_REFILL_STABILIZE_MIN_WAIT_MS: u64 = 1_200;
/// 分组显示名（与屏幕原文全大写分组头一致；由 `Models within this group:`
/// 的模型名关键词推导）。注意窗口 `id` 经 [`group_slug`] 归一化，不受显示名
/// 拼写影响（前端 `QuotaBars.tsx` 按 `win.group` 插分组头、按 `id` 匹配窗口）。
const GROUP_GEMINI: &str = "GEMINI MODELS";
const GROUP_CLAUDE_GPT: &str = "CLAUDE AND GPT MODELS";

/// tmux socket 名路由（D-018）：优先 `AGENT_PANEL_TMUX_SOCKET`（非空 trim，
/// 单测隔离），次选旧 `AGENT_PANEL_AGY_TMUX_SOCKET`（非空 trim，兼容 062
/// 单测），否则默认 [`TMUX_SOCKET`]（`"codinghub"`）。
pub fn tmux_socket() -> String {
    for key in [TMUX_SOCKET_ENV, LEGACY_TMUX_SOCKET_ENV] {
        if let Ok(value) = std::env::var(key) {
            let trimmed = value.trim().to_string();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    TMUX_SOCKET.to_string()
}

/// 四级树 `session:window` 目标（即 `"quota:agy"`）：pane 级操作统一瞄准它。
pub fn quota_window_target() -> String {
    format!("{TMUX_QUOTA_SESSION}:{TMUX_AGY_WINDOW}")
}

/// 账号卡 id8：`profile_id` 过滤 ASCII 字母数字取前 8 位小写。`quota:agy`
/// 内 pane 标签 `@codinghub_account=<id8>` 与旧版 `codinghub-quota-<id8>`
/// socket 后缀共用同一 id8。
pub fn profile_id8(profile_id: &str) -> String {
    profile_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase()
}

/// 旧版（062）固定 session 名：`agy-quota-<id8>`（id8 见 [`profile_id8`]）。
/// 064 S1 起仅用于日志与旧版 `codinghub-quota-<id8>` / `codinghub-quota`
/// 残留平滑清理，不再新建任何会话。
pub fn session_name_for_profile(profile_id: &str) -> String {
    format!("agy-quota-{}", profile_id8(profile_id))
}

/// 每账号异步锁：防止并发刷新/重启抢同一个 tmux 窗格。
pub fn per_profile_tmux_lock(profile_id: &str) -> Arc<TokioMutex<()>> {
    static LOCKS: OnceLock<StdMutex<HashMap<String, Arc<TokioMutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| StdMutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(profile_id.to_string())
        .or_insert_with(|| Arc::new(TokioMutex::new(())))
        .clone()
}

/// 测试隔离（跨模块共享）：进程环境变量为全局态，所有触碰 socket 环境变量
///（`AGENT_PANEL_TMUX_SOCKET` / `AGENT_PANEL_AGY_TMUX_SOCKET`）的测试（本模
/// 块与 `api::mod` 集成测试）共享同一把静态互斥锁，防并行测试互串。
#[cfg(test)]
pub(crate) fn socket_env_test_lock() -> &'static StdMutex<()> {
    static LOCK: OnceLock<StdMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| StdMutex::new(()))
}

/// `tmux` 是否可用（同 `config::detect_clis` 的 `which` 探测方式）。
pub fn is_tmux_installed() -> bool {
    which::which("tmux").is_ok()
}

fn is_agy_installed() -> bool {
    which::which("agy").is_ok()
}

/// 解析 `agy` 二进制全路径（同 `config::detect_clis` 的 `which` 方式），探测
/// 失败时回退裸名 `"agy"` 交给 PATH。
fn resolve_agy_binary() -> String {
    which::which("agy")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "agy".to_string())
}

/// `tmux` 子进程的归一化输出（自有结构，不直接暴露 tokio 类型）。
struct TmuxOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// 在指定 socket 上执行 `tmux -L <socket> <args>`：064 S1（D-018）起所有
/// tmux 路由均落在 CodingHub 私有 socket（[`tmux_socket`]）的 `quota:agy`
/// 四级树上，pane 级操作直接瞄准精确 `pane_id`。
async fn run_tmux_on(socket: &str, args: &[&str]) -> Result<TmuxOutput> {
    let out = tokio::process::Command::new("tmux")
        .arg("-L")
        .arg(socket)
        .args(args)
        .output()
        .await
        .context("failed to run tmux")?;
    Ok(TmuxOutput {
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// 窗口结构变更锁：`quota:agy` 内 new-session / new-window / split-window /
/// kill-pane / 重排互斥，防并发建窗竞态（模块级单锁）。
fn quota_window_lock() -> &'static TokioMutex<()> {
    static LOCK: OnceLock<TokioMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| TokioMutex::new(()))
}

/// 进程级删卡守卫集合：[`begin_profile_deletion`] 登记、
/// [`ProfileDeletionGuard`] Drop 时移除；巡检/同步据此跳过正在删除的账号，
/// 防竞态误拉。
fn deleting_profiles() -> &'static StdMutex<HashSet<String>> {
    static SET: OnceLock<StdMutex<HashSet<String>>> = OnceLock::new();
    SET.get_or_init(|| StdMutex::new(HashSet::new()))
}

fn is_profile_deleting(profile_id: &str) -> bool {
    deleting_profiles()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(profile_id)
}

/// 热更新名单写锁：`sync_quota_roster_with_db` 与
/// `begin_profile_deletion` 的读改写临界区互斥（tokio 异步锁，可跨 await）。
fn roster_lock() -> &'static TokioMutex<()> {
    static LOCK: OnceLock<TokioMutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| TokioMutex::new(()))
}

// ─── 热更新名单（tmux-quota-roster.json）：0600 原子读写，零凭据/零邮箱 ──

/// 名单文件根对象：仅存 `version` / `updatedAt` / `accounts`，绝无任何凭据
/// 或邮箱字段（红线的 camelCase wire 契约）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaRosterFile {
    pub version: u32,
    pub updated_at: String,
    #[serde(default)]
    pub accounts: Vec<QuotaRosterEntry>,
}

/// 名单条目：每张已登录 Antigravity 卡一行（账号目录指针 + 保活开关），
/// 零凭据/零邮箱。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaRosterEntry {
    pub agent: String,
    pub profile_id: String,
    pub id8: String,
    pub account_home: String,
    pub is_host_default: bool,
    pub enabled: bool,
}

/// 名单文件路径：`<data_dir>/tmux-quota-roster.json`。
pub fn quota_roster_path(data_dir: &Path) -> PathBuf {
    data_dir.join(QUOTA_ROSTER_FILE)
}

/// 热读名单：缺文件或坏 JSON 静默回退空名单（看门狗绝不因名单损坏而崩）。
pub fn load_quota_roster(data_dir: &Path) -> QuotaRosterFile {
    let empty = || QuotaRosterFile {
        version: 1,
        updated_at: String::new(),
        accounts: Vec::new(),
    };
    let raw = match std::fs::read_to_string(quota_roster_path(data_dir)) {
        Ok(raw) => raw,
        Err(_) => return empty(),
    };
    serde_json::from_str::<QuotaRosterFile>(&raw).unwrap_or_else(|_| empty())
}

/// 原子写名单：临时文件 + `0o600` + `rename` 原子替换（半写状态永不可见）。
pub fn save_quota_roster(data_dir: &Path, roster: &QuotaRosterFile) -> Result<()> {
    let path = quota_roster_path(data_dir);
    let tmp = data_dir.join(format!("{QUOTA_ROSTER_FILE}.tmp"));
    let json = serde_json::to_string_pretty(roster).context("failed to serialize quota roster")?;
    {
        let mut f = std::fs::File::create(&tmp)
            .with_context(|| format!("failed to create {}", tmp.display()))?;
        f.write_all(json.as_bytes())
            .context("failed to write quota roster temp file")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))
                .context("failed to chmod quota roster 0600")?;
        }
        f.sync_all().context("failed to flush quota roster temp file")?;
    }
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("failed to rename into {}", path.display()))?;
    Ok(())
}

/// 删卡防竞态 RAII 守卫：[`begin_profile_deletion`] 登记 `profile_id` 进
/// [`deleting_profiles`]，Drop 时自动移除（删卡结束释放内存守卫）。
pub struct ProfileDeletionGuard {
    profile_id: String,
}

impl std::fmt::Debug for ProfileDeletionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileDeletionGuard")
            .field("profile_id", &self.profile_id)
            .finish()
    }
}

impl Drop for ProfileDeletionGuard {
    fn drop(&mut self) {
        deleting_profiles()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.profile_id);
    }
}

/// 删卡四步序 ①（D-018）：登记内存 `deleting_profiles` 守卫 + 持 roster 锁
/// 立即从 `tmux-quota-roster.json` 摘除该账号并原子落盘，确保任何并发
/// sync/巡检在守卫 Drop 前都不会再看到（重拉）该账号。
pub async fn begin_profile_deletion(data_dir: &Path, profile_id: &str) -> ProfileDeletionGuard {
    deleting_profiles()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(profile_id.to_string());
    let _lock = roster_lock().lock().await;
    let mut roster = load_quota_roster(data_dir);
    let before = roster.accounts.len();
    roster.accounts.retain(|e| e.profile_id != profile_id);
    if roster.accounts.len() != before {
        roster.updated_at = Utc::now().to_rfc3339();
        if let Err(e) = save_quota_roster(data_dir, &roster) {
            tracing::warn!("quota roster: 删卡摘除 {profile_id} 落盘失败: {e}");
        }
    }
    ProfileDeletionGuard {
        profile_id: profile_id.to_string(),
    }
}

/// 名单与 DB 热对账（持 [`roster_lock`]）：热读盘上名单，与 DB 中已登录
/// Antigravity 卡对齐——盘上既有条目的 `enabled` 保留（用户热改 `false` 不
/// 被覆写）、跳过 [`deleting_profiles`]、自动清理 DB 已删/未登录/旧版卡、
/// 新登录卡默认 `enabled: true`；仅在条目变化时原子写盘。
pub async fn sync_quota_roster_with_db(state: &AppState) -> QuotaRosterFile {
    let _lock = roster_lock().lock().await;
    let on_disk = load_quota_roster(&state.config.data_dir);
    let summaries = match state.db.list_profiles(Some(AgentKind::Antigravity)) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("quota roster: 无法列出 Antigravity 账号卡: {e}");
            return on_disk;
        }
    };
    let mut accounts = Vec::new();
    for summary in summaries {
        let row = match state.db.get_profile(&summary.id) {
            Ok(Some(row)) => row,
            _ => continue,
        };
        let Ok(payload) = decrypt_row_payload(state, &row) else {
            continue;
        };
        // 旧版无 AGY_ACCOUNT_HOME 卡：无法定位账号目录，永不入名单。
        let Ok((target_home, is_host_default)) =
            resolve_account_home(&payload, &state.config.user_home)
        else {
            continue;
        };
        let (check, _) = inspect_account_home(&target_home, is_host_default);
        if !check.ok {
            continue; // 未登录：不入名单
        }
        // 删卡进行中：跳过（摘除已由 begin_profile_deletion 落盘，防误拉）。
        if is_profile_deleting(&summary.id) {
            continue;
        }
        let enabled = on_disk
            .accounts
            .iter()
            .find(|e| e.profile_id == summary.id)
            .map(|e| e.enabled)
            .unwrap_or(true);
        accounts.push(QuotaRosterEntry {
            agent: AgentKind::Antigravity.as_str().to_string(),
            profile_id: summary.id.clone(),
            id8: profile_id8(&summary.id),
            account_home: target_home.display().to_string(),
            is_host_default,
            enabled,
        });
    }
    let next = QuotaRosterFile {
        version: on_disk.version.max(1),
        updated_at: Utc::now().to_rfc3339(),
        accounts,
    };
    if next.accounts != on_disk.accounts {
        if let Err(e) = save_quota_roster(&state.config.data_dir, &next) {
            tracing::warn!("quota roster: 同步落盘失败: {e}");
        }
    }
    next
}

// ─── 干净 start-server 与 pane 级操作（D-018 四级树）──────────────────

/// 干净 server 存活保证：`tmux -L <socket> start-server \; set-option -s
/// exit-empty off`（argv 数组逐项直传，绝不经 `sh -c`，且绝不带任何账号
/// 路径）。`exit-empty off` 保证最后一张账号 pane 被关闭后 server 仍存活，
/// 且 server 自身 `/proc/<pid>/cmdline` 永不含任何账号目录（删卡只需关
/// pane，绝不 `kill-server` 主 socket）。
async fn ensure_clean_tmux_server(socket: &str) -> Result<()> {
    let out = run_tmux_on(
        socket,
        &["start-server", ";", "set-option", "-s", "exit-empty", "off"],
    )
    .await
    .context("failed to run tmux start-server")?;
    if !out.success {
        bail!("tmux start-server 失败: {}", out.stderr.trim());
    }
    Ok(())
}

/// `quota:agy` 窗口内单个 pane 的盘点条目：pane_id（`%n`）、`@codinghub_account`
/// 标签、pane 进程 pid 与 agy 存活判定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaneInfo {
    pub pane_id: String,
    pub account_id8: String,
    pub pid: u32,
    pub alive_agy: bool,
}

/// pane 盘点输出格式：pane_id + `@codinghub_account` 标签 + dead 标志 +
/// pid + 当前命令（tab 分隔）。
fn quota_pane_format() -> String {
    format!(
        "#{{pane_id}}\t#{{{}}}\t#{{pane_dead}}\t#{{pane_pid}}\t#{{pane_current_command}}",
        TMUX_PANE_ACCOUNT_OPTION
    )
}

/// 一次批量盘点 `quota:agy` 全部 pane（无 N+1 子进程）：server 未跑/窗口
/// 不存在/命令失败时返回空向量（纯只读，绝不建窗）。
async fn list_quota_window_panes(socket: &str) -> Vec<PaneInfo> {
    let out = match run_tmux_on(
        socket,
        &[
            "list-panes",
            "-t",
            &quota_window_target(),
            "-F",
            &quota_pane_format(),
        ],
    )
    .await
    {
        Ok(out) => out,
        Err(_) => return Vec::new(),
    };
    if !out.success {
        return Vec::new();
    }
    out.stdout
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(5, '\t');
            let pane_id = parts.next()?.trim().to_string();
            if pane_id.is_empty() {
                return None;
            }
            let account_id8 = parts.next().unwrap_or("").trim().to_string();
            let dead = parts.next().unwrap_or("").trim();
            let pid = parts
                .next()
                .unwrap_or("")
                .trim()
                .parse::<u32>()
                .unwrap_or(0);
            let cmd = parts.next().unwrap_or("").trim();
            Some(PaneInfo {
                alive_agy: dead == "0" && cmd.contains("agy"),
                pane_id,
                account_id8,
                pid,
            })
        })
        .collect()
}

/// 判活：按 `@codinghub_account=<id8>` 精确匹配存活 agy pane，返回
/// `Some((pane_id, pid))`；未建/已死/命令非 agy 时 `None`。
pub async fn inspect_monitor_pane(profile_id: &str) -> Option<(String, u32)> {
    let id8 = profile_id8(profile_id);
    if id8.is_empty() {
        return None;
    }
    list_quota_window_panes(&tmux_socket())
        .await
        .into_iter()
        .find(|p| p.account_id8 == id8 && p.alive_agy)
        .map(|p| (p.pane_id, p.pid))
}

/// `quota:agy` 窗口目标高度：每 pane 恒 `MONITOR_PANE_HEIGHT` 行 + pane 间
/// 分隔行（N-1），保证 even-vertical 布局下每个 pane 恒 `200×40` 零折行。
fn quota_window_height(panes: usize) -> usize {
    let rows: usize = MONITOR_PANE_HEIGHT.parse().unwrap_or(40);
    rows * panes + panes.saturating_sub(1)
}

/// 窗口恒定布局：`window-size manual` + `resize-window -x 200 -y 40*N+(N-1)`
/// + `even-vertical`，使全部账号 pane 无论几个都恒 `200×40`。
async fn resize_and_layout_quota_window(socket: &str) -> Result<()> {
    let n = list_quota_window_panes(socket).await.len().max(1);
    let height = quota_window_height(n).to_string();
    let target = quota_window_target();
    let manual = run_tmux_on(
        socket,
        &[
            "set-window-option",
            "-t",
            &target,
            "window-size",
            "manual",
        ],
    )
    .await?;
    if !manual.success {
        bail!(
            "tmux set-window-option window-size manual 失败: {}",
            manual.stderr.trim()
        );
    }
    let resize = run_tmux_on(
        socket,
        &["resize-window", "-t", &target, "-x", MONITOR_PANE_WIDTH, "-y", &height],
    )
    .await?;
    if !resize.success {
        bail!(
            "tmux resize-window -x {MONITOR_PANE_WIDTH} -y {height} 失败: {}",
            resize.stderr.trim()
        );
    }
    let layout = run_tmux_on(socket, &["select-layout", "-t", &target, "even-vertical"]).await?;
    if !layout.success {
        bail!(
            "tmux select-layout even-vertical 失败: {}",
            layout.stderr.trim()
        );
    }
    Ok(())
}

/// 旧版（062/更早）残留平滑升级清理：仅当 socket 为真实宿主名
///（[`tmux_socket`] == [`TMUX_SOCKET`]）时，best-effort `kill-server` 旧版
/// 单号 socket `codinghub-quota-<id8>`、`kill-session` 更早期共享 socket
/// `codinghub-quota` 上的 `agy-quota-<id8>` 会话。tmux_socket() 被单测覆盖
/// 为非默认值时**直接跳过**（隔离守卫：单测绝不触碰宿主机真实旧 socket）。
async fn cleanup_legacy_quota_tmux(profile_id: &str) {
    if tmux_socket() != TMUX_SOCKET {
        return;
    }
    let id8 = profile_id8(profile_id);
    if id8.is_empty() {
        return;
    }
    let _ = run_tmux_on(
        &format!("{LEGACY_QUOTA_SOCKET_PREFIX}-{id8}"),
        &["kill-server"],
    )
    .await;
    let _ = run_tmux_on(
        LEGACY_QUOTA_SOCKET_PREFIX,
        &[
            "kill-session",
            "-t",
            &session_name_for_profile(profile_id),
        ],
    )
    .await;
}

/// 构造 pane 启动命令尾部：`-c <user_home> -- env K=V… <agy>`（env 按 key
/// 排序保证 argv 确定性；由 `build_account_env` 提供，自带
/// `AGY_SHIM_BYPASS=1` 防递归 shim）。
fn build_pane_command_tail(
    target_home: &Path,
    is_host_default: bool,
    user_home: &Path,
    agy_bin: &str,
) -> Vec<String> {
    let mut tail: Vec<String> = vec![
        "-c".to_string(),
        user_home.display().to_string(),
        "--".to_string(),
        "env".to_string(),
    ];
    let mut env_pairs: Vec<(String, String)> =
        build_account_env(target_home, is_host_default).into_iter().collect();
    env_pairs.sort_by(|a, b| a.0.cmp(&b.0));
    for (key, value) in env_pairs {
        tail.push(format!("{key}={value}"));
    }
    tail.push(agy_bin.to_string());
    tail
}

/// 拉起该账号的监控 pane（D-018 四级树第 4 级）：持窗口结构变更锁后
/// ① best-effort 清旧版残留（单测覆盖 socket 时内部隔离守卫直接跳过）→
/// ② 干净 `start-server`（`/proc/<pid>/cmdline` 永不含账号路径）→ ③ 清该
/// id8 残留死/旧 pane → ④ 按 `quota` session / `agy` window 存在性三选一
/// 建 pane（new-session / new-window / 先扩容再 split-window）→ ⑤ 给新
/// pane 打 `@codinghub_account=<id8>` 标签 → ⑥ 重排恒定 `200×40`。返回新
/// `pane_id`。argv 数组逐项直传给 tmux，**绝不经 `sh -c` 拼接防注入**。
pub async fn spawn_monitor_pane(
    target_home: &Path,
    is_host_default: bool,
    user_home: &Path,
    profile_id: &str,
) -> Result<String> {
    let id8 = profile_id8(profile_id);
    anyhow::ensure!(
        !id8.is_empty(),
        "profile_id 无可用 ASCII 字母数字 id8，无法绑定 @codinghub_account pane"
    );
    let socket = tmux_socket();
    let target = quota_window_target();
    // ① 窗口结构变更锁：防并发 new-session / split-window 竞态。
    let _guard = quota_window_lock().lock().await;
    // ② 旧版残留平滑升级清理（隔离守卫内置于 cleanup_legacy_quota_tmux）。
    cleanup_legacy_quota_tmux(profile_id).await;
    // ③ 干净 server：零账号路径命令确保 server 存活。
    ensure_clean_tmux_server(&socket).await?;
    // ④ 清该 id8 可能残留的死/旧 pane（按标签精确匹配，不碰其他 pane）。
    for pane in list_quota_window_panes(&socket).await {
        if pane.account_id8 == id8 {
            let _ = run_tmux_on(&socket, &["kill-pane", "-t", &pane.pane_id]).await;
        }
    }
    // ⑤ 三选一建 pane：无 quota session → new-session；有 session 无 agy
    // window → new-window；已有 quota:agy → 先扩容高度再 split-window。
    let tail = build_pane_command_tail(target_home, is_host_default, user_home, &resolve_agy_binary());
    let has_session = run_tmux_on(&socket, &["has-session", "-t", TMUX_QUOTA_SESSION]).await?;
    let command: Vec<String> = if !has_session.success {
        [
            "new-session", "-d", "-P", "-F", "#{pane_id}",
            "-s", TMUX_QUOTA_SESSION, "-n", TMUX_AGY_WINDOW,
            "-x", MONITOR_PANE_WIDTH, "-y", MONITOR_PANE_HEIGHT,
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(tail)
        .collect()
    } else {
        let windows = run_tmux_on(
            &socket,
            &["list-windows", "-t", TMUX_QUOTA_SESSION, "-F", "#{window_name}"],
        )
        .await?;
        let has_agy_window = windows.success
            && windows.stdout.lines().any(|l| l.trim() == TMUX_AGY_WINDOW);
        if !has_agy_window {
            [
                "new-window", "-d", "-P", "-F", "#{pane_id}",
                "-t", TMUX_QUOTA_SESSION, "-n", TMUX_AGY_WINDOW,
            ]
            .iter()
            .map(|s| s.to_string())
            .chain(tail)
            .collect()
        } else {
            let existing = list_quota_window_panes(&socket).await.len().max(1);
            let grow_height = quota_window_height(existing + 1).to_string();
            let _ = run_tmux_on(
                &socket,
                &["resize-window", "-t", &target, "-x", MONITOR_PANE_WIDTH, "-y", &grow_height],
            )
            .await;
            [
                "split-window", "-v", "-d", "-P", "-F", "#{pane_id}", "-t", &target,
            ]
            .iter()
            .map(|s| s.to_string())
            .chain(tail)
            .collect()
        }
    };
    let argv: Vec<&str> = command.iter().map(String::as_str).collect();
    let out = run_tmux_on(&socket, &argv)
        .await
        .context("failed to run tmux pane create")?;
    if !out.success {
        bail!("tmux 建 Antigravity 监控 pane 失败: {}", out.stderr.trim());
    }
    let pane_id = out.stdout.trim().to_string();
    if pane_id.is_empty() {
        bail!("tmux 未返回新监控 pane id");
    }
    // ⑥ 打账号标签：`@codinghub_account=<id8>`（pane 级精准路由依据）。
    let tag = run_tmux_on(
        &socket,
        &["set-option", "-p", "-t", &pane_id, TMUX_PANE_ACCOUNT_OPTION, &id8],
    )
    .await?;
    if !tag.success {
        bail!(
            "tmux 打 {TMUX_PANE_ACCOUNT_OPTION} 标签失败: {}",
            tag.stderr.trim()
        );
    }
    // ⑦ 重排：全部账号 pane 恒定 200×40。
    resize_and_layout_quota_window(&socket).await?;
    Ok(pane_id)
}

/// 停止该账号的监控 pane（D-018 删卡四步序 ②）：持窗口结构变更锁，在
/// `tmux_socket()` 的 `quota:agy` 内按 `@codinghub_account=<id8>` 精确查出
/// 全部该账号 pane 逐一 `kill-pane`（**绝不对主 `codinghub` socket 执行
/// `kill-server`**），剩余 pane 重排恒定布局；随后同步 best-effort 清旧版
/// 残留（非单测覆盖 socket 时），最后轮询 ≤1.5s 确认该 id8 pane 彻底消失。
pub async fn stop_monitor_session(profile_id: &str) -> Result<()> {
    let id8 = profile_id8(profile_id);
    if id8.is_empty() {
        return Ok(());
    }
    let socket = tmux_socket();
    let _guard = quota_window_lock().lock().await;
    let mut killed = false;
    for pane in list_quota_window_panes(&socket).await {
        if pane.account_id8 == id8 {
            let _ = run_tmux_on(&socket, &["kill-pane", "-t", &pane.pane_id]).await;
            killed = true;
        }
    }
    if killed {
        let _ = resize_and_layout_quota_window(&socket).await;
    }
    cleanup_legacy_quota_tmux(profile_id).await;
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        if inspect_monitor_pane(profile_id).await.is_none() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    bail!("Antigravity 额度监控 pane（{id8}）未在 1.5s 内退出");
}

/// 后台 watchdog 唯一巡检（D-018 热更新名单驱动）：先热读名单
///（[`sync_quota_roster_with_db`]），再一次批量盘点 `quota:agy` 全部 pane；
/// 对名单中 `enabled == true`、不处于 `deleting_profiles` 且对应 id8 无存活
/// agy pane 的条目原样拉起该账号 pane（pane 被误关/崩溃 → 自动补回；热改
/// `enabled: false` → 跳过不拉起），不触碰其他 pane。返回本轮拉起数。
/// 与唯一调用方 `spawn_background_watchdog` 同为运行期路径，测试构建不参与。
#[cfg(not(test))]
pub async fn reconcile_all_monitors(state: &AppState) -> usize {
    if !is_tmux_installed() {
        return 0;
    }
    let roster = sync_quota_roster_with_db(state).await;
    let panes = list_quota_window_panes(&tmux_socket()).await;
    let mut spawned = 0usize;
    for entry in &roster.accounts {
        if !entry.enabled {
            continue; // 用户热改 enabled=false：跳过不拉起
        }
        if is_profile_deleting(&entry.profile_id) {
            continue; // 删卡进行中：绝不误拉
        }
        let id8 = profile_id8(&entry.profile_id);
        if panes.iter().any(|p| p.account_id8 == id8 && p.alive_agy) {
            continue; // 已存活：不重复拉起
        }
        let target_home = PathBuf::from(&entry.account_home);
        match spawn_monitor_pane(
            &target_home,
            entry.is_host_default,
            &state.config.user_home,
            &entry.profile_id,
        )
        .await
        {
            Ok(pane_id) => {
                spawned += 1;
                tracing::info!(
                    "agy quota watchdog: 已拉起监控 pane {pane_id}（{} / {id8}）",
                    entry.profile_id
                );
            }
            Err(e) => {
                tracing::warn!(
                    "agy quota watchdog: 拉起 {}（{id8}）失败: {e}",
                    entry.profile_id
                );
            }
        }
    }
    spawned
}

/// 后台守护任务（`main.rs` 在非 `#[cfg(test)]` 下启动）：先 `sleep(2s)` 首跑
/// 一轮 `reconcile_all_monitors`，之后每 60s 一轮。**纯本地判活/拉起，循环内
/// 绝不发送 `/usage`**（抓屏仅由用户触发的配额查询执行）。
#[cfg(not(test))]
pub fn spawn_background_watchdog(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        // interval 的首个 tick 立即完成：占掉它，使后续 tick 自此刻起每 60s 触发。
        ticker.tick().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let spawned = reconcile_all_monitors(&state).await;
        tracing::info!("agy quota watchdog: 首轮巡检完成，拉起 {spawned} 个监控会话");
        loop {
            ticker.tick().await;
            // 纯本地检测：只做 tmux 判活/拉起，绝不发送 /usage！
            let spawned = reconcile_all_monitors(&state).await;
            if spawned > 0 {
                tracing::debug!("agy quota watchdog: 巡检拉起 {spawned} 个监控会话");
            }
        }
    });
}

/// 解密账号卡 payload（纯本地，绝不触发 OAuth 刷新）。
fn decrypt_row_payload(state: &AppState, row: &ProfileRow) -> Result<SecretPayload> {
    let raw = std::str::from_utf8(&row.encrypted_payload).context("corrupted encrypted payload utf8")?;
    state
        .crypto
        .decrypt_json::<SecretPayload>(raw)
        .context("failed to decrypt profile payload")
}

// ─── 监控会话管理面（list / restart / stop）─────────────────────────────
// 阶段 035 S2 的监控管理 API 将接线下列函数；在路由落地前以 allow(dead_code)
// 抑制 bin 目标的未引用提示（单测已离线覆盖空库/未知卡路径）。

#[allow(dead_code)]
pub async fn list_monitor_sessions(state: &AppState) -> Result<Vec<AgyQuotaMonitorSession>> {
    let summaries = state.db.list_profiles(Some(AgentKind::Antigravity))?;
    if summaries.is_empty() {
        return Ok(Vec::new());
    }
    // 064 S1（D-018）：一次批量盘点 quota:agy 全部 pane（无 N+1 子进程），
    // 逐卡按 @codinghub_account=<id8> 标签对号入座；tmux 缺失/窗口不存在时
    // 盘点为空，各卡 pid/tmuxPane 兑底 None。
    let panes = list_quota_window_panes(&tmux_socket()).await;
    let mut out = Vec::new();
    for summary in summaries {
        let row = match state.db.get_profile(&summary.id)? {
            Some(row) => row,
            None => continue,
        };
        let id8 = profile_id8(&summary.id);
        let pane = panes.iter().find(|p| p.account_id8 == id8);
        out.push(monitor_session_entry(state, &row, pane));
    }
    Ok(out)
}

/// 由单张账号卡组装监控状态条目：四级坐标（socket/session/window/pane）
/// 与存活判定。参数 `pane` 为批量盘盘中按 id8 匹配到的本卡 pane
///（`alive_agy` 即存活）；旧版无 `AGY_ACCOUNT_HOME` 卡展示为
/// `status: "unavailable"`。
fn monitor_session_entry(
    state: &AppState,
    row: &ProfileRow,
    pane: Option<&PaneInfo>,
) -> AgyQuotaMonitorSession {
    let resolved = decrypt_row_payload(state, row)
        .and_then(|payload| resolve_account_home(&payload, &state.config.user_home));
    let (account_home, is_host_default, logged_in, email, legacy_error) = match resolved {
        Ok((target_home, is_host_default)) => {
            let (check, _) = inspect_account_home(&target_home, is_host_default);
            (
                target_home.display().to_string(),
                is_host_default,
                check.ok,
                check.details.get("account").cloned(),
                None,
            )
        }
        Err(e) => (String::new(), false, false, None, Some(e.to_string())),
    };
    let alive = pane.is_some_and(|p| p.alive_agy);
    let status = if legacy_error.is_some() {
        "unavailable"
    } else if !logged_in {
        "not_logged_in"
    } else if alive {
        "running"
    } else {
        "stopped"
    };
    AgyQuotaMonitorSession {
        profile_id: row.summary.id.clone(),
        profile_name: row.summary.name.clone(),
        account_email: email,
        account_home,
        is_host_default,
        is_active_default: row.summary.is_active_default,
        tmux_socket: tmux_socket(),
        tmux_session: TMUX_QUOTA_SESSION.to_string(),
        tmux_window: TMUX_AGY_WINDOW.to_string(),
        tmux_pane: pane.map(|p| p.pane_id.clone()),
        logged_in,
        alive,
        pid: pane.map(|p| p.pid),
        status: status.to_string(),
        last_error: legacy_error,
    }
}

/// 强制重启监控会话：持该卡锁 kill + 重拉并返回最新状态。
#[allow(dead_code)]
pub async fn restart_monitor_session(
    state: &AppState,
    profile_id: &str,
) -> Result<AgyQuotaMonitorSession> {
    let row = state
        .db
        .get_profile(profile_id)?
        .with_context(|| format!("账号卡 {profile_id} 不存在"))?;
    let lock = per_profile_tmux_lock(profile_id);
    let _guard = lock.lock().await;
    let _ = stop_monitor_session(profile_id).await;
    let payload = decrypt_row_payload(state, &row)?;
    let (target_home, is_host_default) =
        resolve_account_home(&payload, &state.config.user_home)?;
    let (check, _) = inspect_account_home(&target_home, is_host_default);
    if !check.ok {
        // 未登录卡无法拉起，直接返回当前状态（not_logged_in / unavailable）。
        return Ok(monitor_session_entry(state, &row, None));
    }
    spawn_monitor_pane(&target_home, is_host_default, &state.config.user_home, profile_id).await?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut pane = None;
    while Instant::now() < deadline {
        if let Some((pane_id, pid)) = inspect_monitor_pane(profile_id).await {
            pane = Some(PaneInfo {
                pane_id,
                account_id8: profile_id8(profile_id),
                pid,
                alive_agy: true,
            });
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(monitor_session_entry(state, &row, pane.as_ref()))
}

/// 抓窗格文本：在 [`tmux_socket()`] 上直接瞄准精确 `pane_id`（`%n`）。
async fn tmux_capture_pane(pane_id: &str) -> Result<String> {
    let out = run_tmux_on(&tmux_socket(), &["capture-pane", "-p", "-t", pane_id])
        .await
        .context("failed to run tmux capture-pane")?;
    if !out.success {
        bail!("tmux capture-pane 失败: {}", out.stderr.trim());
    }
    Ok(out.stdout)
}

/// 发按键：在 [`tmux_socket()`] 上直接瞄准精确 `pane_id`（`%n`）。
async fn tmux_send_keys(pane_id: &str, literal: bool, keys: &[&str]) -> Result<()> {
    let mut args = vec!["send-keys".to_string(), "-t".to_string(), pane_id.to_string()];
    if literal {
        args.push("-l".to_string());
    }
    for key in keys {
        args.push((*key).to_string());
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_tmux_on(&tmux_socket(), &argv)
        .await
        .context("failed to run tmux send-keys")?;
    if !out.success {
        bail!("tmux send-keys 失败: {}", out.stderr.trim());
    }
    Ok(())
}

/// TUI 主界面就绪判定：存在单独 `>` 输入提示行，或底部 `… for shortcuts`。
fn screen_is_ready(screen: &str) -> bool {
    screen.lines().any(|l| {
        let trimmed = l.trim();
        trimmed == READY_PROMPT_LINE || trimmed.contains(READY_FOOTER_HINT)
    })
}

/// 首次引导屏关键词（062 S1，忽略大小写匹配）：全新副号首次启动 agy TUI
/// 的欢迎 / 配色选择屏。
const ONBOARDING_CONFIRM_MARKERS: [&str; 3] = [
    "choose your color scheme",
    "welcome to antigravity",
    "select a color scheme",
];

/// 首次引导屏判定（062 S1）：先剥 ANSI/控制字符；已命中
/// [`SCREEN_READY_MARKERS`]（/usage 面板已打开）一律 `false`，否则忽略大小写
/// 检查是否包含 `Choose your color scheme` / `Welcome to Antigravity` /
/// `Select a color scheme` 引导屏关键词。
pub(crate) fn screen_needs_onboarding_confirm(screen: &str) -> bool {
    let stripped = strip_ansi_control(screen);
    if SCREEN_READY_MARKERS.iter().any(|m| stripped.contains(m)) {
        return false;
    }
    let lower = stripped.to_ascii_lowercase();
    ONBOARDING_CONFIRM_MARKERS
        .iter()
        .any(|m| lower.contains(m))
}

/// 可注入异步等待器（062 S1）：轮询抓屏直到 TUI 就绪，途中自动回车跳过
/// 首次引导屏。见到 `screen_is_ready` 立即返回 `true`；见到
/// `screen_needs_onboarding_confirm` 且满足回车冷却间隔（`enter_cooldown`）
/// 与次数上限（`enters < max_enters`）时调用 `send_enter()` 并递增计数；到
/// `max_wait` 仍未就绪返回 `false`。`capture` / `send_enter` 由调用方注入
/// （生产路由 tmux 抓屏 / 发键，单测注入确定性帧序列防死循环）。
async fn ensure_onboarding_dismissed_and_ready<FC, FutC, FS, FutS>(
    mut capture: FC,
    mut send_enter: FS,
    step: Duration,
    max_wait: Duration,
    enter_cooldown: Duration,
    max_enters: usize,
) -> bool
where
    FC: FnMut() -> FutC,
    FutC: std::future::Future<Output = String>,
    FS: FnMut() -> FutS,
    FutS: std::future::Future<Output = ()>,
{
    let deadline = Instant::now() + max_wait;
    let mut enters = 0usize;
    let mut last_enter: Option<Instant> = None;
    loop {
        let screen = capture().await;
        if screen_is_ready(&screen) {
            return true;
        }
        let cooled_down = last_enter.map_or(true, |t| t.elapsed() >= enter_cooldown);
        if screen_needs_onboarding_confirm(&screen) && cooled_down && enters < max_enters {
            send_enter().await;
            enters += 1;
            last_enter = Some(Instant::now());
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(step).await;
    }
}

/// 邮箱 token 判定（039 S1 / C015 套餐真值提取）：任一空白分隔 token 含
/// `@` 且两侧均非空（形如 `非空白@非空白`）即视为邮箱 token。
fn contains_email_token(text: &str) -> bool {
    text.split_whitespace().any(|token| match token.split_once('@') {
        Some((local, domain)) => !local.is_empty() && !domain.is_empty(),
        None => false,
    })
}

/// 套餐真值提取（039 S1 契约 AT1 / C015）：逐行扫描首页屏，识别含邮箱
/// token（`非空白@非空白`）且同行尾带 `(<tier>)` 的横幅行（如
/// `       ▀▀▀▀▀▀       user@example.com (Google AI Pro)` 或
/// `user@example.com (Google AI Ultra 20TB)`），提取括号内 `<tier>` 并
/// `trim()`。`Google AI Pro` / `Google AI Ultra` / `Google AI Ultra 20TB` /
/// `Plus` 等均正确提取（含 ASCII Logo 前缀行）；`(<tier>)` 为空、忽略大小写
/// 等于 `antigravity` / `oauth`（旧硬编码值 / 非套餐标记）、含换行或冒号等
/// 明显非套餐字符 → `None`；无任何横幅行（含纯 `Account:` 邮箱行）同样
/// `None`，调用方保持无套餐语义。
pub(crate) fn extract_plan_tier_from_screen(screen: &str) -> Option<String> {
    for line in screen.lines() {
        // 候选横幅行：行尾必须带 `)`，取最后一个 `(` 括号组为套餐候选，
        // 且括号前文本须含邮箱 token（`Account:` 行无括号、页脚无邮箱，均跳过）。
        let trimmed = line.trim_end();
        if !trimmed.ends_with(')') {
            continue;
        }
        let Some(open) = trimmed.rfind('(') else {
            continue;
        };
        if !contains_email_token(&trimmed[..open]) {
            continue;
        }
        let tier = trimmed[open + 1..trimmed.len() - 1].trim();
        if tier.is_empty()
            || tier.eq_ignore_ascii_case("antigravity")
            || tier.eq_ignore_ascii_case("oauth")
            || tier.contains('\n')
            || tier.contains(':')
        {
            return None;
        }
        return Some(tier.to_string());
    }
    None
}

/// 确定性失败统一返回 `supported=false` 快照（API 层可直显错误文案）。
/// `plan_tier` 恒 `None`（039 S1：失败快照无套餐真值，不再硬编码）。
fn agy_error_snapshot(
    message: String,
    account_email: Option<String>,
    updated_at: &str,
) -> QuotaSnapshot {
    QuotaSnapshot {
        supported: false,
        plan_tier: None,
        account_email,
        windows: Vec::new(),
        is_forbidden: false,
        error: Some(message),
        updated_at: updated_at.to_string(),
    }
}

/// 通过隐藏 tmux 监控 pane 抓取 `/usage` 屏并解析为配额快照（064 S1：
/// 全部操作对 `quota:agy` 内本卡 `@codinghub_account=<id8>` 精确 pane_id 执行）。
///
/// 流程：持该卡锁 → 确认 tmux/agy 已安装、账号卡已登录 → 查本卡存活 pane：
/// 不存在先拉起新 pane 并 ≤12s 等待就绪（经 [`ensure_onboarding_dismissed_and_ready`]
/// 自动识别并回车跳过 `Welcome to Antigravity` / `Choose your color scheme`
/// 首次引导屏）；既有 pane 发 `/usage` 前先抓一帧，命中引导屏同样自动跳过
///（≤5s）→ `Escape` 清弹窗停 200ms → 抓一帧首页屏提取套餐横幅真值
///（[`extract_plan_tier_from_screen`]，039 S1）→ `send-keys -l "/usage"` →
/// 300ms → `Enter` → 轮询 ≤6s（1.2s 仍无面板则补发一次 `Enter`）→
/// I-101 真值重绘稳定观察（未观测重绘至少 2.5s，防 600ms 早退误吃旧缓存）
/// → 未重绘且命中过期旧缓存特征时同次查询内静默补刷 ≤1 次 → 无论成败
/// 退出前 `Escape` 关面板 → 纯函数解析（`/usage` 屏无横幅时回填首页屏套餐
/// 真值）。全程不触碰 OAuth 刷新。
pub async fn query_profile_quota_via_tmux(
    state: &AppState,
    row: &ProfileRow,
) -> Result<QuotaSnapshot> {
    let updated_at = Utc::now().to_rfc3339();

    // 确定性前置检查（全部离线，任何失败都不触碰 tmux/OAuth）。
    let payload = match decrypt_row_payload(state, row) {
        Ok(p) => p,
        Err(e) => {
            return Ok(agy_error_snapshot(
                format!("Antigravity 凭据解密失败：{e}"),
                None,
                &updated_at,
            ))
        }
    };
    let (target_home, is_host_default) = match resolve_account_home(&payload, &state.config.user_home)
    {
        Ok(v) => v,
        Err(e) => {
            return Ok(agy_error_snapshot(
                format!("Antigravity 额度监控不可用：{e}"),
                None,
                &updated_at,
            ))
        }
    };
    if !is_tmux_installed() {
        return Ok(agy_error_snapshot(
            "Antigravity 额度监控不可用：本机未安装 tmux，无法运行隐藏监控会话".to_string(),
            None,
            &updated_at,
        ));
    }
    if !is_agy_installed() {
        return Ok(agy_error_snapshot(
            "Antigravity 额度监控不可用：本机未安装 agy CLI".to_string(),
            None,
            &updated_at,
        ));
    }
    let (check, _) = inspect_account_home(&target_home, is_host_default);
    let email = check.details.get("account").cloned();
    if !check.ok {
        return Ok(agy_error_snapshot(
            format!("Antigravity 账号未登录：{}", check.message),
            email,
            &updated_at,
        ));
    }

    let profile_id = row.summary.id.clone();
    let lock = per_profile_tmux_lock(&profile_id);
    // 卡锁（tokio 异步锁）有意跨 await 持有到整个 tmux 抓屏流程结束：序列化
    // 同一张卡的并发抓屏/重启，防止抢同一个 tmux pane（契约要求；tokio 异步锁
    // 本就为跨 await 持有而设计，std 同步锁才有 await_holding_lock 问题）。
    let _guard = lock.lock().await;

    // 064 S1：pane 级路由 —— 先查存活 `@codinghub_account=<id8>` pane 拿精确
    // pane_id；不存在则先 `spawn_monitor_pane` 拿新 pane_id，并等待 TUI 主界面
    // 就绪（≤12s，经 [`ensure_onboarding_dismissed_and_ready`] 自动识别并回车
    // 跳过首次引导屏，step=300ms、冷却 900ms、最多 3 次 Enter）。
    let pane_id = match inspect_monitor_pane(&profile_id).await {
        Some((existing_pane_id, _pid)) => existing_pane_id,
        None => {
            let pane_id = spawn_monitor_pane(
                &target_home,
                is_host_default,
                &state.config.user_home,
                &profile_id,
            )
            .await?;
            let ready = ensure_onboarding_dismissed_and_ready(
                || {
                    let p = pane_id.clone();
                    async move { tmux_capture_pane(&p).await.unwrap_or_default() }
                },
                || {
                    let p = pane_id.clone();
                    async move {
                        let _ = tmux_send_keys(&p, false, &["Enter"]).await;
                    }
                },
                Duration::from_millis(300),
                Duration::from_secs(12),
                Duration::from_millis(900),
                3,
            )
            .await;
            if !ready {
                let _ = tmux_send_keys(&pane_id, false, &["Escape"]).await;
                bail!("Antigravity 额度监控 pane {pane_id} 未在 12s 内就绪（agy TUI 未出现提示符）");
            }
            pane_id
        }
    };

    // 062 S1：既有 pane 在发 `/usage` 前先抓一帧，命中首次引导屏
    //（`Welcome to Antigravity` / `Choose your color scheme`）则同样经
    // [`ensure_onboarding_dismissed_and_ready`] 自动回车跳过（≤5s，最多 3 次
    // Enter），再继续原有 Escape → /usage 流程。
    let pre_screen = tmux_capture_pane(&pane_id).await.unwrap_or_default();
    if screen_needs_onboarding_confirm(&pre_screen) {
        let _ = ensure_onboarding_dismissed_and_ready(
            || {
                let p = pane_id.clone();
                async move { tmux_capture_pane(&p).await.unwrap_or_default() }
            },
            || {
                let p = pane_id.clone();
                async move {
                    let _ = tmux_send_keys(&p, false, &["Enter"]).await;
                }
            },
            Duration::from_millis(300),
            Duration::from_secs(5),
            Duration::from_millis(900),
            3,
        )
        .await;
    }

    // 先发一次 Escape 清任何残留弹窗（停 200ms），抓一帧首页屏提取套餐横幅
    // 真值（039 S1：此时 /usage 面板未开，屏上即账号卡首页横幅），再逐字输入
    // /usage → Enter（全部对精确 pane_id 执行）。
    let _ = tmux_send_keys(&pane_id, false, &["Escape"]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let home_plan_tier = tmux_capture_pane(&pane_id)
        .await
        .ok()
        .and_then(|home_screen| extract_plan_tier_from_screen(&home_screen));
    let _ = tmux_send_keys(&pane_id, true, &["/usage"]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let _ = tmux_send_keys(&pane_id, false, &["Enter"]).await;

    // 轮询抓屏 ≤6s；约 1.2s 仍无面板则补发一次 Enter（自动补全菜单兜底）。
    let start = Instant::now();
    let deadline = start + Duration::from_secs(6);
    let mut screen = String::new();
    let mut resent_enter = false;
    while Instant::now() < deadline {
        screen = tmux_capture_pane(&pane_id).await.unwrap_or_default();
        if SCREEN_READY_MARKERS.iter().any(|m| screen.contains(m)) {
            break;
        }
        if !resent_enter && start.elapsed() >= Duration::from_millis(1200) {
            let _ = tmux_send_keys(&pane_id, false, &["Enter"]).await;
            resent_enter = true;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // I-054 + I-101（C050）：命中面板标志后进入真值重绘稳定观察窗 —— 未观测
    // 到真值重绘（指纹相对首帧变化）前至少观察 min_wait=2.5s（根治 600ms
    // 静止早退误吃旧缓存帧），观测到重绘则稳 2 帧提前返回；到 max_wait=4.5s
    // 兑底。
    let pane_for_stabilize = pane_id.clone();
    let stabilized = stabilize_usage_screen_fresh(
        screen,
        move || {
            let pane_id = pane_for_stabilize.clone();
            async move { tmux_capture_pane(&pane_id).await.unwrap_or_default() }
        },
        Duration::from_millis(USAGE_STABILIZE_STEP_MS),
        Duration::from_millis(USAGE_STABILIZE_MIN_WAIT_MS),
        Duration::from_millis(USAGE_STABILIZE_MAX_WAIT_MS),
    )
    .await;
    let mut screen = stabilized.screen;

    // I-101：未观测到真值重绘且命中过期旧缓存特征（5h=0% 等）→ 同次查询内
    // 最多静默补刷 1 次：Escape → 200ms → /usage → 300ms → Enter → 等面板 →
    // 重新采稳定帧（总补刷等待 ≤ USAGE_REFILL_BUDGET_MS）。
    if !stabilized.observed_refresh && screen_looks_like_stale_usage_cache(&screen) {
        let _ = tmux_send_keys(&pane_id, false, &["Escape"]).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        let _ = tmux_send_keys(&pane_id, true, &["/usage"]).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = tmux_send_keys(&pane_id, false, &["Enter"]).await;
        let refill_started = Instant::now();
        let refill_budget = Duration::from_millis(USAGE_REFILL_BUDGET_MS);
        let mut refill_screen = tmux_capture_pane(&pane_id).await.unwrap_or_default();
        loop {
            if SCREEN_READY_MARKERS.iter().any(|m| refill_screen.contains(m)) {
                break;
            }
            if refill_started.elapsed() >= refill_budget {
                break;
            }
            tokio::time::sleep(Duration::from_millis(USAGE_STABILIZE_STEP_MS)).await;
            refill_screen = tmux_capture_pane(&pane_id).await.unwrap_or_default();
        }
        // C050 修正：min/max 不再同写 remaining —— min_wait 为 1200ms 最小
        // 观察（面板等待已计入）按面板等待耗时饱和，max_wait 为剩余补刷预算
        //（总补刷等待封顶 2.5s）。见 [`refill_stabilize_window`]。
        let (refill_min_wait, refill_max_wait) =
            refill_stabilize_window(refill_started.elapsed());
        let pane_for_refill = pane_id.clone();
        let refreshed = stabilize_usage_screen_fresh(
            refill_screen,
            move || {
                let pane_id = pane_for_refill.clone();
                async move { tmux_capture_pane(&pane_id).await.unwrap_or_default() }
            },
            Duration::from_millis(USAGE_STABILIZE_STEP_MS),
            refill_min_wait,
            refill_max_wait,
        )
        .await;
        screen = refreshed.screen;
    }

    // 无论成败，退出前一律 Escape 关闭 /usage 面板。
    let _ = tmux_send_keys(&pane_id, false, &["Escape"]).await;

    if !SCREEN_READY_MARKERS.iter().any(|m| screen.contains(m)) {
        bail!("Antigravity /usage 面板未在预期时间内出现（pane {pane_id}）");
    }
    let mut snapshot = parse_agy_tui_usage_screen(&screen, &updated_at, Utc::now());
    // 039 S1：`/usage` 屏无横幅（plan_tier=None）时回填首页屏套餐真值。
    if snapshot.plan_tier.is_none() {
        snapshot.plan_tier = home_plan_tier;
    }
    Ok(snapshot)
}

// ─── I-054：/usage 异步重绘稳定抓屏（纯函数 + 可注入采样等待器）───────────

/// 判定 `/usage` 抓屏是否处于加载/刷新中瞬态帧：忽略大小写匹配
/// `loading` / `refreshing` / `fetching`。稳定等待器据此跳过瞬态帧。
fn screen_has_loading_indicator(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    ["loading", "refreshing", "fetching"]
        .iter()
        .any(|marker| lower.contains(marker))
}

/// 剥 ANSI 转义序列与其余控制字符（`tmux capture-pane -p` 可能带 ESC 序列
/// 与光标片段）：`ESC [` 开头的 CSI 序列吞到终止字节（`0x40..=0x7E`），
/// 其余 ESC 单字节序列吞掉后继一个字符；换行保留，其它控制字符丢弃。
fn strip_ansi_control(screen: &str) -> String {
    let mut out = String::with_capacity(screen.len());
    let mut chars = screen.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            } else {
                chars.next();
            }
            continue;
        }
        if c.is_control() && c != '\n' {
            continue;
        }
        out.push(c);
    }
    out
}

/// `/usage` 屏指纹：先剥 ANSI/控制字符，再提取含配额语义关键词（
/// `Weekly Limit` / `Five Hour Limit` / `%` / `Refreshes` / `Resets`）的有效
/// 行 trim 后拼接。光标行、页脚时钟等无关微扰不进指纹，稳定比较只看配额
/// 真值。
fn usage_screen_fingerprint(screen: &str) -> String {
    strip_ansi_control(screen)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| {
            line.contains("Weekly Limit")
                || line.contains("Five Hour Limit")
                || line.contains('%')
                || line.contains("Refreshes")
                || line.contains("Resets")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 异步重绘稳定等待器（I-054）：首帧已命中面板标志后仍至少再采样 1 轮，
/// 观察是否触发后台异步重绘；每轮先睡 `step` 再采帧（命中返回的那一轮不再
/// 多睡）。新帧含加载指示或指纹相对上一帧变化 → 重置稳定计数并跟进最新帧；
/// 非加载且指纹一致 → 稳定计数 +1，连续 2 轮稳定立即返回最新真值帧；到
/// `max_wait` 返回最新非加载帧（全程加载则兜底最后一帧）。
/// I-101（C050）起生产链路改用 [`stabilize_usage_screen_fresh`]；本函数按
/// 契约保留兼容既有 5 个确定性单测（仅测试构建引用，非测试构建标 dead_code）。
#[allow(dead_code)]
async fn stabilize_usage_screen<F, Fut>(
    initial_screen: String,
    mut capture: F,
    step: Duration,
    max_wait: Duration,
) -> String
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = String>,
{
    let deadline = Instant::now() + max_wait;
    // `latest`：最新观察帧（含瞬态加载帧，仅用于全加载兜底）；`truth`：
    // 最新非加载真值帧（正常返回值）。
    let mut latest = initial_screen;
    let mut truth = if screen_has_loading_indicator(&latest) {
        None
    } else {
        Some(latest.clone())
    };
    let mut prev_fingerprint = usage_screen_fingerprint(&latest);
    let mut stable_count = 0usize;
    loop {
        tokio::time::sleep(step).await;
        let frame = capture().await;
        let loading = screen_has_loading_indicator(&frame);
        let fingerprint = usage_screen_fingerprint(&frame);
        if loading || fingerprint != prev_fingerprint {
            // 瞬态加载帧或后台异步重绘：重置稳定计数，跟进最新帧。
            stable_count = 0;
            latest = frame.clone();
        } else {
            // 非加载且指纹与上一帧一致：稳定一轮。
            stable_count += 1;
        }
        if !loading {
            truth = Some(frame);
        }
        prev_fingerprint = fingerprint;
        if stable_count >= 2 {
            return truth.unwrap_or(latest);
        }
        if Instant::now() >= deadline {
            return truth.unwrap_or(latest);
        }
    }
}

// ─── I-101：/usage 真值重绘判定与过期旧缓存自动补刷（C050）──────────

/// [`stabilize_usage_screen_fresh`] 的返回：稳定真值帧 + 是否观测到真值重绘
///（指纹相对首帧变化且非加载态）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct StabilizedUsageScreen {
    screen: String,
    observed_refresh: bool,
}

/// I-101 真值重绘稳定观察器（生产参数：step=300ms、min_wait=2500ms、
/// max_wait=4500ms）：
/// ① 观测到 `fingerprint != initial_fingerprint` 且非加载态 → 置
///    `observed_refresh = true`，连续 1 轮额外稳定（共 2 帧一致）即提前
///    返回（绝不傻等 min_wait）；
/// ② 未观测到变化前至少等待 `min_wait`（根治原 600ms 静止早退误吃 agy
///    1–2.5s 后台重绘前的旧缓存帧）；
/// ③ 到 `max_wait` 兑底返回最新非加载帧（全程加载则兑底最后一帧）。
/// 原 [`stabilize_usage_screen`] 保留兼容既有单测。
async fn stabilize_usage_screen_fresh<F, Fut>(
    initial_screen: String,
    mut capture: F,
    step: Duration,
    min_wait: Duration,
    max_wait: Duration,
) -> StabilizedUsageScreen
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = String>,
{
    let started = Instant::now();
    let deadline = started + max_wait;
    let min_deadline = started + min_wait;
    let initial_fingerprint = usage_screen_fingerprint(&initial_screen);
    // `latest`：最新观察帧（含瞬态加载帧，仅用于全加载兑底）；`truth`：
    // 最新非加载真值帧（正常返回值）。
    let mut latest = initial_screen;
    let mut truth = if screen_has_loading_indicator(&latest) {
        None
    } else {
        Some(latest.clone())
    };
    let mut observed_refresh = false;
    let mut prev_fingerprint = initial_fingerprint.clone();
    let mut stable_count = 0usize;
    loop {
        tokio::time::sleep(step).await;
        let frame = capture().await;
        let loading = screen_has_loading_indicator(&frame);
        let fingerprint = usage_screen_fingerprint(&frame);
        if !loading && fingerprint != initial_fingerprint {
            observed_refresh = true;
        }
        if loading || fingerprint != prev_fingerprint {
            // 瞬态加载帧或后台异步重绘：重置稳定计数，跟进最新帧。
            stable_count = 0;
            latest = frame.clone();
        } else {
            // 非加载且指纹与上一帧一致：稳定一轮。
            stable_count += 1;
        }
        if !loading {
            truth = Some(frame);
        }
        prev_fingerprint = fingerprint;
        // ① 已观测到真值重绘：再稳 1 轮（共 2 帧一致）即提前返回。
        if observed_refresh && stable_count >= 1 {
            return StabilizedUsageScreen {
                screen: truth.unwrap_or(latest),
                observed_refresh,
            };
        }
        // ② 未观测到重绘：至少观察满 min_wait 才允许稳定返回。
        if Instant::now() >= min_deadline && stable_count >= 2 {
            return StabilizedUsageScreen {
                screen: truth.unwrap_or(latest),
                observed_refresh,
            };
        }
        if Instant::now() >= deadline {
            return StabilizedUsageScreen {
                screen: truth.unwrap_or(latest),
                observed_refresh,
            };
        }
    }
}

/// I-101 纯函数：判定 `/usage` 抓屏是否呈现「过期旧缓存」特征 ——
/// ① 任一 5h 窗口剩余为 `0%`；② 存在 7d（weekly）窗口但缺失 5h 窗口；
/// ③ 全部窗口既无 `Refreshes`/`Resets` 倒计时也无 `Quota available` 满血
/// 健康标志（半渲染缺详情帧）。注：满血真值（全 100% + `Quota available`）
/// 天然无任何倒计时，故 ③ 的「缺少 Refreshes/Resets」以「也无 Quota
/// available」为前提，否则会把正常满血真值误判为旧缓存（契约用例要求
/// 满血真值判 `false`）。正常带倒计时的部分消耗真值判 `false`；无窗口的
/// 无关屏不判旧缓存（外层面板标志已把关）。
pub(crate) fn screen_looks_like_stale_usage_cache(screen: &str) -> bool {
    let snap = parse_agy_tui_usage_screen(screen, "", Utc::now());
    if snap.windows.is_empty() {
        return false;
    }
    let weekly_count = snap
        .windows
        .iter()
        .filter(|w| w.id.ends_with("weekly"))
        .count();
    let five_hour: Vec<&QuotaWindow> = snap
        .windows
        .iter()
        .filter(|w| w.id.ends_with("5h"))
        .collect();
    // ① 任一 5h 窗口剩余 0%：I-101 实况旧缓存特征（5h=0%、7d 维持旧值）。
    if five_hour.iter().any(|w| w.remaining_percent == 0) {
        return true;
    }
    // ② 存在 7d 窗口但缺失 5h 窗口：半渲染帧。
    if weekly_count > 0 && five_hour.is_empty() {
        return true;
    }
    // ③ 全部窗口既无倒计时也无满血健康标志：缺详情的可疑帧。
    !snap.windows.iter().any(|w| {
        matches!(
            w.detail.as_deref(),
            Some(d) if d.contains("Refreshes") || d.contains("Resets") || d == "Quota available"
        )
    })
}

/// I-101（C050 修正）补刷段稳定观察窗口（纯函数）：给定面板等待已耗时
/// `panel_wait_elapsed`，返回 `(min_wait, max_wait)`：
/// - `max_wait` = 总补刷预算 [`USAGE_REFILL_BUDGET_MS`] 饱和减去面板等待
///   （总补刷等待封顶 2.5s，绝不因补刷无限延长）；
/// - `min_wait` = C050 真值重绘最小观察 [`USAGE_REFILL_STABILIZE_MIN_WAIT_MS`]（1200ms）
///   饱和减去面板等待——面板等待本身已计入自补发 `/usage` 起的最小观察：
///   面板立即出现时 `(1200ms, 2500ms)`；面板等待 1.5s 后 `(0ms, 1000ms)`
///   （按剩余饱和）。恒有 `min_wait ≤ max_wait`，绝不合写为
///   `min = max = remaining`。
fn refill_stabilize_window(panel_wait_elapsed: Duration) -> (Duration, Duration) {
    let max_wait = Duration::from_millis(USAGE_REFILL_BUDGET_MS).saturating_sub(panel_wait_elapsed);
    let min_wait = Duration::from_millis(USAGE_REFILL_STABILIZE_MIN_WAIT_MS)
        .saturating_sub(panel_wait_elapsed);
    (min_wait, max_wait)
}

// ─── `/usage` 屏幕纯解析 ─────────────────────────────────────────────────

/// 窗口装配中的中间态：分组与标签在 `Weekly Limit Remaining` /
/// `Five Hour Limit Remaining` 行确定，随后等进度条行 / 详情行收口。
struct PendingWindow {
    group: Option<String>,
    suffix: &'static str,
    label: &'static str,
    percent: Option<f64>,
}

/// 分组归属判定（分组显示名为 [`GROUP_GEMINI`] / [`GROUP_CLAUDE_GPT`]）：从
/// `Models within this group:` 的模型名关键词判定；未知未来分组回退到最近的
/// 全大写分组头（Title Case）。
fn group_label_from_models(models: &str, last_header: Option<&str>) -> Option<String> {
    if models.contains("Gemini") {
        return Some(GROUP_GEMINI.to_string());
    }
    if models.contains("Claude") || models.contains("GPT") {
        return Some(GROUP_CLAUDE_GPT.to_string());
    }
    last_header.map(title_case_header)
}

fn title_case_header(header: &str) -> String {
    header
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 全大写分组头识别（如 `GEMINI MODELS`），供未来新增分组回退使用。
fn is_uppercase_header(line: &str) -> bool {
    let has_letter = line.chars().any(|c| c.is_ascii_alphabetic());
    has_letter && line == line.to_ascii_uppercase() && !line.contains(':') && !line.contains('%')
}

/// 缩进续行判定（详情句折行拼接用）：非空、非 `Weekly Limit`/`Five Hour`
/// 标签行、非 `Models within this group:`、非全大写分组头、非 `│` 帮助块、
/// 非 `↑/↓` 页脚、非进度条行。满足以上全部排除条件才视为续行。
fn is_continuation_line(line: &str) -> bool {
    let trimmed = line.trim();
    !(trimmed.is_empty()
        || trimmed == "Weekly Limit Remaining"
        || trimmed == "Five Hour Limit Remaining"
        || trimmed.starts_with("Models within this group:")
        || is_uppercase_header(trimmed)
        || trimmed.starts_with('│')
        || trimmed.starts_with('↑')
        || trimmed.starts_with('['))
}

/// 分组 → 窗口 id 前缀：`GEMINI MODELS` → `gemini`、`CLAUDE AND GPT MODELS` →
/// `claude-gpt`（丢弃 "MODELS"/"MODEL"/"AND"/"&" 装饰词；显示名变拼写而
/// `id` 接缝不变）。
fn group_slug(group: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for token in group.split(|c: char| !c.is_ascii_alphanumeric()) {
        let lower = token.trim().to_ascii_lowercase();
        if lower.is_empty() || lower == "models" || lower == "model" || lower == "and" {
            continue;
        }
        parts.push(lower);
    }
    parts.join("-")
}

/// 从进度条行尾提取末尾的 `N.NN%`（百分比数字嵌在进度条行，不是独立行）。
fn extract_trailing_percent(line: &str) -> Option<f64> {
    let pct_end = line.rfind('%')?;
    let bytes = line.as_bytes();
    let mut start = pct_end;
    while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
        start -= 1;
    }
    let num = &line[start..pct_end];
    if !num.chars().any(|c| c.is_ascii_digit()) {
        return None;
    }
    num.parse::<f64>().ok()
}

/// 倒计时解析：兼容任意子集组合（`Xd Yh Zm` / `Yh Zm` / `Zm` / `Xd Yh` / `Xh`），
/// 返回总秒数。
fn parse_countdown_seconds(text: &str) -> Option<i64> {
    let mut total: i64 = 0;
    let mut found = false;
    let mut digits = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        let unit_secs = match ch {
            'd' if !digits.is_empty() => 86_400,
            'h' if !digits.is_empty() => 3_600,
            'm' if !digits.is_empty() => 60,
            _ => {
                digits.clear();
                continue;
            }
        };
        total += digits.parse::<i64>().ok()? * unit_secs;
        digits.clear();
        found = true;
    }
    found.then_some(total)
}

/// 解析 `refresh(es) in` 之后的时间片段为 `(总秒数, 天, 时, 分)`：短格式
/// （`6d 10h 29m`，仅含数字、空格与 `d`/`h`/`m`）复用 [`parse_countdown_seconds`]
/// 后按总秒数分解；英文长格式（`N day(s)` / `N hour(s)` / `N minute(s)` /
/// `N min(s)`，忽略逗号与 `and`）逐词累积。未发现任何「数字 + 单位」组合
/// 返回 `None`。
fn parse_refresh_fragment(fragment: &str) -> Option<(i64, i64, i64, i64)> {
    if fragment
        .chars()
        .all(|c| c.is_ascii_digit() || c == ' ' || c == 'd' || c == 'h' || c == 'm')
    {
        let secs = parse_countdown_seconds(fragment)?;
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        let mins = (secs % 3_600) / 60;
        return Some((secs, days, hours, mins));
    }
    let mut days = 0i64;
    let mut hours = 0i64;
    let mut mins = 0i64;
    let mut found = false;
    let mut pending_number: Option<i64> = None;
    for word in fragment.split_whitespace() {
        let token = word.trim_matches(',');
        let lower = token.to_ascii_lowercase();
        let mut chars = lower.chars();
        let (number_part, last_char) = match chars.next_back() {
            Some(c) => (chars.as_str(), c),
            None => continue,
        };
        // 纯数字 token：等待后续英文单位词（`5 days` / `18 hours`）。
        if let Ok(n) = lower.parse::<i64>() {
            pending_number = Some(n);
            continue;
        }
        // 短格式混入长片段：`5d` / `10h` / `29m` 单字符单位尾缀。
        if let Ok(n) = number_part.parse::<i64>() {
            match last_char {
                'd' => {
                    days += n;
                    found = true;
                    pending_number = None;
                }
                'h' => {
                    hours += n;
                    found = true;
                    pending_number = None;
                }
                'm' => {
                    mins += n;
                    found = true;
                    pending_number = None;
                }
                _ => {} // 非单位尾缀（如 `5-hour`）忽略
            }
            continue;
        }
        // 长格式英文单位词（`and` 等非单位词直接忽略）。
        if let Some(n) = pending_number.take() {
            match lower.as_str() {
                "day" | "days" => {
                    days += n;
                    found = true;
                }
                "hour" | "hours" => {
                    hours += n;
                    found = true;
                }
                "minute" | "minutes" | "min" | "mins" => {
                    mins += n;
                    found = true;
                }
                _ => {}
            }
        }
    }
    found.then_some((days * 86_400 + hours * 3_600 + mins * 60, days, hours, mins))
}

/// 从任意详情行（`Refreshes in ...` / `Disabled: ...` / 带警告前缀长句）
/// 提取并归一化刷新倒计时，返回 `(reset_at_rfc3339, detail)`：不区分大小写
/// 定位 `"refreshes in "` / `"refresh in "`，截取其后至 `.` / `;` / 换行前的
/// 片段，经 [`parse_refresh_fragment`] 解析出 `(总秒数, 天, 时, 分)` 后返回
/// `(RFC3339 reset_at = now_utc + 总秒数, "Refreshes in <标准化倒计时>")`。
/// 标准化规则：按序拼非零段（`5d 0h 27m` 的中间零小时保留 `0h`；`5 days` →
/// `5d`；`4 days, 18 hours` → `4d 18h`；`1 hour, 57 minutes` → `1h 57m`）。
/// 无标记、片段不含可解析时间或全零片段 → `(None, None)`。
fn extract_normalized_refresh_detail(
    text: &str,
    now_utc: DateTime<Utc>,
) -> (Option<String>, Option<String>) {
    const MARKERS: [&str; 2] = ["refreshes in ", "refresh in "];
    let lower = text.to_ascii_lowercase();
    let Some(start) = MARKERS
        .iter()
        .find_map(|marker| lower.find(marker).map(|idx| idx + marker.len()))
    else {
        return (None, None);
    };
    let fragment = text[start..]
        .split(['.', ';', '\n'])
        .next()
        .unwrap_or("");
    let Some((secs, days, hours, mins)) = parse_refresh_fragment(fragment) else {
        return (None, None);
    };
    let mut segments: Vec<String> = Vec::new();
    if days > 0 {
        segments.push(format!("{days}d"));
    }
    if days > 0 && hours == 0 && mins > 0 {
        segments.push("0h".to_string()); // `5d 0h 27m`：中间零小时占位
    } else if hours > 0 {
        segments.push(format!("{hours}h"));
    }
    if mins > 0 {
        segments.push(format!("{mins}m"));
    }
    if segments.is_empty() {
        return (None, None); // 全零片段视为无有效倒计时
    }
    let reset_at = (now_utc + ChronoDuration::seconds(secs))
        .to_rfc3339_opts(SecondsFormat::Secs, true);
    (
        Some(reset_at),
        Some(format!("Refreshes in {}", segments.join(" "))),
    )
}

fn build_window(
    win: PendingWindow,
    remaining_percent: i32,
    reset_at: Option<String>,
    detail: Option<String>,
) -> QuotaWindow {
    let id = match win.group.as_deref() {
        Some(group) => format!("{}-{}", group_slug(group), win.suffix),
        None => win.suffix.to_string(),
    };
    QuotaWindow {
        id,
        label: win.label.to_string(),
        group: win.group,
        remaining_percent: remaining_percent.clamp(0, 100),
        reset_at,
        detail,
    }
}

fn round_percent(percent: Option<f64>) -> i32 {
    percent.unwrap_or(0.0).round().clamp(0.0, 100.0) as i32
}

/// 详情行收口：先把缩进续行（[`is_continuation_line`]）用空格拼回完整句子，
/// 再经 [`extract_normalized_refresh_detail`] 归一化提取 `Refreshes in ...`；
/// `Disabled:` 完全无时间片段时兑底 `(None, Some("Disabled"))`（绝不输出整段
/// 英文长警告或「周限已满」中文拼句）。`is_disabled` ⇒ `remaining_percent=0`，
/// 其余取进度条百分比。
#[allow(clippy::too_many_arguments)]
fn push_detail_window(
    win: PendingWindow,
    first_line: &str,
    lines: &[&str],
    idx: &mut usize,
    is_disabled: bool,
    now_utc: DateTime<Utc>,
    windows: &mut Vec<QuotaWindow>,
) {
    let mut sentence = first_line.to_string();
    while *idx < lines.len() && is_continuation_line(lines[*idx]) {
        sentence.push(' ');
        sentence.push_str(lines[*idx].trim());
        *idx += 1;
    }
    let (reset_at, detail) = extract_normalized_refresh_detail(&sentence, now_utc);
    let (reset_at, detail) = if is_disabled && reset_at.is_none() && detail.is_none() {
        (None, Some("Disabled".to_string()))
    } else {
        (reset_at, detail)
    };
    let remaining = if is_disabled {
        0
    } else {
        round_percent(win.percent)
    };
    windows.push(build_window(win, remaining, reset_at, detail));
}

/// `/usage` 抓屏纯解析：屏幕文本 + `updated_at` + `now_utc` → [`QuotaSnapshot`]。
/// 每个分组内按出现顺序先 `Weekly Limit Remaining` 再 `5h` 窗；`Quota available`
/// ⇒ `remaining_percent=100`、`reset_at=None`；`Refreshes in <倒计时>` ⇒ 相对
/// `now_utc` 算 RFC3339 `reset_at`；`Disabled:` 行与进度条后的带警告前缀长句
/// ⇒ 先把缩进续行（[`is_continuation_line`]）拼回完整句子，再经
/// [`extract_normalized_refresh_detail`] 归一化为 `Refreshes in <倒计时>` +
/// 精确 `reset_at`；完全无时间片段的 `Disabled:` 兜底 `(None, Some("Disabled"))`
/// 与 `remaining_percent=0`（绝不输出整段英文长警告）。
pub fn parse_agy_tui_usage_screen(
    screen: &str,
    updated_at: &str,
    now_utc: DateTime<Utc>,
) -> QuotaSnapshot {
    let mut windows: Vec<QuotaWindow> = Vec::new();
    let mut account_email: Option<String> = None;
    let mut current_group: Option<String> = None;
    let mut last_header: Option<String> = None;
    let mut pending: Option<PendingWindow> = None;

    let lines: Vec<&str> = screen.lines().collect();
    let mut idx = 0usize;
    while idx < lines.len() {
        let raw = lines[idx];
        idx += 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("Account:") {
            if account_email.is_none() {
                let email = rest.trim();
                if !email.is_empty() {
                    account_email = Some(email.to_string());
                }
            }
            if let Some(win) = pending.take() {
                windows.push(build_window(
                    win,
                    round_percent(None),
                    None,
                    None,
                ));
            }
            continue;
        }

        if is_uppercase_header(trimmed) {
            last_header = Some(trimmed.to_string());
        }

        if let Some(models) = trimmed.strip_prefix("Models within this group:") {
            current_group = group_label_from_models(models.trim(), last_header.as_deref());
            if let Some(win) = pending.take() {
                windows.push(build_window(win, round_percent(None), None, None));
            }
            continue;
        }

        let label_hit = if trimmed == "Weekly Limit Remaining" {
            Some(("weekly", "Weekly Limit"))
        } else if trimmed == "Five Hour Limit Remaining" {
            Some(("5h", "5h Limit"))
        } else {
            None
        };
        if let Some((suffix, label)) = label_hit {
            if let Some(win) = pending.take() {
                windows.push(build_window(win, round_percent(None), None, None));
            }
            pending = Some(PendingWindow {
                group: current_group.clone(),
                suffix,
                label,
                percent: None,
            });
            continue;
        }

        if let Some(win) = pending.take() {
            // `Disabled:` 行（无百分比行的耗尽态）：先拼续行，再归一化提取。
            if trimmed.starts_with("Disabled:") {
                push_detail_window(win, trimmed, &lines, &mut idx, true, now_utc, &mut windows);
                continue;
            }
            if let Some(pct) = extract_trailing_percent(trimmed) {
                pending = Some(PendingWindow {
                    percent: Some(pct),
                    ..win
                });
                continue;
            }
            if trimmed == "Quota available" {
                let remaining = win.percent.map(|p| p.round().clamp(0.0, 100.0) as i32).unwrap_or(100);
                windows.push(build_window(win, remaining, None, Some(trimmed.to_string())));
                continue;
            }
            // 进度条后的 `Refreshes in` 倒计时行与带警告前缀长句（You have
            // hit/used ...）：同样拼续行后统一归一化提取。
            if trimmed.starts_with("Refreshes in")
                || trimmed.to_ascii_lowercase().contains("refresh")
            {
                push_detail_window(win, trimmed, &lines, &mut idx, false, now_utc, &mut windows);
                continue;
            }
            // 非窗口内容行（│ 帮助文本、页脚等）：保守收口挂起窗口。
            windows.push(build_window(win, round_percent(None), None, None));
        }
    }
    if let Some(win) = pending.take() {
        windows.push(build_window(win, round_percent(None), None, None));
    }

    let supported = screen.contains(USAGE_PANEL_TITLE) || !windows.is_empty();
    QuotaSnapshot {
        supported,
        // 039 S1 契约 AT1：套餐真值来自横幅行提取（[`extract_plan_tier_from_screen`]），
        // 无横幅 → `None`（不再硬编码 `Some("Antigravity")`）。
        plan_tier: extract_plan_tier_from_screen(screen),
        account_email,
        windows,
        is_forbidden: false,
        error: if supported {
            None
        } else {
            Some("未在 /usage 屏幕中识别到「Models & Quota」面板".to_string())
        },
        updated_at: updated_at.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // 测试隔离：socket 环境变量为进程全局态，统一取模块级共享锁
    // [`socket_env_test_lock`]（与 api::mod 集成测试互斥）。

    struct EnvVarRestore {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl Drop for EnvVarRestore {
        fn drop(&mut self) {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// 临时改写进程环境变量（锁外调用；锁由调用方持有）。
    fn set_env_var_os(key: &'static str, value: Option<&str>) -> EnvVarRestore {
        let prev = std::env::var_os(key);
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        EnvVarRestore { key, prev }
    }

    const ACC1_SCREEN: &str = r#"  ▄▀▀      ▀▀▄
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
└ Models & Quota
  Account: acc1@example.com
GEMINI MODELS
  Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), O
  Weekly Limit Remaining
    [██████████████████████████████████████████████████] 100.00%
    Quota available
  Five Hour Limit Remaining
    [██████████████████████████████████████████████████] 100.00%
    Quota available
CLAUDE AND GPT MODELS
  Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B
  Weekly Limit Remaining
    [██████████████████████████████████████████████████] 100.00%
    Quota available
  Five Hour Limit Remaining
    [██████████████████████████████████████████████████] 100.00%
    Quota available
  │Within each group, models share a weekly limit and a 5-hour limit. Quota is
  │consumed proportionally to the cost of the tokens. Thus, limits will last
  │longer with shorter tasks or using more cost-effective models. The 5-hour
  (1–27 of 30 lines)
  ↑/↓ Scroll · pgup/pgdown Page · ctrl+end Bottom · ctrl+home Top · esc Close
                                                                                                                    Claude Opus 5.5 · medium"#;
    const ACC2_SCREEN: &str = r#"  ▄▀▀      ▀▀▄
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
└ Models & Quota
  Account: acc2@example.com
GEMINI MODELS
  Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Argon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), O
  Weekly Limit Remaining
    [███████████████████████████████░░░░░░░░░░░░░░░░░░░] 62.16%
    Refreshes in 6d 10h 29m
  Five Hour Limit Remaining
    [███████████████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░] 46.52%
    Refreshes in 1h 29m
CLAUDE AND GPT MODELS
  Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B
  Weekly Limit Remaining
    [░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░] 0.00%
    Refreshes in 5d 0h 27m
  Five Hour Limit Remaining
    Disabled: You have hit your weekly limit, the 5-hour limit does not currently apply. Your weekly limit will fully refresh in 5 days.
  │Within each group, models share a weekly limit and a 5-hour limit. Quota is
  │consumed proportionally to the cost of the tokens. Thus, limits will last
  │longer with shorter tasks or using more cost-effective models. The 5-hour
  │limit smooths out aggregate demand to fairly distribute global capacity
  (1–27 of 29 lines)
  ↑/↓ Scroll · pgup/pgdown Page · ctrl+end Bottom · ctrl+home Top · esc Close
                                                                                                                 auto · Gemini 4 Neon · high"#;

    const UPDATED_AT: &str = "2026-11-26T21:15:40Z";

    fn baseline_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 26, 21, 15, 40).unwrap()
    }

    /// 实屏样本 1（全满）：4 窗口全 100%、无重置、detail 均为 "Quota available"。
    #[test]
    fn parse_usage_screen_acc1_full_quota_matches_leader_baseline() {
        let snap = parse_agy_tui_usage_screen(ACC1_SCREEN, UPDATED_AT, baseline_now());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        // 契约 AT1（039 S1）：屏幕无套餐横幅 → plan_tier=None（不再硬编码）。
        assert_eq!(snap.plan_tier.as_deref(), None);
        assert_eq!(snap.account_email.as_deref(), Some("acc1@example.com"));
        let ids: Vec<&str> = snap.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(
            ids,
            ["gemini-weekly", "gemini-5h", "claude-gpt-weekly", "claude-gpt-5h"]
        );
        for w in &snap.windows {
            assert_eq!(w.remaining_percent, 100, "window {} remaining", w.id);
            assert_eq!(w.reset_at, None, "window {} reset_at", w.id);
            assert_eq!(w.detail.as_deref(), Some("Quota available"), "window {}", w.id);
        }
        assert_eq!(snap.windows[0].label, "Weekly Limit");
        assert_eq!(snap.windows[0].group.as_deref(), Some("GEMINI MODELS"));
        assert_eq!(snap.windows[1].label, "5h Limit");
        assert_eq!(snap.windows[1].group.as_deref(), Some("GEMINI MODELS"));
        assert_eq!(snap.windows[2].label, "Weekly Limit");
        assert_eq!(snap.windows[2].group.as_deref(), Some("CLAUDE AND GPT MODELS"));
        assert_eq!(snap.windows[3].label, "5h Limit");
        assert_eq!(snap.windows[3].group.as_deref(), Some("CLAUDE AND GPT MODELS"));
    }

    /// 实屏样本 2（部分消耗 + 周限耗尽 + Disabled）：62/47/0/0、三个倒计时，
    /// 第 4 条 `Disabled:` 长句归一化为 `Refreshes in 5d` + `now + 5d`。
    #[test]
    fn parse_usage_screen_acc2_partial_and_disabled_matches_leader_baseline() {
        let snap = parse_agy_tui_usage_screen(ACC2_SCREEN, UPDATED_AT, baseline_now());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        // 契约 AT1（039 S1）：屏幕无套餐横幅 → plan_tier=None（不再硬编码）。
        assert_eq!(snap.plan_tier.as_deref(), None);
        assert_eq!(snap.account_email.as_deref(), Some("acc2@example.com"));
        let window = |id: &str| {
            snap.windows
                .iter()
                .find(|w| w.id == id)
                .unwrap_or_else(|| panic!("missing window {id}"))
        };

        let gemini_weekly = window("gemini-weekly");
        assert_eq!(gemini_weekly.remaining_percent, 62); // 62.16% 四舍五入
        assert_eq!(gemini_weekly.reset_at.as_deref(), Some("2026-12-03T07:44:40Z"));
        assert!(gemini_weekly
            .detail
            .as_deref()
            .unwrap()
            .contains("Refreshes in 6d 10h 29m"));
        assert_eq!(gemini_weekly.group.as_deref(), Some("GEMINI MODELS"));

        let gemini_5h = window("gemini-5h");
        assert_eq!(gemini_5h.remaining_percent, 47); // 46.52% 四舍五入
        assert_eq!(gemini_5h.reset_at.as_deref(), Some("2026-11-26T22:44:40Z"));
        assert!(gemini_5h
            .detail
            .as_deref()
            .unwrap()
            .contains("Refreshes in 1h 29m"));
        assert_eq!(gemini_5h.group.as_deref(), Some("GEMINI MODELS"));

        let claude_weekly = window("claude-gpt-weekly");
        assert_eq!(claude_weekly.remaining_percent, 0); // 0.00%
        assert_eq!(claude_weekly.reset_at.as_deref(), Some("2026-12-01T21:42:40Z"));
        assert!(claude_weekly
            .detail
            .as_deref()
            .unwrap()
            .contains("Refreshes in 5d 0h 27m"));
        assert_eq!(claude_weekly.group.as_deref(), Some("CLAUDE AND GPT MODELS"));

        let claude_5h = window("claude-gpt-5h");
        assert_eq!(claude_5h.remaining_percent, 0);
        assert_eq!(claude_5h.reset_at.as_deref(), Some("2026-12-01T21:15:40Z")); // now + 5d 整
        assert_eq!(claude_5h.detail.as_deref(), Some("Refreshes in 5d"));
        assert_eq!(claude_5h.group.as_deref(), Some("CLAUDE AND GPT MODELS"));
    }

    /// 契约 AT1（039 S1）：`/usage` 屏含套餐横幅行 → `plan_tier =
    /// Some("Google AI Pro")`（ASCII Logo 前缀横幅同样命中），窗口解析不受
    /// 横幅行影响。
    #[test]
    fn parse_usage_screen_extracts_plan_tier_from_banner_line() {
        let screen = format!("       ▀▀▀▀▀▀       user@example.com (Google AI Pro)\n{ACC1_SCREEN}");
        let snap = parse_agy_tui_usage_screen(&screen, UPDATED_AT, baseline_now());
        assert!(snap.supported);
        assert!(snap.error.is_none());
        assert_eq!(snap.plan_tier.as_deref(), Some("Google AI Pro"));
        assert_eq!(snap.windows.len(), 4);
    }

    /// 契约 AT1 五个输入用例逐个断言：短格式原样、长格式归一化、`reset_at`
    /// 精确；另验 `5d 0h 27m` 中间零小时保留与无标记 → `(None, None)`。
    #[test]
    fn extract_normalized_refresh_detail_covers_at1_input_cases() {
        let now = baseline_now();
        let (reset, detail) = extract_normalized_refresh_detail("Refreshes in 6d 4h 39m", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 6d 4h 39m"));
        assert_eq!(reset.as_deref(), Some("2026-12-03T01:54:40Z")); // now + 6d 4h 39m
        let (reset, detail) = extract_normalized_refresh_detail("Refreshes in 4h 44m", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 4h 44m"));
        assert_eq!(reset.as_deref(), Some("2026-11-27T01:59:40Z")); // now + 4h 44m
        let (reset, detail) = extract_normalized_refresh_detail(
            "Disabled: You have hit your weekly limit, the 5-hour limit does not currently apply. Your weekly limit will fully refresh in 4 days, 18 hours.",
            now,
        );
        assert_eq!(detail.as_deref(), Some("Refreshes in 4d 18h"));
        assert_eq!(reset.as_deref(), Some("2026-12-01T15:15:40Z")); // now + 4d 18h
        let (reset, detail) = extract_normalized_refresh_detail(
            "Disabled: You have hit your weekly limit, the 5-hour limit does not currently apply. Your weekly limit will fully refresh in 5 days.",
            now,
        );
        assert_eq!(detail.as_deref(), Some("Refreshes in 5d"));
        assert_eq!(reset.as_deref(), Some("2026-12-01T21:15:40Z")); // now + 5d
        let (reset, detail) = extract_normalized_refresh_detail(
            "You have used some of your 5-hour limit, it will fully refresh in 1 hour, 57 minutes.",
            now,
        );
        assert_eq!(detail.as_deref(), Some("Refreshes in 1h 57m"));
        assert_eq!(reset.as_deref(), Some("2026-11-26T23:12:40Z")); // now + 1h 57m
        // `5d 0h 27m`：中间零小时保留 `0h`。
        let (_, detail) = extract_normalized_refresh_detail("Refreshes in 5d 0h 27m", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 5d 0h 27m"));
        // 无 refresh(es) in → (None, None)。
        let (reset, detail) = extract_normalized_refresh_detail("Quota available", now);
        assert_eq!((reset, detail), (None, None));
    }

    /// `Disabled:` 长句跨行折行：首行末尾 `... refresh in 4 days, 18` + 缩进
    /// 续行 `hours.` 拼回后归一化为 `Refreshes in 4d 18h`；完全无时间片段的
    /// `Disabled:` 兜底 `(None, Some("Disabled"))`。
    #[test]
    fn parse_usage_screen_joins_wrapped_disabled_line_and_falls_back() {
        let screen = r#"└ Models & Quota
  Account: acc@example.com
CLAUDE AND GPT MODELS
  Models within this group: Claude Opus 5.5, Claude Sonnet 5.5, GPT-OSS 120B
  Five Hour Limit Remaining
    Disabled: You have hit your weekly limit, the 5-hour limit does not currently apply. Your weekly limit will fully refresh in 4 days, 18
    hours.
"#;
        let snap = parse_agy_tui_usage_screen(screen, UPDATED_AT, baseline_now());
        assert!(snap.supported);
        let win = snap
            .windows
            .iter()
            .find(|w| w.id == "claude-gpt-5h")
            .expect("claude-gpt-5h window");
        assert_eq!(win.remaining_percent, 0);
        assert_eq!(win.reset_at.as_deref(), Some("2026-12-01T15:15:40Z")); // now + 4d 18h
        assert_eq!(win.detail.as_deref(), Some("Refreshes in 4d 18h"));

        // `Disabled:` 完全无时间片段 → 兜底 `(None, Some("Disabled"))`。
        let no_time = r#"└ Models & Quota
  Account: acc@example.com
CLAUDE AND GPT MODELS
  Models within this group: Claude Opus 5.5, GPT-OSS 120B
  Five Hour Limit Remaining
    Disabled: manual pause without any timing information
"#;
        let snap = parse_agy_tui_usage_screen(no_time, UPDATED_AT, baseline_now());
        let win = snap
            .windows
            .iter()
            .find(|w| w.id == "claude-gpt-5h")
            .expect("claude-gpt-5h window");
        assert_eq!(win.remaining_percent, 0);
        assert_eq!(win.reset_at, None);
        assert_eq!(win.detail.as_deref(), Some("Disabled"));
    }

    /// 第 1–3 条带警告前缀长句（进度条后）：只提取 `refresh(es) in <片段>`
    /// 归一化，绝不输出整段英文警告；续行折行（`... more` + `quickly.`、
    /// `... 57` + `minutes.`）拼回后解析。
    #[test]
    fn parse_usage_screen_normalizes_prefixed_warning_sentences() {
        let screen = r#"└ Models & Quota
  Account: acc@example.com
GEMINI MODELS
  Models within this group: Gemini 4 Neon, Gemini 4 Carbon
  Weekly Limit Remaining
    [░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░] 0.00%
    You have hit your weekly limit, it refreshes in 5 days. If on a supported paid plan, this limit may refresh more
    quickly.
  Five Hour Limit Remaining
    [██████████████████████████████████████████████] 62.50%
    You have used some of your 5-hour limit, it will fully refresh in 1 hour, 57
    minutes.
"#;
        let snap = parse_agy_tui_usage_screen(screen, UPDATED_AT, baseline_now());
        assert!(snap.supported);
        let weekly = snap
            .windows
            .iter()
            .find(|w| w.id == "gemini-weekly")
            .expect("gemini-weekly window");
        assert_eq!(weekly.remaining_percent, 0);
        assert_eq!(weekly.reset_at.as_deref(), Some("2026-12-01T21:15:40Z")); // now + 5d
        assert_eq!(weekly.detail.as_deref(), Some("Refreshes in 5d"));
        assert_eq!(weekly.group.as_deref(), Some("GEMINI MODELS"));
        let five_hour = snap
            .windows
            .iter()
            .find(|w| w.id == "gemini-5h")
            .expect("gemini-5h window");
        assert_eq!(five_hour.remaining_percent, 63); // 62.50% 四舍五入
        assert_eq!(five_hour.reset_at.as_deref(), Some("2026-11-26T23:12:40Z")); // now + 1h 57m
        assert_eq!(five_hour.detail.as_deref(), Some("Refreshes in 1h 57m"));
    }

    /// 分组显示名变更后 `group_slug` 仍归一化为同一窗口 id 前缀（接缝不变：
    /// 窗口 `id` 保持 `gemini-*` / `claude-gpt-*`）。
    #[test]
    fn group_slug_normalizes_new_group_display_names() {
        assert_eq!(group_slug("GEMINI MODELS"), "gemini");
        assert_eq!(group_slug("CLAUDE AND GPT MODELS"), "claude-gpt");
    }

    /// 长格式英文单位词单/复数（days/day/hours/hour/minutes/minute/min）与
    /// `and`/逗号干扰正确累积；无任何时间片段 → `(None, None)`。
    #[test]
    fn parse_refresh_fragment_handles_long_form_unit_variants() {
        let now = baseline_now();
        let (reset, detail) =
            extract_normalized_refresh_detail("will refresh in 2 days and 3 hours", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 2d 3h"));
        assert_eq!(reset.as_deref(), Some("2026-11-29T00:15:40Z")); // now + 2d 3h
        let (_, detail) = extract_normalized_refresh_detail("refreshes in 1 day", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 1d"));
        let (_, detail) = extract_normalized_refresh_detail("refreshes in 1 hour", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 1h"));
        let (_, detail) = extract_normalized_refresh_detail("refreshes in 1 minute", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 1m"));
        let (_, detail) = extract_normalized_refresh_detail("refreshes in 10 mins", now);
        assert_eq!(detail.as_deref(), Some("Refreshes in 10m"));
        let (reset, detail) =
            extract_normalized_refresh_detail("Disabled: no timing fragment here", now);
        assert_eq!((reset, detail), (None, None));
    }

    /// 倒计时解析器兼容任意子集组合。
    #[test]
    fn parse_countdown_handles_every_subset_form() {
        assert_eq!(parse_countdown_seconds("6d 10h 29m"), Some(556_140));
        assert_eq!(parse_countdown_seconds("1h 29m"), Some(5_340));
        assert_eq!(parse_countdown_seconds("45m"), Some(2_700));
        assert_eq!(parse_countdown_seconds("2d 5h"), Some(190_800));
        assert_eq!(parse_countdown_seconds("3h"), Some(10_800));
        assert_eq!(parse_countdown_seconds("7d"), Some(604_800));
        assert_eq!(parse_countdown_seconds("5d 0h 27m"), Some(433_620));
        assert_eq!(parse_countdown_seconds(""), None);
        assert_eq!(parse_countdown_seconds("no timer here"), None);
    }

    /// 039 S1 / C015 套餐真值提取正反例全覆盖：`Google AI Pro` /
    /// `Google AI Ultra` / `Google AI Ultra 20TB` / `Plus` 与 ASCII Logo 前缀
    /// 横幅均提取；无括号 / `(OAuth)`（含大写变体）/ `(Antigravity)` / `()` /
    /// 含冒号 / 空屏 → `None`。
    #[test]
    fn extract_plan_tier_from_screen_covers_at1_banner_cases() {
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (Google AI Pro)\n"),
            Some("Google AI Pro".to_string())
        );
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (Google AI Ultra)\n"),
            Some("Google AI Ultra".to_string())
        );
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (Google AI Ultra 20TB)\n"),
            Some("Google AI Ultra 20TB".to_string())
        );
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (Plus)\n"),
            Some("Plus".to_string())
        );
        // ASCII Logo 前缀的真实 TUI 横幅行同样提取。
        assert_eq!(
            extract_plan_tier_from_screen(
                "       ▀▀▀▀▀▀       user@example.com (Google AI Pro)\n"
            ),
            Some("Google AI Pro".to_string())
        );
        // `Account:` 行：有邮箱但无括号 → 不是横幅 → None。
        assert_eq!(
            extract_plan_tier_from_screen("  Account: user@example.com\n"),
            None
        );
        // 反例：OAuth（含大写变体）/ Antigravity / 空括号 / 含冒号 → None。
        assert_eq!(extract_plan_tier_from_screen("user@example.com (OAuth)\n"), None);
        assert_eq!(extract_plan_tier_from_screen("user@example.com (OAUTH)\n"), None);
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (Antigravity)\n"),
            None
        );
        assert_eq!(extract_plan_tier_from_screen("user@example.com ()\n"), None);
        assert_eq!(
            extract_plan_tier_from_screen("user@example.com (plan: pro)\n"),
            None
        );
        // 全无横幅（空屏 / 无关文本）→ None。
        assert_eq!(extract_plan_tier_from_screen(""), None);
        assert_eq!(extract_plan_tier_from_screen("plain text line\n"), None);
    }

    /// session 名生成：过滤 ASCII 字母数字、取前 8 位小写。
    #[test]
    fn session_name_for_profile_filters_alnum_and_truncates_to_eight() {
        assert_eq!(
            session_name_for_profile("AbC-123_xyz!@9"),
            "agy-quota-abc123xy"
        );
        assert_eq!(
            session_name_for_profile("3f9c2a1e-88b7-4c2d-9e1f-aabbccdd"),
            "agy-quota-3f9c2a1e"
        );
    }

    /// 无关窗格文本不得被解析成配额快照（supported=false + 明确错误）。
    #[test]
    fn parse_usage_screen_rejects_unrelated_pane_text_as_unsupported() {
        let snap =
            parse_agy_tui_usage_screen("some random pane output\n", UPDATED_AT, baseline_now());
        assert!(!snap.supported);
        assert!(snap.windows.is_empty());
        assert!(snap.error.as_deref().unwrap().contains("Models & Quota"));
    }

    /// 空库 / 未知卡路径离线可用：list 空、restart 报「不存在」，全程不触碰
    /// 真实 tmux。
    #[test]
    fn monitor_management_offline_paths_never_touch_tmux() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let crypto = crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let state = AppState {
            config: crate::config::AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(home),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };
        let listed = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(list_monitor_sessions(&state))
            .unwrap();
        assert!(listed.is_empty(), "expected no monitor sessions: {listed:?}");
        let err = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(restart_monitor_session(&state, "no-such-card"))
            .unwrap_err();
        assert!(err.to_string().contains("不存在"), "err: {err}");
    }

    #[test]
    fn build_pane_command_tail_formats_env_pairs_with_equals() {
        let tail = build_pane_command_tail(
            Path::new("/tmp/account-1"),
            false,
            Path::new("/tmp/user"),
            "/usr/local/bin/agy",
        );
        assert_eq!(tail[0], "-c");
        assert_eq!(tail[1], "/tmp/user");
        assert_eq!(tail[2], "--");
        let env_pos = tail.iter().position(|s| s == "env").expect("missing env");
        let bin_pos = tail.len() - 1;
        assert_eq!(tail[bin_pos], "/usr/local/bin/agy");
        let env_args = &tail[env_pos + 1..bin_pos];
        assert!(!env_args.is_empty());
        assert!(
            env_args.iter().all(|a| a.contains('=')),
            "every env arg must be KEY=VALUE, got {env_args:?}"
        );
        assert!(env_args.iter().any(|a| a == "HOME=/tmp/account-1"));
        assert!(env_args.iter().any(|a| a == "AGY_SHIM_BYPASS=1"));
        assert!(env_args.iter().any(|a| a == "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"));
        assert!(!tail.iter().any(|a| a == "HOME"));
    }

    // ---- I-054：/usage 异步重绘稳定抓屏（稳定等待器 + 纯函数单测）----

    /// 由 ACC1_SCREEN 派生的指定百分比真值帧（进度条行 `100.00%` → 目标值；
    /// 4 条窗口行全部替换，指纹随百分比变化）。
    fn usage_screen_with_percent(percent: &str) -> String {
        ACC1_SCREEN.replace("100.00%", percent)
    }

    /// 真值帧 + 底部加载指示行（I-054 瞬态帧夹具；`note` 用 Loading /
    /// Refreshing 区分多帧，均不含指纹关键词，不干扰指纹比较）。
    fn usage_screen_loading(percent: &str, note: &str) -> String {
        format!(
            "{}\n  {} quota…",
            usage_screen_with_percent(percent),
            note
        )
    }

    /// 可注入帧序列的稳定等待器封装：`initial` 为首帧，`frames` 为后续帧
    /// （耗尽后重复末帧）。
    async fn stabilize_with_frames(
        initial: String,
        frames: Vec<String>,
        step: Duration,
        max_wait: Duration,
    ) -> String {
        let mut idx = 0usize;
        stabilize_usage_screen(
            initial,
            || {
                let frame = frames
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| frames[frames.len() - 1].clone());
                idx += 1;
                async move { frame }
            },
            step,
            max_wait,
        )
        .await
    }

    /// 契约用例 ①：首帧即 ready 但带加载指示（旧缓存/0% 瞬态）→ 加载帧全部
    /// 跳过，直到异步重绘出真值且连续稳定 → 取 37% 真值帧，不拖满观察窗。
    #[tokio::test]
    async fn stabilize_usage_screen_skips_loading_frames_until_repaint_settles() {
        let initial = usage_screen_loading("38.00%", "Loading");
        let second_loading = usage_screen_loading("38.00%", "Refreshing");
        let truth = usage_screen_with_percent("37.00%");
        let frames = vec![
            second_loading,
            truth.clone(),
            truth.clone(),
            truth.clone(),
            truth.clone(),
        ];
        let started = std::time::Instant::now();
        let result = stabilize_with_frames(initial, frames, Duration::from_millis(5), Duration::from_millis(500)).await;
        assert_eq!(result, truth, "必须取到重绘后的 37% 真值帧");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "稳定即返回，不拖满观察窗（实际 {:?}）",
            started.elapsed()
        );
    }

    /// 契约用例 ②：首帧旧缓存（38%）→ 第 2 帧异步重绘为真值（37%）→
    /// 连续稳定后返回 37%。
    #[tokio::test]
    async fn stabilize_usage_screen_returns_repainted_truth_after_stale_cache_frame() {
        let stale = usage_screen_with_percent("38.00%");
        let truth = usage_screen_with_percent("37.00%");
        let frames = vec![truth.clone(), truth.clone(), truth.clone(), truth.clone()];
        let result = stabilize_with_frames(stale, frames, Duration::from_millis(5), Duration::from_millis(500)).await;
        assert_eq!(result, truth, "旧缓存帧后必须取到重绘真值 37%");
    }

    /// 契约用例 ③：首帧即真值且无变化 → 连续 2 轮稳定后快速返回，远早于
    /// max_wait。
    #[tokio::test]
    async fn stabilize_usage_screen_returns_quickly_when_first_frame_is_stable_truth() {
        let truth = usage_screen_with_percent("37.00%");
        let started = std::time::Instant::now();
        let result = stabilize_with_frames(
            truth.clone(),
            vec![truth.clone()],
            Duration::from_millis(5),
            Duration::from_millis(500),
        )
        .await;
        assert_eq!(result, truth);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "首帧即真值应快速稳定返回（实际 {elapsed:?}）"
        );
    }

    /// 到点兑底分支 a：真值帧后持续加载瞬态 → max_wait 到点返回最新非加载
    /// 帧（绝不把加载帧当结果）。
    #[tokio::test]
    async fn stabilize_usage_screen_timeout_returns_newest_non_loading_frame() {
        let truth = usage_screen_with_percent("37.00%");
        let loading = usage_screen_loading("37.00%", "Refreshing");
        let frames = vec![
            loading.clone(),
            loading.clone(),
            loading.clone(),
            loading.clone(),
        ];
        let started = std::time::Instant::now();
        let result = stabilize_with_frames(truth.clone(), frames, Duration::from_millis(20), Duration::from_millis(60)).await;
        assert_eq!(result, truth, "到点兑底返回最新非加载帧");
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "必须确实走满观察窗（实际 {:?}）",
            started.elapsed()
        );
    }

    /// 到点兑底分支 b：全程加载 → 返回最后一帧（而非首帧）。
    #[tokio::test]
    async fn stabilize_usage_screen_all_loading_falls_back_to_last_frame_at_deadline() {
        let initial = usage_screen_loading("38.00%", "Loading");
        let later = usage_screen_loading("37.00%", "Refreshing");
        let frames = vec![later.clone(), later.clone(), later.clone(), later.clone()];
        let started = std::time::Instant::now();
        let result = stabilize_with_frames(initial, frames, Duration::from_millis(10), Duration::from_millis(50)).await;
        assert_eq!(result, later, "全程加载 → 兑底返回最后一帧");
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "必须确实走满观察窗（实际 {:?}）",
            started.elapsed()
        );
    }

    /// 纯函数：加载指示忽略大小写匹配 loading / refreshing / fetching；
    /// 真实 ACC1_SCREEN（含 `Refreshes in` 倒计时）不误报。
    #[test]
    fn screen_has_loading_indicator_matches_loading_refreshing_fetching_case_insensitively() {
        assert!(screen_has_loading_indicator("Loading quota…"));
        assert!(screen_has_loading_indicator("LOADING"));
        assert!(screen_has_loading_indicator("REFRESHING DATA"));
        assert!(screen_has_loading_indicator("Fetching models"));
        assert!(!screen_has_loading_indicator(ACC1_SCREEN));
        assert!(!screen_has_loading_indicator("Quota available\n[████████] 37.00%"));
    }

    /// 纯函数：指纹去噪——ANSI 序列、控制字符、光标/时钟行不影响指纹；
    /// 百分比变化必然改变指纹（重绘检测依据）。
    #[test]
    fn usage_screen_fingerprint_strips_ansi_and_noise_lines() {
        let plain = usage_screen_with_percent("37.00%");
        let noisy = format!(
            "\u{1b}[2J\u{1b}[H{}\r\n  > cursor prompt line\n  12:34:56 clock line\n",
            plain.replace("37.00%", "\u{1b}[1m37.00%\u{1b}[0m")
        );
        assert_eq!(
            usage_screen_fingerprint(&noisy),
            usage_screen_fingerprint(&plain),
            "ANSI/控制字符与无关行不进指纹"
        );
        assert_ne!(
            usage_screen_fingerprint(&plain),
            usage_screen_fingerprint(&usage_screen_with_percent("38.00%")),
            "百分比变化必然改变指纹"
        );
        // 全加载帧（无任何配额关键词）→ 空指纹。
        assert_eq!(usage_screen_fingerprint("Loading quota…\n"), "");
    }

    // ---- 064 S1（D-018）：四级树命名与 socket 路由 + 首次引导屏自动跳过 ----

    /// 064 S1：四级树常量与目标串冻结断言 + socket 路由优先级 ——
    /// 默认 `codinghub`；`AGENT_PANEL_TMUX_SOCKET`（非空 trim）优先于旧
    /// `AGENT_PANEL_AGY_TMUX_SOCKET`（非空 trim 兼容 062 单测隔离）；空白值
    /// 视为未设置。布局高度公式 `40*N + (N-1)` 同步验证。
    #[test]
    fn tmux_socket_naming_matches_d018_four_tier_constants() {
        assert_eq!(TMUX_SOCKET, "codinghub");
        assert_eq!(TMUX_QUOTA_SESSION, "quota");
        assert_eq!(TMUX_AGY_WINDOW, "agy");
        assert_eq!(TMUX_PANE_ACCOUNT_OPTION, "@codinghub_account");
        assert_eq!(QUOTA_ROSTER_FILE, "tmux-quota-roster.json");
        assert_eq!(quota_window_target(), "quota:agy");
        assert_eq!(quota_window_height(1), 40);
        assert_eq!(quota_window_height(2), 81);
        assert_eq!(quota_window_height(3), 122);
        assert_eq!(session_name_for_profile("AbC-123_xyz!@9"), "agy-quota-abc123xy");

        let _lock = socket_env_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let r1 = set_env_var_os(TMUX_SOCKET_ENV, None);
        let r2 = set_env_var_os(LEGACY_TMUX_SOCKET_ENV, None);
        assert_eq!(tmux_socket(), "codinghub", "双变量均未设置时默认 codinghub");
        {
            let _r3 = set_env_var_os(LEGACY_TMUX_SOCKET_ENV, Some("legacy-isolation-base"));
            assert_eq!(tmux_socket(), "legacy-isolation-base", "仅旧变量时回退旧名（单测隔离兼容）");
            {
                let _r4 = set_env_var_os(TMUX_SOCKET_ENV, Some("new-isolation-base"));
                assert_eq!(tmux_socket(), "new-isolation-base", "新变量必须优先于旧变量");
                let _r5 = set_env_var_os(TMUX_SOCKET_ENV, Some("   "));
                assert_eq!(tmux_socket(), "legacy-isolation-base", "空白新变量视为未设置，回退旧变量");
            }
        }
        assert_eq!(tmux_socket(), "codinghub", "守卫 Drop 后恢复默认");
        drop(r1);
        drop(r2);
    }

    /// 062 S1：引导屏判定正反例——`Welcome to Antigravity` /
    /// `Choose your color scheme` / `Select a color scheme`（含 ANSI 前缀与
    /// 大小写变体）命中；/usage 面板（READY 标志 `Weekly Limit` 等）优先判
    /// 否，主界面就绪行与无关文本不误报。
    #[test]
    fn screen_needs_onboarding_confirm_matches_welcome_and_ignores_ready_or_usage() {
        assert!(screen_needs_onboarding_confirm(
            "Welcome to Antigravity CLI!\nChoose your color scheme\n"
        ));
        assert!(screen_needs_onboarding_confirm("  CHOOSE YOUR COLOR SCHEME\n"));
        assert!(screen_needs_onboarding_confirm("select a color scheme: [dark/light]\n"));
        // ANSI 转义与控制字符剥离后仍命中。
        assert!(screen_needs_onboarding_confirm("\u{1b}[2J\u{1b}[HWelcome to Antigravity\r\n"));
        // /usage 面板已打开：READY 标志优先 → false。
        assert!(!screen_needs_onboarding_confirm(ACC1_SCREEN));
        assert!(!screen_needs_onboarding_confirm(
            "Models & Quota\n  Account: user@example.com\n"
        ));
        // 主界面就绪行（`>`）与无关文本不含引导关键词 → false。
        assert!(!screen_needs_onboarding_confirm(">\n"));
        assert!(!screen_needs_onboarding_confirm(""));
        assert!(!screen_needs_onboarding_confirm("plain unrelated pane text\n"));
    }

    /// 062 S1：可注入异步等待器 3 场景确定性测试——① 引导屏经回车（冷却间
    /// 隔与 max_enters 约束）跳过后就绪 → true；② 首帧即就绪 → 立即 true、
    /// 零回车；③ 引导屏永不就绪 → 回车打满 max_enters 后超时 → false。
    #[tokio::test]
    async fn ensure_onboarding_dismissed_and_ready_covers_onboarding_ready_and_stuck() {
        use std::cell::RefCell;
        let onboarding = "Welcome to Antigravity CLI!\nChoose your color scheme\n".to_string();
        let ready_frame = ACC1_SCREEN.to_string();

        // ①：前两帧引导屏（各补一次 Enter），第三帧就绪 → true，共 2 次
        // Enter；帧队列耗尽后兜底重复末帧（就绪帧），不会 panic。
        let frames = RefCell::new(vec![onboarding.clone(), onboarding.clone()]);
        let enters = RefCell::new(0usize);
        let dismissed = ensure_onboarding_dismissed_and_ready(
            || {
                let frame = {
                    let mut q = frames.borrow_mut();
                    if q.is_empty() {
                        ready_frame.clone()
                    } else {
                        q.remove(0)
                    }
                };
                async move { frame }
            },
            || {
                *enters.borrow_mut() += 1;
                async {}
            },
            Duration::from_millis(5),
            Duration::from_secs(1),
            Duration::from_millis(1),
            3,
        )
        .await;
        assert!(dismissed, "引导屏回车跳过后必须就绪");
        assert_eq!(*enters.borrow(), 2, "两帧引导屏各补一次 Enter");

        // ②：首帧即就绪 → 立即 true、零回车。
        let enters_ready = RefCell::new(0usize);
        let ready_now = ensure_onboarding_dismissed_and_ready(
            || {
                let frame = ready_frame.clone();
                async move { frame }
            },
            || {
                *enters_ready.borrow_mut() += 1;
                async {}
            },
            Duration::from_millis(5),
            Duration::from_secs(1),
            Duration::from_millis(1),
            3,
        )
        .await;
        assert!(ready_now, "首帧即就绪必须立即返回 true");
        assert_eq!(*enters_ready.borrow(), 0, "就绪屏不得发送 Enter");

        // ③：引导屏永不就绪 → 回车打满 max_enters=2 后继续轮询至超时 →
        // false，Enter 次数被封顶。
        let enters_stuck = RefCell::new(0usize);
        let stuck = ensure_onboarding_dismissed_and_ready(
            || {
                let frame = onboarding.clone();
                async move { frame }
            },
            || {
                *enters_stuck.borrow_mut() += 1;
                async {}
            },
            Duration::from_millis(5),
            Duration::from_millis(80),
            Duration::from_millis(1),
            2,
        )
        .await;
        assert!(!stuck, "永不就绪必须超时返回 false");
        assert_eq!(*enters_stuck.borrow(), 2, "Enter 次数被 max_enters 封顶");
    }

    // ---- 064 S1 AT2：热更新名单（tmux-quota-roster.json）与防删卡竞态 ----

    /// 名单单测用最小 AppState（tempdir 隔离，零真实 tmux / 零网络；data_dir
    /// 同步建好，生产由启动时 ensure_dirs 保证）。
    fn roster_test_state(tmp: &tempfile::TempDir) -> AppState {
        let home = tmp.path().join("home");
        let crypto =
            crate::crypto::CryptoService::load_or_create(&tmp.path().join("crypto")).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("panel.db")).unwrap();
        let state = AppState {
            config: crate::config::AppConfig::resolve(
                Some(tmp.path().join("data")),
                Some(home.clone()),
                "127.0.0.1".to_string(),
                0,
                None,
                Vec::new(),
            )
            .unwrap(),
            herdr: crate::herdr::HerdrClient::new(home),
            oauth: crate::oauth::OAuthManager::new(db.clone(), crypto.clone()),
            db,
            crypto,
        };
        std::fs::create_dir_all(&state.config.data_dir).unwrap();
        state
    }

    /// 在账号目录内写一份合成已登录凭据（纯本地合成 JSON，非真实凭据），
    /// 使 `inspect_account_home` 判定已登录。
    fn write_logged_in_account_home(account: &Path) {
        let app = account.join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("antigravity-oauth-token"),
            r#"{"token":{"access_token":"ya29.test","refresh_token":"1//test"}}"#,
        )
        .unwrap();
    }

    /// 插入一张已登录 Antigravity 合成卡（AGY_ACCOUNT_HOME 指向合成账号目录）。
    fn insert_logged_in_agy_card(state: &AppState, id: &str, name: &str, account: &Path) {
        write_logged_in_account_home(account);
        let mut extra_env = HashMap::new();
        extra_env.insert(
            "AGY_ACCOUNT_HOME".to_string(),
            account.display().to_string(),
        );
        let payload = SecretPayload {
            api_key: None,
            base_url: None,
            model: None,
            extra_env,
            files: HashMap::new(),
            provider_options: HashMap::new(),
        };
        let now = "2026-11-29T00:00:00+00:00".to_string();
        state
            .db
            .insert_profile(&ProfileRow {
                summary: crate::models::ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Antigravity,
                    name: name.to_string(),
                    auth_kind: crate::models::AuthKind::OAuth,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: vec![],
                    notes: None,
                    is_active_default: false,
                    created_at: now.clone(),
                    updated_at: now,
                    last_checked_at: None,
                    last_check_status: None,
                    last_check_message: None,
                    quota: None,
                    runtime_settings: None,
                    cached_models: None,
                    pi_provider_id: None,
                    pi_live_enabled: None,
                },
                encrypted_payload: state
                    .crypto
                    .encrypt_json(&payload)
                    .unwrap()
                    .into_bytes(),
            })
            .unwrap();
    }

    /// 名单单测 ①：热改 `enabled: false` 经 `sync_quota_roster_with_db` 保持
    /// `false` 不被覆写 + 文件 `0600` + 零邮箱/零凭据字段。
    #[tokio::test]
    async fn sync_quota_roster_preserves_hot_disabled_flag_and_file_is_0600_without_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let state = roster_test_state(&tmp);
        let account = tmp.path().join("acc-sync");
        insert_logged_in_agy_card(&state, "sync-card-1", "同步卡", &account);
        // 预置名单：该卡 enabled=false（模拟用户热改暂停保活）。
        let seeded = QuotaRosterFile {
            version: 1,
            updated_at: "2026-11-29T00:00:00+00:00".to_string(),
            accounts: vec![QuotaRosterEntry {
                agent: "antigravity".to_string(),
                profile_id: "sync-card-1".to_string(),
                id8: profile_id8("sync-card-1"),
                account_home: account.display().to_string(),
                is_host_default: false,
                enabled: false,
            }],
        };
        save_quota_roster(&state.config.data_dir, &seeded).unwrap();

        let synced = sync_quota_roster_with_db(&state).await;
        assert_eq!(synced.accounts.len(), 1, "已登录卡保留在名单: {:?}", synced.accounts);
        assert_eq!(synced.accounts[0].profile_id, "sync-card-1");
        assert!(!synced.accounts[0].enabled, "热改 enabled=false 绝不被覆写");
        assert_eq!(synced.accounts[0].agent, "antigravity");
        assert_eq!(synced.accounts[0].id8, profile_id8("sync-card-1"));

        // 落盘一致。
        let on_disk = load_quota_roster(&state.config.data_dir);
        assert_eq!(on_disk.accounts, synced.accounts);
        assert!(!on_disk.accounts[0].enabled);

        // 文件 0600。
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(quota_roster_path(&state.config.data_dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "名单文件必须 0600，实际 {:o}", mode);
        }

        // 零邮箱 / 零凭据字段。
        let raw = std::fs::read_to_string(quota_roster_path(&state.config.data_dir)).unwrap();
        assert!(!raw.contains('@'), "名单文件不得包含邮箱: {raw}");
        for banned in ["refresh_token", "access_token", "apiKey", "email", "token"] {
            assert!(!raw.contains(banned), "名单文件含敏感字段 {banned}: {raw}");
        }
    }

    /// 名单单测 ②：`begin_profile_deletion` 立刻从文件摘除并阻止并发同步
    /// 重加；Drop 后释放守卫（后续 sync 可恢复收录）。
    #[tokio::test]
    async fn begin_profile_deletion_removes_from_roster_and_blocks_concurrent_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let state = roster_test_state(&tmp);
        let account = tmp.path().join("acc-del");
        insert_logged_in_agy_card(&state, "del-card-1", "删除卡", &account);

        // 先同步一次：新登录卡默认 enabled=true 入名单。
        let synced = sync_quota_roster_with_db(&state).await;
        assert_eq!(synced.accounts.len(), 1);
        assert!(synced.accounts[0].enabled);

        // begin：立刻从文件摘除 + 登记内存守卫。
        let guard = begin_profile_deletion(&state.config.data_dir, "del-card-1").await;
        let after_begin = load_quota_roster(&state.config.data_dir);
        assert!(
            after_begin.accounts.iter().all(|e| e.profile_id != "del-card-1"),
            "begin 后名单必须已摘除该账号: {:?}",
            after_begin.accounts
        );
        assert!(is_profile_deleting("del-card-1"), "内存守卫已登记");

        // 守卫持有期间并发 sync 不得重新加回（盘上也不落）。
        let during = sync_quota_roster_with_db(&state).await;
        assert!(
            during.accounts.iter().all(|e| e.profile_id != "del-card-1"),
            "删除进行中 sync 不得重加: {:?}",
            during.accounts
        );
        let on_disk = load_quota_roster(&state.config.data_dir);
        assert!(on_disk.accounts.iter().all(|e| e.profile_id != "del-card-1"));

        // Drop 守卫 → 内存守卫释放；卡仍在 DB 且已登录 → sync 恢复收录。
        drop(guard);
        assert!(!is_profile_deleting("del-card-1"), "Guard Drop 后守卫释放");
        let after_drop = sync_quota_roster_with_db(&state).await;
        assert!(
            after_drop.accounts.iter().any(|e| e.profile_id == "del-card-1"),
            "Guard 释放后 sync 恢复收录: {:?}",
            after_drop.accounts
        );
    }

    /// 名单单测 ③：DB 已删卡自动清理出名单（盘上同步摘除）。
    #[tokio::test]
    async fn sync_quota_roster_drops_cards_deleted_from_db() {
        let tmp = tempfile::tempdir().unwrap();
        let state = roster_test_state(&tmp);
        let account = tmp.path().join("acc-gone");
        insert_logged_in_agy_card(&state, "gone-card-1", "将删卡", &account);
        let synced = sync_quota_roster_with_db(&state).await;
        assert_eq!(synced.accounts.len(), 1);

        state.db.delete_profile("gone-card-1").unwrap();
        let after = sync_quota_roster_with_db(&state).await;
        assert!(after.accounts.is_empty(), "DB 已删卡必须被自动清理: {:?}", after.accounts);
        assert!(load_quota_roster(&state.config.data_dir)
            .accounts
            .is_empty());
    }

    // ---- 064 S1 AT2：真隔离 tmux 行为实证（本机装有 tmux 时执行）------

    /// 独立测试 socket 守卫：Drop 时同步 kill-server，保证 finally 清理
    ///（含 panic 展开路径），绝不残留测试 tmux server。
    struct TestTmuxServer<'a>(&'a str);

    impl Drop for TestTmuxServer<'_> {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .arg("-L")
                .arg(self.0)
                .arg("kill-server")
                .output();
        }
    }

    /// 干净 start-server + 双账号同窗 200×40 双 pane + 杀 1 号 pane 后 2 号
    /// pane 存活且 `/proc/<server-pid>/cmdline` 零账号路径。全程使用随机
    /// 独立 `AGENT_PANEL_TMUX_SOCKET=ch-test-<uuid>`，绝不触碰宿主机真实
    /// `codinghub` / `codinghub-quota-*` socket；pane 命令用 `sleep` 假 TUI
    ///（绝不真实拉起 agy / 零真实账号路径）。
    #[tokio::test]
    async fn isolated_tmux_clean_server_two_panes_200x40_and_precise_kill() {
        if !is_tmux_installed() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let acc_a = tmp.path().join("acc-home-aaaa1111");
        let acc_b = tmp.path().join("acc-home-bbbb2222");
        std::fs::create_dir_all(&acc_a).unwrap();
        std::fs::create_dir_all(&acc_b).unwrap();
        let socket = format!("ch-test-{}", uuid::Uuid::new_v4());
        let _server_guard = TestTmuxServer(&socket);
        let _env_lock = socket_env_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let _env = set_env_var_os(TMUX_SOCKET_ENV, Some(&socket));

        // 干净 start-server：argv 直传、零账号路径。
        ensure_clean_tmux_server(&socket).await.unwrap();

        // quota:agy 两个带 @codinghub_account 标签的 pane。
        let p1 = run_tmux_on(
            &socket,
            &[
                "new-session", "-d", "-P", "-F", "#{pane_id}",
                "-s", TMUX_QUOTA_SESSION, "-n", TMUX_AGY_WINDOW,
                "-c", acc_a.to_str().unwrap(),
                "-x", "200", "-y", "40", "--", "sleep", "300",
            ],
        )
        .await
        .unwrap();
        assert!(p1.success, "new-session 失败: {}", p1.stderr);
        let pane1 = p1.stdout.trim().to_string();
        let p2 = run_tmux_on(
            &socket,
            &[
                "split-window", "-v", "-d", "-P", "-F", "#{pane_id}",
                "-t", "quota:agy", "-c", acc_b.to_str().unwrap(),
                "--", "sleep", "300",
            ],
        )
        .await
        .unwrap();
        assert!(p2.success, "split-window 失败: {}", p2.stderr);
        let pane2 = p2.stdout.trim().to_string();
        assert_ne!(pane1, pane2);
        for (pane, id8) in [(&pane1, "aaaa1111"), (&pane2, "bbbb2222")] {
            let tag = run_tmux_on(
                &socket,
                &["set-option", "-p", "-t", pane, TMUX_PANE_ACCOUNT_OPTION, id8],
            )
            .await
            .unwrap();
            assert!(tag.success, "打标签失败: {}", tag.stderr);
        }
        resize_and_layout_quota_window(&socket).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 双 pane 盘点：标签逐一命中。
        let panes = list_quota_window_panes(&socket).await;
        assert_eq!(panes.len(), 2, "panes: {panes:?}");
        let info_of = |id8: &str, pane_id: &str| {
            panes
                .iter()
                .find(|p| p.account_id8 == id8 && p.pane_id == pane_id)
                .unwrap_or_else(|| panic!("missing pane {id8}/{pane_id}: {panes:?}"))
        };
        let p1_info = info_of("aaaa1111", &pane1);
        let p2_info = info_of("bbbb2222", &pane2);

        // 两 pane 均 200×40。
        for info in [p1_info, p2_info] {
            let size = run_tmux_on(
                &socket,
                &["display-message", "-p", "-t", &info.pane_id, "#{pane_width}x#{pane_height}"],
            )
            .await
            .unwrap();
            assert_eq!(size.stdout.trim(), "200x40", "pane {} 尺寸必须 200x40", info.pane_id);
        }

        // server /proc/<pid>/cmdline 零账号路径（干净 start-server 核心保证）。
        let server_pid = run_tmux_on(
            &socket,
            &["display-message", "-p", "-t", "quota:agy", "#{pid}"],
        )
        .await
        .unwrap();
        let server_pid: u32 = server_pid.stdout.trim().parse().unwrap();
        let cmdline =
            std::fs::read_to_string(format!("/proc/{server_pid}/cmdline")).unwrap();
        assert!(!cmdline.contains("acc-home"), "tmux server cmdline 不得含账号路径: {cmdline:?}");
        assert!(!cmdline.contains(acc_a.display().to_string().as_str()));
        assert!(!cmdline.contains(acc_b.display().to_string().as_str()));

        // 按 pane 精确 kill 第 1 个 → 第 2 个仍存活且布局恢复 200×40。
        let killed = run_tmux_on(&socket, &["kill-pane", "-t", &pane1]).await.unwrap();
        assert!(killed.success, "kill-pane 失败: {}", killed.stderr);
        resize_and_layout_quota_window(&socket).await.unwrap();
        let after = list_quota_window_panes(&socket).await;
        assert_eq!(after.len(), 1, "kill 后应只剩 pane2: {after:?}");
        assert_eq!(after[0].pane_id, pane2);
        assert_eq!(after[0].account_id8, "bbbb2222");
        let size2 = run_tmux_on(
            &socket,
            &["display-message", "-p", "-t", &pane2, "#{pane_width}x#{pane_height}"],
        )
        .await
        .unwrap();
        assert_eq!(size2.stdout.trim(), "200x40", "pane2 仍恒 200x40");
        let dead = run_tmux_on(
            &socket,
            &["display-message", "-p", "-t", &pane2, "#{pane_dead}"],
        )
        .await
        .unwrap();
        assert_eq!(dead.stdout.trim(), "0", "pane2 必须仍存活");
        // _server_guard Drop → kill-server 清理干净。
    }

    // ---- I-101（C050）：/usage 真值重绘判定与过期旧缓存自动补刷 ------

    /// 由 ACC1_SCREEN 派生的「过期旧缓存」帧：全部窗口 100% → 0%（I-101
    /// 实况：5h=0%、其余维持旧值）。
    fn stale_cache_screen() -> String {
        ACC1_SCREEN.replace("100.00%", "0.00%")
    }

    /// 可注入帧序列的 fresh 稳定等待器封装：`initial` 为首帧，`frames` 为
    /// 后续帧（耗尽后重复末帧）；返回结果与总耗时。
    async fn stabilize_fresh_with_frames(
        initial: String,
        frames: Vec<String>,
        step: Duration,
        min_wait: Duration,
        max_wait: Duration,
    ) -> (StabilizedUsageScreen, Duration) {
        let mut idx = 0usize;
        let started = Instant::now();
        let result = stabilize_usage_screen_fresh(
            initial,
            || {
                let frame = frames
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| frames[frames.len() - 1].clone());
                idx += 1;
                async move { frame }
            },
            step,
            min_wait,
            max_wait,
        )
        .await;
        (result, started.elapsed())
    }

    /// I-101 用例 ①：前 ≈1.2s 旧缓存静止（600ms 处旧逻辑已早退）→ 第 ≈1.5s
    /// 刷新出新真值 → 必捕获新值而非 600ms 误返；观测到重绘后稳 2 帧即
    /// 提前返回（不等满 min_wait=2.5s）。
    #[tokio::test]
    async fn stabilize_fresh_captures_late_repaint_new_value_instead_of_600ms_early_return() {
        let stale = stale_cache_screen();
        let truth = ACC1_SCREEN.to_string();
        assert_ne!(
            usage_screen_fingerprint(&stale),
            usage_screen_fingerprint(&truth),
            "夹具前提：旧缓存与新真值指纹不同"
        );
        let frames = vec![
            stale.clone(),
            stale.clone(),
            stale.clone(),
            stale.clone(),
            truth.clone(),
            truth.clone(),
            truth.clone(),
        ];
        let (result, elapsed) = stabilize_fresh_with_frames(
            stale,
            frames,
            Duration::from_millis(300),
            Duration::from_millis(2_500),
            Duration::from_millis(4_500),
        )
        .await;
        assert!(result.observed_refresh, "1.5s 处刷新必须被观测为真值重绘");
        assert_eq!(result.screen, truth, "必须捕获 1.5s 刷新出的新真值帧");
        assert!(
            elapsed >= Duration::from_millis(1_500),
            "不得在 600ms 静止即早退（实际 {elapsed:?}）"
        );
        assert!(
            elapsed < Duration::from_millis(2_500),
            "观测到重绘应提前返回，不傻等 min_wait（实际 {elapsed:?}）"
        );
    }

    /// I-101 用例 ②：观测到变化即提前返回，绝不傻等 min_wait。
    #[tokio::test]
    async fn stabilize_fresh_returns_early_once_refresh_observed_without_waiting_min_wait() {
        let stale = stale_cache_screen();
        let truth = ACC1_SCREEN.to_string();
        let frames = vec![truth.clone(), truth.clone(), truth.clone(), truth.clone()];
        let (result, elapsed) = stabilize_fresh_with_frames(
            stale,
            frames,
            Duration::from_millis(300),
            Duration::from_millis(2_500),
            Duration::from_millis(4_500),
        )
        .await;
        assert!(result.observed_refresh);
        assert_eq!(result.screen, truth);
        assert!(
            elapsed < Duration::from_millis(2_500),
            "观测到变化即提前返回（实际 {elapsed:?}）"
        );
    }

    /// I-101 用例 ② 补充：全程静止旧缓存（无重绘）→ 必须至少观察满 min_wait
    /// 才稳定返回，且 observed_refresh=false（会触发上层旧缓存补刷判定）。
    #[tokio::test]
    async fn stabilize_fresh_waits_min_wait_before_returning_static_stale_screen() {
        let stale = stale_cache_screen();
        let frames = vec![stale.clone(); 20];
        let (result, elapsed) = stabilize_fresh_with_frames(
            stale.clone(),
            frames,
            Duration::from_millis(300),
            Duration::from_millis(2_500),
            Duration::from_millis(4_500),
        )
        .await;
        assert!(!result.observed_refresh);
        assert_eq!(result.screen, stale);
        assert!(
            elapsed >= Duration::from_millis(2_500),
            "未观测到重绘必须至少观察满 min_wait（实际 {elapsed:?}）"
        );
        assert!(
            elapsed < Duration::from_millis(4_500),
            "min_wait 后稳定即返回（实际 {elapsed:?}）"
        );
    }

    /// I-101 用例 ③：`screen_looks_like_stale_usage_cache` 精准判定 ——
    /// 5h=0% 旧缓存 → true；正常满血真值（全 100% + Quota available）与正常
    /// 带倒计时部分消耗真值 → false；weekly 有而 5h 缺失 → true；全部窗口缺
    /// 详情 → true；无窗口无关屏 → false。
    #[test]
    fn screen_looks_like_stale_usage_cache_precisely_flags_stale_and_truth() {
        // ① 5h=0% 旧缓存 → true。
        assert!(screen_looks_like_stale_usage_cache(&stale_cache_screen()));
        // 正常满血真值（全 100% + Quota available）→ false。
        assert!(!screen_looks_like_stale_usage_cache(ACC1_SCREEN));
        // 正常带倒计时部分消耗真值（5h≠0、双窗齐全）→ false。
        let partial_truth = "└ Models & Quota\n  Account: acc@example.com\nGEMINI MODELS\n  Models within this group: Gemini 4 Neon\n  Weekly Limit Remaining\n    [███████████████████░░░░░░░░░░░░░░░░░] 62.16%\n    Refreshes in 6d 10h 29m\n  Five Hour Limit Remaining\n    [███████████████░░░░░░░░░░░░░░░░░░░░] 46.52%\n    Refreshes in 1h 29m\n";
        assert!(!screen_looks_like_stale_usage_cache(partial_truth));
        // ② 存在 7d 窗口但缺失 5h 窗口 → true。
        let weekly_only = "└ Models & Quota\nGEMINI MODELS\n  Weekly Limit Remaining\n    [███████████████░░░░░░░░░░░░░░░░░░░░] 62.16%\n    Refreshes in 6d 10h 29m\n";
        assert!(screen_looks_like_stale_usage_cache(weekly_only));
        // ③ 全部窗口缺详情（半渲染可疑帧，5h≠0%）→ true。
        let no_detail = "└ Models & Quota\nGEMINI MODELS\n  Five Hour Limit Remaining\n    [███████████░░░░░░░░░░░░░░░░░░░░░░░░] 46.52%\n";
        assert!(screen_looks_like_stale_usage_cache(no_detail));
        // 无窗口无关屏 → false（外层面板标志已把关）。
        assert!(!screen_looks_like_stale_usage_cache("random pane text\n"));
    }

    /// I-101（C050 修正）补刷稳定窗口纯函数确定性验证 ——
    /// ① 面板立即出现（等待 0ms）→ `(1200ms, 2500ms)`（完整最小观察 + 完整
    ///    预算封顶）；
    /// ② 面板等待 1.5s → `(0ms, 1000ms)`（1.2s 最小观察已被面板等待覆盖，
    ///    饱和为 0；max 按剩余预算饱和为 1000ms）；
    /// ③ 中间态（等待 500ms）→ `(700ms, 2000ms)`（恒 min ≤ max，总等待
    ///    封顶 2.5s 不变）；
    /// ④ 等待超预算 → `(0ms, 0ms)`（饱和兑底，绝不为负）。
    #[test]
    fn refill_stabilize_window_saturates_by_panel_wait_and_budget_cap() {
        // ① immediate panel：min=1200ms / max=2500ms。
        let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(0));
        assert_eq!(min_wait, Duration::from_millis(1_200));
        assert_eq!(max_wait, Duration::from_millis(2_500));
        // ② panel 等待 1.5s：min 饱和为 0 / max 按剩余饱和为 1000ms。
        let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(1_500));
        assert_eq!(min_wait, Duration::from_millis(0));
        assert_eq!(max_wait, Duration::from_millis(1_000));
        // ③ 中间态：min < max，且两者均自同一基准线性递减。
        let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(500));
        assert_eq!(min_wait, Duration::from_millis(700));
        assert_eq!(max_wait, Duration::from_millis(2_000));
        assert!(min_wait <= max_wait, "恒有 min_wait ≤ max_wait");
        // ④ 等待超预算：双饱和兑底，绝不为负、绝不适反总预算封顶。
        let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(2_500));
        assert_eq!((min_wait, max_wait), (Duration::from_millis(0), Duration::from_millis(0)));
        let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(9_999));
        assert_eq!((min_wait, max_wait), (Duration::from_millis(0), Duration::from_millis(0)));
        // 全域不变式：min_wait ≤ max_wait ≤ USAGE_REFILL_BUDGET_MS。
        for ms in [0u64, 100, 700, 1_199, 1_200, 1_201, 2_000, 2_499, 2_500, 3_000] {
            let (min_wait, max_wait) = refill_stabilize_window(Duration::from_millis(ms));
            assert!(min_wait <= max_wait, "ms={ms}: min {min_wait:?} > max {max_wait:?}");
            assert!(max_wait <= Duration::from_millis(USAGE_REFILL_BUDGET_MS));
        }
    }
}
