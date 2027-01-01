//! D1（T307）— Antigravity 额度改走官方 `agy usage --json` 接口。
//!
//! 本模块只调用未修改的原版 agy CLI（R23 ④）：不建对话、零回合零 token，
//! 不触碰 OAuth 刷新链路。查询前置检查保持离线确定性；真正的额度读取由
//! 子进程 `agy usage --json` 完成，按官方输出结构解析为 [`QuotaSnapshot`]。
//!
//! 旧版隐藏 tmux 监控模块（隐藏 tmux 监控会话 + `/usage` 抓屏 + 热更新名单
//! 看门狗）已随 D1 整体移除。面板启动后仅保留一次性后台清理：删除旧版
//! `tmux-quota-roster.json`，并对 `quota` 会话中带 `@codinghub_account` 标签
//! 的旧监控 pane 逐个 `kill-pane`；绝不对任何 tmux server 执行 server/session
//! 级终止。

use crate::api::AppState;
use crate::db::ProfileRow;
use crate::models::{QuotaSnapshot, QuotaWindow, SecretPayload};
use crate::providers::antigravity::{build_account_env, inspect_account_home, resolve_account_home};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{watch, Semaphore};

/// 官方额度接口所需的最低 agy 版本。
pub const MIN_AGY_VERSION: (u32, u32, u32) = (1, 5, 22);
/// 版本门槛的展示文案（错误快照与文档共用）。
pub const MIN_AGY_VERSION_TEXT: &str = "1.5.22";
/// 旧版隐藏监控使用的默认 tmux socket（仅一次性清理使用）。
#[cfg_attr(test, allow(dead_code))]
pub const DEFAULT_TMUX_SOCKET: &str = "codinghub";
/// 一次性清理的 socket 覆盖环境变量（与 085 脚本同名，测试用）。
#[cfg_attr(test, allow(dead_code))]
const TMUX_SOCKET_ENV: &str = "CODINGHUB_SUBCLI_TMUX_SOCKET";
/// 旧版热更新名单文件名（仅一次性清理删除，存在才删）。
pub const LEGACY_QUOTA_ROSTER_FILE: &str = "tmux-quota-roster.json";
/// 旧版监控 pane 的账号标签（仅一次性清理识别使用）。
const TMUX_PANE_ACCOUNT_OPTION: &str = "#{@codinghub_account}";
/// 正式查询超时。
const USAGE_TIMEOUT: Duration = Duration::from_secs(30);
/// 版本探测超时（失败/超时均不阻断正式查询）。
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// stdout 上限 1 MiB（超出部分读取后丢弃）。
const STDOUT_LIMIT: usize = 1024 * 1024;
/// stderr 仅用于诊断，同样有上限，避免异常输出撑爆内存。
const STDERR_LIMIT: usize = 64 * 1024;
/// 错误快照附带的 agy 输出前缀长度。
const ERROR_SNIPPET_CHARS: usize = 300;
/// 单条 tmux 命令超时；外层一次性清理总预算 5 s，任一命令超时后立即结束该
/// 子进程（`kill_on_drop`），避免超时后仍继续清理。
const TMUX_COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// 批量刷新时全局最多同时运行的 agy 进程数。
const MAX_CONCURRENT_AGY: usize = 3;

/// 单次查询的可注入参数（测试用；生产恒用 [`QueryOptions::default`]）。
#[derive(Debug, Clone)]
struct QueryOptions {
    agy_binary: Option<PathBuf>,
    timeout: Duration,
    version_timeout: Duration,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            agy_binary: None,
            timeout: USAGE_TIMEOUT,
            version_timeout: VERSION_TIMEOUT,
        }
    }
}

/// 同卡并发合并槽：一次查询由独立后台任务执行，所有等待者共享结果。
struct InFlightQuery {
    tx: watch::Sender<Option<std::result::Result<QuotaSnapshot, String>>>,
}

/// 发布守卫：查询任务无论正常完成、等待者提前销毁还是任务异常展开，都必须
/// 发布结果/明确错误并移除静态槽，避免后续同卡刷新永久挂住。
struct InFlightPublisher {
    profile_id: String,
    slot: Arc<InFlightQuery>,
    published: bool,
}

impl InFlightPublisher {
    fn publish(mut self, stored: std::result::Result<QuotaSnapshot, String>) {
        let _ = self.slot.tx.send_replace(Some(stored));
        self.published = true;
    }
}

impl Drop for InFlightPublisher {
    fn drop(&mut self) {
        if !self.published {
            let _ = self.slot.tx.send_replace(Some(Err(
                "Antigravity 额度查询任务异常终止，请重试".to_string(),
            )));
        }
        let mut map = in_flight_queries()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.profile_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.slot))
        {
            map.remove(&self.profile_id);
        }
    }
}

fn in_flight_queries() -> &'static StdMutex<HashMap<String, Arc<InFlightQuery>>> {
    static MAP: OnceLock<StdMutex<HashMap<String, Arc<InFlightQuery>>>> = OnceLock::new();
    MAP.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn usage_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(MAX_CONCURRENT_AGY))
}

/// 官方接口查询单张 Antigravity 卡的额度。
///
/// 同一张卡已在查询时，后到请求等待并复用那次结果，不再启动第二个 agy
/// 进程；全局最多 [`MAX_CONCURRENT_AGY`] 个 agy 进程并行。
pub async fn query_profile_quota_via_cli(
    state: &AppState,
    row: &ProfileRow,
) -> Result<QuotaSnapshot> {
    query_profile_quota_with_options(state, row, QueryOptions::default()).await
}

async fn query_profile_quota_with_options(
    state: &AppState,
    row: &ProfileRow,
    options: QueryOptions,
) -> Result<QuotaSnapshot> {
    let profile_id = row.summary.id.clone();
    let (slot, is_leader) = {
        let mut map = in_flight_queries()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match map.get(&profile_id) {
            Some(existing) => (existing.clone(), false),
            None => {
                let (tx, _rx) = watch::channel(None);
                let slot = Arc::new(InFlightQuery { tx });
                map.insert(profile_id.clone(), slot.clone());
                (slot, true)
            }
        }
    };

    if is_leader {
        // 查询本体脱离首个调用 future 独立运行：HTTP 请求被取消/连接断开时，
        // 后台任务仍会完成并发布结果；等待者或下一次刷新都可正常取用/重试。
        let task_state = state.clone();
        let task_row = row.clone();
        let task_options = options.clone();
        let task_slot = slot.clone();
        let task_profile_id = profile_id.clone();
        tokio::spawn(async move {
            let publisher = InFlightPublisher {
                profile_id: task_profile_id,
                slot: task_slot,
                published: false,
            };
            // C1328 H3 去重：失败日志统一由 api::usage::process_one_target 输出
            // （含 consecutive_failures），此处不再重复打一行。
            let result = query_profile_quota_once(&task_state, &task_row, &task_options).await;
            let stored = result
                .as_ref()
                .map(QuotaSnapshot::clone)
                .map_err(|e| e.to_string());
            publisher.publish(stored);
        });
    }

    wait_for_in_flight(slot).await
}

async fn wait_for_in_flight(slot: Arc<InFlightQuery>) -> Result<QuotaSnapshot> {
    let mut rx = slot.tx.subscribe();
    loop {
        if let Some(stored) = rx.borrow().clone() {
            return stored_result(stored);
        }
        if rx.changed().await.is_err() {
            anyhow::bail!("Antigravity 额度查询等待共享结果失败");
        }
    }
}

fn stored_result(
    stored: std::result::Result<QuotaSnapshot, String>,
) -> Result<QuotaSnapshot> {
    stored.map_err(anyhow::Error::msg)
}

/// 前置检查 + 版本门槛 + 官方 CLI 查询 + JSON 解析。
async fn query_profile_quota_once(
    state: &AppState,
    row: &ProfileRow,
    options: &QueryOptions,
) -> Result<QuotaSnapshot> {
    let updated_at = Utc::now().to_rfc3339();

    // 确定性前置检查（全部离线，任何失败都不触碰 agy/OAuth）。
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
    let (target_home, is_host_default) =
        match resolve_account_home(&payload, &state.config.user_home) {
            Ok(v) => v,
            Err(e) => {
                return Ok(agy_error_snapshot(
                    format!("Antigravity 额度监控不可用：{e}"),
                    None,
                    &updated_at,
                ))
            }
        };
    if !is_agy_installed(options.agy_binary.as_deref()) {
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

    // 全局并发闸：版本探测与正式查询都算 agy 子进程。
    let _permit = usage_semaphore()
        .acquire()
        .await
        .map_err(|_| anyhow::anyhow!("Antigravity 额度查询并发闸已关闭"))?;

    let agy_bin = resolve_agy_binary(options.agy_binary.as_deref());
    let account_env = build_account_env(&target_home, is_host_default);
    let cwd = &state.config.user_home;

    if let Some((major, minor, patch)) = query_agy_version(
        &agy_bin,
        cwd,
        &account_env,
        options.version_timeout,
    )
    .await
    {
        let detected = (major, minor, patch);
        if detected < MIN_AGY_VERSION {
            return Ok(agy_error_snapshot(
                format!(
                    "agy 版本 {major}.{minor}.{patch} 低于 {MIN_AGY_VERSION_TEXT}，不支持官方额度查询，请升级 agy"
                ),
                email,
                &updated_at,
            ));
        }
    }

    let run = run_agy(
        &agy_bin,
        &["usage", "--json"],
        cwd,
        &account_env,
        options.timeout,
        STDOUT_LIMIT,
    )
    .await;
    let output = match run {
        AgyRun::Output {
            stdout,
            stderr,
            stdout_truncated,
        } => {
            if stdout_truncated {
                return Ok(agy_error_snapshot(
                    "Antigravity 官方额度输出超过 1 MiB 上限".to_string(),
                    email,
                    &updated_at,
                ));
            }
            (stdout, stderr)
        }
        AgyRun::Timeout => {
            return Ok(agy_error_snapshot(
                format!(
                    "Antigravity 额度查询超时（{} s）",
                    options.timeout.as_secs().max(1)
                ),
                email,
                &updated_at,
            ))
        }
        AgyRun::SpawnError(message) => {
            return Ok(agy_error_snapshot(
                format!(
                    "Antigravity 额度查询失败：无法运行 agy CLI（{}）",
                    sanitize_error_text(&message)
                ),
                email,
                &updated_at,
            ))
        }
    };

    let raw = match String::from_utf8(output.0) {
        Ok(text) => text,
        Err(_) => {
            return Ok(agy_error_snapshot(
                "Antigravity 官方额度输出不是合法 UTF-8".to_string(),
                email,
                &updated_at,
            ))
        }
    };
    let parsed = parse_official_usage(&raw, &updated_at, Utc::now());
    let mut snapshot = match parsed {
        Ok(snapshot) => snapshot,
        Err(reason) => {
            // 仅失败路径构造输出摘要；摘要先脱敏凭据/邮箱，解析原因本身为
            // 受控固定文案（不拼接 serde 错误或原始 status）。
            let stderr_text = String::from_utf8_lossy(&output.1);
            let snippet = output_snippet(&raw, &stderr_text);
            return Ok(agy_error_snapshot(
                format!("Antigravity 官方额度查询失败：{reason}｜agy 输出：{snippet}"),
                email,
                &updated_at,
            ));
        }
    };
    snapshot.account_email = email;
    // 官方 agy usage --json 不返回订阅等级字段，不再沿用早期抓屏遗留的旧 plan_tier 缓存，保持 None 防误显。
    Ok(snapshot)
}

fn decrypt_row_payload(state: &AppState, row: &ProfileRow) -> Result<SecretPayload> {
    let encoded = std::str::from_utf8(&row.encrypted_payload)
        .context("corrupted encrypted payload utf8")?;
    state
        .crypto
        .decrypt_json::<SecretPayload>(encoded)
        .context("failed to decrypt profile payload")
}

fn is_agy_installed(override_binary: Option<&Path>) -> bool {
    if override_binary.is_some() {
        return true;
    }
    which::which("agy").is_ok()
}

/// agy 路径解析沿用旧规则：`which agy` 全路径，失败回退裸名交 PATH。
fn resolve_agy_binary(override_binary: Option<&Path>) -> PathBuf {
    if let Some(path) = override_binary {
        return path.to_path_buf();
    }
    which::which("agy").unwrap_or_else(|_| PathBuf::from("agy"))
}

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

// ─── agy 子进程 ────────────────────────────────────────────────────────────

enum AgyRun {
    Output {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        stdout_truncated: bool,
    },
    Timeout,
    SpawnError(String),
}

fn agy_child_env(
    parent: impl IntoIterator<Item = (OsString, OsString)>,
    account: &HashMap<String, String>,
) -> HashMap<OsString, OsString> {
    let mut env: HashMap<_, _> = parent.into_iter().collect();
    env.remove(OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"));
    env.remove(OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE"));
    // I-188：宿主默认态（account 未带隔离文件 token 标记）不得继承 ssh 会话变量；
    // 隔离副号保持原样（I-189 无头回退依赖隔离变量齐全）。
    if !account.contains_key("AGY_CLI_FORCE_FILE_TOKEN_STORAGE") {
        for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            env.remove(OsStr::new(key));
        }
    }
    let bus_address = OsStr::new("DBUS_SESSION_BUS_ADDRESS");
    if env.get(bus_address).is_some_and(|value| value == "disabled:") {
        env.remove(bus_address);
    }
    env.extend(account.iter().map(|(key, value)| {
        (OsString::from(key.as_str()), OsString::from(value.as_str()))
    }));
    env
}

/// argv 直传运行 agy：移除父环境的账号隔离变量后叠加当前账号环境。
/// cwd = 用户家目录，stdin 空；超时杀子进程。
async fn run_agy(
    binary: &Path,
    args: &[&str],
    cwd: &Path,
    env: &HashMap<String, String>,
    timeout: Duration,
    stdout_limit: usize,
) -> AgyRun {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(agy_child_env(std::env::vars_os(), env))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return AgyRun::SpawnError(e.to_string()),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        return AgyRun::SpawnError("agy 子进程管道不可用".to_string());
    };

    let collect = async {
        let (stdout_bytes, stderr_bytes) = tokio::join!(
            read_capped(stdout, stdout_limit),
            read_capped(stderr, STDERR_LIMIT)
        );
        let (stdout_bytes, stdout_truncated) = stdout_bytes?;
        let (stderr_bytes, _stderr_truncated) = stderr_bytes?;
        let _status = child.wait().await?;
        Ok::<_, std::io::Error>((stdout_bytes, stderr_bytes, stdout_truncated))
    };

    match tokio::time::timeout(timeout, collect).await {
        Ok(Ok((stdout, stderr, stdout_truncated))) => AgyRun::Output {
            stdout,
            stderr,
            stdout_truncated,
        },
        Ok(Err(e)) => AgyRun::SpawnError(e.to_string()),
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            AgyRun::Timeout
        }
    }
}

/// 读取至多 `limit` 字节；超出后继续排空管道（避免子进程因管道满阻塞），
/// 但不再保留内容。
async fn read_capped<R>(mut reader: R, limit: usize) -> std::io::Result<(Vec<u8>, bool)>
where
    R: AsyncRead + Unpin,
{
    let mut out = Vec::with_capacity(limit.min(8192));
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let remaining = limit.saturating_sub(out.len());
        let take = remaining.min(n);
        out.extend_from_slice(&chunk[..take]);
        if take < n {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

/// `agy --version` 探测：解析失败/超时/命令失败均返回 None，不阻断正式查询。
async fn query_agy_version(
    binary: &Path,
    cwd: &Path,
    env: &HashMap<String, String>,
    timeout: Duration,
) -> Option<(u32, u32, u32)> {
    let run = run_agy(binary, &["--version"], cwd, env, timeout, 64 * 1024).await;
    let AgyRun::Output { stdout, stderr, .. } = run else {
        return None;
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&stdout),
        String::from_utf8_lossy(&stderr)
    );
    parse_version_triplet(&text)
}

fn parse_version_triplet(text: &str) -> Option<(u32, u32, u32)> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        let mut parts = trimmed.split('.').filter(|part| !part.is_empty());
        let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
            continue;
        };
        let Some(minor) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
            continue;
        };
        let Some(patch) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        return Some((major, minor, patch));
    }
    None
}

// ─── 官方 JSON 输出解析 ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct OfficialEnvelope {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    command: Option<OfficialCommand>,
}

#[derive(Debug, Deserialize)]
struct OfficialCommand {
    #[serde(default)]
    data: Option<OfficialCommandData>,
}

#[derive(Debug, Deserialize)]
struct OfficialCommandData {
    #[serde(default)]
    groups: Vec<OfficialGroup>,
}

#[derive(Debug, Deserialize)]
struct OfficialGroup {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    buckets: Vec<OfficialBucket>,
}

#[derive(Debug, Deserialize)]
struct OfficialBucket {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    window: Option<String>,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

/// 纯解析：官方 JSON → [`QuotaSnapshot`]；错误返回诊断原因（上层拼输出摘要）。
pub(crate) fn parse_official_usage(
    raw: &str,
    updated_at: &str,
    now_utc: DateTime<Utc>,
) -> std::result::Result<QuotaSnapshot, String> {
    let envelope: OfficialEnvelope =
        serde_json::from_str(raw).map_err(|_| "JSON 解析失败".to_string())?;
    let status = envelope.status.unwrap_or_default();
    if status != "SUCCESS" {
        return Err("agy 状态非 SUCCESS".to_string());
    }
    let groups = envelope
        .command
        .and_then(|command| command.data)
        .map(|data| data.groups)
        .unwrap_or_default();

    let mut windows: Vec<QuotaWindow> = Vec::new();
    for group in groups {
        let group_name = group.name.unwrap_or_default();
        let group_display = group_name.trim().to_uppercase();
        let group_slug_value = group_slug(&group_name);
        for bucket in group.buckets {
            let window = bucket
                .window
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let bucket_id = bucket
                .id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let suffix = window.clone().or_else(|| bucket_id.clone());
            let Some(suffix) = suffix else {
                continue;
            };
            let id = if group_slug_value.is_empty() {
                suffix.clone()
            } else {
                format!("{group_slug_value}-{suffix}")
            };
            let label = match window.as_deref() {
                Some("5h") => "5h Limit".to_string(),
                Some("weekly") => "Weekly Limit".to_string(),
                _ => bucket
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(&suffix)
                    .to_string(),
            };
            let remaining = (bucket.remaining_fraction.unwrap_or(0.0) * 100.0)
                .round()
                .clamp(0.0, 100.0) as i32;
            let raw_reset = bucket
                .reset_time
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let (reset_at, detail) = match raw_reset {
                Some(reset) if reset.starts_with("1970-01-01") => (None, None),
                Some(reset) => {
                    let detail = DateTime::parse_from_rfc3339(&reset)
                        .ok()
                        .map(|dt| format_refresh_detail(dt.with_timezone(&Utc), now_utc));
                    (Some(reset), detail)
                }
                None => (None, None),
            };
            windows.push(QuotaWindow {
                id,
                label,
                group: (!group_display.is_empty()).then_some(group_display.clone()),
                remaining_percent: remaining,
                reset_at,
                detail, balance_text: None,
            });
        }
    }

    if windows.is_empty() {
        return Err("输出未包含任何额度窗口".to_string());
    }
    Ok(QuotaSnapshot {
        supported: true,
        plan_tier: None,
        account_email: None,
        windows,
        is_forbidden: false,
        error: None,
        updated_at: updated_at.to_string(),
    })
}

/// 刷新倒计时展示：与旧抓屏链路同格式（`Xd Yh Zm`，中间零小时保留 `0h`）。
fn format_refresh_detail(reset_at: DateTime<Utc>, now_utc: DateTime<Utc>) -> String {
    let secs = (reset_at - now_utc).num_seconds().max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let mut segments: Vec<String> = Vec::new();
    if days > 0 {
        segments.push(format!("{days}d"));
    }
    if days > 0 && hours == 0 && mins > 0 {
        segments.push("0h".to_string());
    } else if hours > 0 {
        segments.push(format!("{hours}h"));
    }
    if mins > 0 {
        segments.push(format!("{mins}m"));
    }
    if segments.is_empty() {
        segments.push("0m".to_string());
    }
    format!("Refreshes in {}", segments.join(" "))
}

/// 分组 → 窗口 id 前缀：丢弃 "MODELS"/"MODEL"/"AND"/"&" 装饰词。
pub(crate) fn group_slug(group: &str) -> String {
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

/// 邮箱 token 判定：空白分隔 token 含 `@` 且两侧均非空。
pub(crate) fn contains_email_token(text: &str) -> bool {
    text.split_whitespace().any(|token| match token.split_once('@') {
        Some((local, domain)) => !local.is_empty() && !domain.is_empty(),
        None => false,
    })
}

/// 错误输出摘要：先对原始 stdout/stderr 做凭据与邮箱脱敏，再取前 300 个
/// 字符；空输出回退为 `（无输出）`。仅在失败路径调用，成功查询不构造摘要。
fn output_snippet(stdout: &str, stderr: &str) -> String {
    let raw = if stdout.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    let sanitized = sanitize_error_text(raw);
    if sanitized.is_empty() {
        return "（无输出）".to_string();
    }
    sanitized.chars().take(ERROR_SNIPPET_CHARS).collect()
}

/// 常见凭据字段名：出现 `key: value` / `key=value` / `"key":"value"` 时，
/// 只保留键与分隔符，值统一替换为 `<redacted>`。
const SENSITIVE_KEY_NAMES: &[&str] = &[
    "access_token",
    "accesstoken",
    "refresh_token",
    "refreshtoken",
    "id_token",
    "idtoken",
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    "authorization",
    "status",
    "client_secret",
    "clientsecret",
    "password",
    "secret",
    "token",
];

fn is_key_boundary_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

/// 日志/错误文案脱敏：Bearer 令牌、常见凭据字段值、账号/家目录路径与邮箱 token
/// 全部替换为受控占位符；随后压缩空白（保留可检索的结构文本）。
pub(crate) fn sanitize_error_text(text: &str) -> String {
    let without_bearer = redact_bearer_tokens(text);
    let mut without_keys = without_bearer;
    for key in SENSITIVE_KEY_NAMES {
        without_keys = redact_key_values(&without_keys, key);
    }
    without_keys
        .split_whitespace()
        .map(|token| {
            if contains_email_token(token) {
                "<redacted-email>".to_string()
            } else if looks_like_sensitive_path(token) {
                "<redacted-path>".to_string()
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn looks_like_sensitive_path(token: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "/home/",
        "/Users/",
        "/root/",
        "/working_dir/",
        "/tmp/",
        "~/",
    ];
    // 除裸路径 token 外，也处理 `key=/path`、`key:/path`、`"key":"/path"` 粘连形态：
    // 取最后一个 `=`/`:` 之后的片段再判敏感前缀，避免 `dir=/tmp/...` 绕过脱敏。
    let glued = token.rsplit(['=', ':']).next().unwrap_or(token);
    for candidate in [token, glued] {
        let trimmed = candidate.trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | ':')
        });
        if PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix)) {
            return true;
        }
        if trimmed.contains("/.codinghub/") || trimmed.contains("/accounts/") {
            return true;
        }
    }
    false
}

/// `Bearer <token>` → `Bearer <redacted>`（大小写不敏感；令牌后若还有
/// 其它 token 由凭据字段/邮箱规则继续处理）。
fn redact_bearer_tokens(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut skip_next = false;
    for token in text.split_whitespace() {
        if skip_next {
            skip_next = false;
            out.push("<redacted>");
            continue;
        }
        out.push(token);
        let trimmed = token.trim_matches(|c: char| c == '"' || c == '\'' || c == ':');
        if trimmed.eq_ignore_ascii_case("bearer") {
            skip_next = true;
        }
    }
    out.join(" ")
}

fn redact_key_values(text: &str, key: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(relative) = lower[search..].find(key) {
        let idx = search + relative;
        let key_end = idx + key.len();
        let before_ok = idx == 0 || !is_key_boundary_char(text.as_bytes()[idx - 1]);
        let after_ok =
            key_end >= text.len() || !is_key_boundary_char(text.as_bytes()[key_end]);
        if !before_ok || !after_ok {
            search = key_end;
            continue;
        }

        let mut pos = key_end;
        if text.as_bytes().get(pos) == Some(&b'"') {
            pos += 1;
        }
        while text
            .as_bytes()
            .get(pos)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            pos += 1;
        }
        if !matches!(text.as_bytes().get(pos), Some(b':' | b'=')) {
            search = key_end;
            continue;
        }
        pos += 1;
        while text
            .as_bytes()
            .get(pos)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            pos += 1;
        }

        let value_start = pos;
        if text.as_bytes().get(pos) == Some(&b'"') {
            pos += 1;
            while let Some(byte) = text.as_bytes().get(pos) {
                if *byte == b'\\' {
                    pos = (pos + 2).min(text.len());
                    continue;
                }
                pos += 1;
                if *byte == b'"' {
                    break;
                }
            }
        } else {
            while let Some(byte) = text.as_bytes().get(pos) {
                if byte.is_ascii_whitespace()
                    || matches!(*byte, b',' | b'}' | b']' | b';' | b'\n' | b'\r')
                {
                    break;
                }
                pos += 1;
            }
        }
        if pos <= value_start {
            search = key_end;
            continue;
        }

        out.push_str(&text[cursor..value_start]);
        if text.as_bytes().get(value_start) == Some(&b'"') {
            out.push_str("\"<redacted>\"");
        } else {
            out.push_str("<redacted>");
        }
        cursor = pos;
        search = pos;
    }
    out.push_str(&text[cursor..]);
    out
}

// ─── 旧版监控一次性清理（D1） ──────────────────────────────────────────────

#[cfg_attr(test, allow(dead_code))]
pub(crate) fn tmux_socket() -> String {
    std::env::var(TMUX_SOCKET_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_TMUX_SOCKET.to_string())
}

/// 面板启动后后台执行一次旧版监控清理（5 s 超时，失败只记日志）。
#[cfg_attr(test, allow(dead_code))]
pub fn spawn_legacy_quota_monitor_cleanup(state: AppState) {
    tokio::spawn(async move {
        let socket = tmux_socket();
        let data_dir = state.config.data_dir.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            cleanup_legacy_quota_monitors(&data_dir, &socket),
        )
        .await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("agy quota cleanup: 一次性清理失败: {e}"),
            Err(_) => tracing::warn!("agy quota cleanup: 一次性清理超时（5 s）"),
        }
    });
}

async fn cleanup_legacy_quota_monitors(data_dir: &Path, socket: &str) -> Result<()> {
    // 旧名单无论 tmux/server 是否存在都删除（存在才删），避免残留误导。
    remove_roster_file(data_dir);
    if which::which("tmux").is_err() {
        return Ok(());
    }
    let listed = run_tmux_on(
        socket,
        &[
            "list-panes",
            "-s",
            "-t",
            "=quota:",
            "-F",
            &format!("#{{pane_id}}\t{TMUX_PANE_ACCOUNT_OPTION}"),
        ],
    )
    .await;
    let Ok(listed) = listed else {
        // 无 tmux server / 无 quota session 时 tmux 返回非零，静默跳过。
        remove_roster_file(data_dir);
        return Ok(());
    };
    if !listed.status.success() {
        remove_roster_file(data_dir);
        return Ok(());
    }
    for line in listed.stdout.lines() {
        let Some((pane_id, account)) = line.split_once('\t') else {
            continue;
        };
        if pane_id.trim().is_empty() || account.trim().is_empty() {
            continue;
        }
        let killed = run_tmux_on(socket, &["kill-pane", "-t", pane_id.trim()]).await;
        match killed {
            Ok(output) if output.status.success() => {}
            Ok(output) => tracing::warn!(
                "agy quota cleanup: kill-pane {} 失败: {}",
                pane_id.trim(),
                sanitize_error_text(&output.stderr)
            ),
            Err(e) => tracing::warn!(
                "agy quota cleanup: kill-pane {} 失败: {}",
                pane_id.trim(),
                sanitize_error_text(&e.to_string())
            ),
        }
    }
    remove_roster_file(data_dir);
    Ok(())
}

fn remove_roster_file(data_dir: &Path) {
    let path = data_dir.join(LEGACY_QUOTA_ROSTER_FILE);
    if path.exists() {
        if let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("agy quota cleanup: 删除旧名单失败: {e}");
        }
    }
}

struct TmuxOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

async fn run_tmux_on(socket: &str, args: &[&str]) -> Result<TmuxOutput> {
    let mut command = tokio::process::Command::new("tmux");
    command
        .kill_on_drop(true)
        .arg("-L")
        .arg(socket)
        .args(args);
    let output = tokio::time::timeout(TMUX_COMMAND_TIMEOUT, command.output())
        .await
        .context("tmux command timed out")?
        .context("failed to run tmux")?;
    Ok(TmuxOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentKind, AuthKind, ProfileSummary};
    use chrono::TimeZone;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const ACC1_JSON: &str = r#"{
      "status": "SUCCESS",
      "num_turns": 0,
      "command": {
        "data": {
          "groups": [
            {
              "name": "Gemini Models",
              "buckets": [
                {
                  "id": "gemini-weekly",
                  "name": "Weekly Limit Remaining",
                  "window": "weekly",
                  "remaining_fraction": 0.876,
                  "reset_time": "2026-12-05T12:30:00Z",
                  "description": "Weekly"
                },
                {
                  "id": "gemini-5h",
                  "name": "Five Hour Limit Remaining",
                  "window": "5h",
                  "remaining_fraction": 0.4,
                  "reset_time": "1970-01-01T00:00:00Z"
                }
              ]
            },
            {
              "name": "Claude and GPT models",
              "buckets": [
                {
                  "id": "3p-5h",
                  "name": "Five Hour Limit Remaining",
                  "window": "5h",
                  "remaining_fraction": 1.0,
                  "reset_time": "1970-01-01T00:00:00Z"
                },
                {
                  "id": "3p-weekly",
                  "name": "Weekly Limit Remaining",
                  "window": "weekly",
                  "remaining_fraction": 0.123,
                  "reset_time": "2026-12-07T08:05:00Z"
                }
              ]
            }
          ]
        }
      }
    }"#;

    fn now_fixture() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 4, 0, 0, 0).unwrap()
    }

    fn test_state(tmp: &tempfile::TempDir) -> AppState {
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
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
        fs::create_dir_all(&state.config.data_dir).unwrap();
        state
    }

    fn write_logged_in_account_home(account: &Path, email: Option<&str>) {
        let app = account.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&app).unwrap();
        let token = match email {
            Some(email) => format!(
                r#"{{"token":{{"access_token":"ya29.test","refresh_token":"1//test"}},"email":"{email}"}}"#
            ),
            None => {
                r#"{"token":{"access_token":"ya29.test","refresh_token":"1//test"}}"#.to_string()
            }
        };
        fs::write(app.join("antigravity-oauth-token"), token).unwrap();
    }

    fn insert_agy_card(
        state: &AppState,
        id: &str,
        account: &Path,
        email: Option<&str>,
        plan_tier: Option<&str>,
    ) {
        write_logged_in_account_home(account, email);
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
        let now = "2026-12-04T00:00:00+00:00".to_string();
        let quota = plan_tier.map(|tier| QuotaSnapshot {
            supported: true,
            plan_tier: Some(tier.to_string()),
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: None,
            updated_at: now.clone(),
        });
        state
            .db
            .insert_profile(&ProfileRow {
                summary: ProfileSummary {
                    id: id.to_string(),
                    agent: AgentKind::Antigravity,
                    name: id.to_string(),
                    auth_kind: AuthKind::OAuth,
                    base_url: None,
                    model: None,
                    credential_hint: None,
                    tags: vec![],
                    notes: None,
                    is_active_default: false,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    last_checked_at: None,
                    last_check_status: None,
                    last_check_message: None,
                    quota: quota.clone(),
                    runtime_settings: None,
                    cached_models: None,
                    pi_provider_id: None,
                    pi_live_enabled: None,
                    is_host_default: None,
                    host_api_remnants: None,
                },
                encrypted_payload: state
                    .crypto
                    .encrypt_json(&payload)
                    .unwrap()
                    .into_bytes(),
            })
            .unwrap();
        if let Some(quota) = quota {
            state.db.update_quota(id, &quota).unwrap();
        }
    }

    fn write_fake_agy(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn fixture_script(body: &str) -> String {
        format!(
            "if [ \"$1\" = \"--version\" ]; then\n  printf 'agy 1.5.24\\n'\n  exit 0\nfi\n{body}"
        )
    }

    fn parse_only(raw: &str) -> std::result::Result<QuotaSnapshot, String> {
        parse_official_usage(raw, "2026-12-04T00:00:00+00:00", now_fixture())
    }

    #[test]
    fn official_usage_fixture_parses_four_windows_with_contract_ids_labels_groups_and_resets() {
        let snapshot = parse_only(ACC1_JSON).expect("fixture must parse");
        assert!(snapshot.supported);
        assert_eq!(snapshot.windows.len(), 4);
        let by_id = |id: &str| {
            snapshot
                .windows
                .iter()
                .find(|window| window.id == id)
                .unwrap_or_else(|| panic!("missing window {id}"))
        };

        let weekly = by_id("gemini-weekly");
        assert_eq!(weekly.label, "Weekly Limit");
        assert_eq!(weekly.group.as_deref(), Some("GEMINI MODELS"));
        assert_eq!(weekly.remaining_percent, 88);
        assert_eq!(
            weekly.reset_at.as_deref(),
            Some("2026-12-05T12:30:00Z")
        );
        assert_eq!(weekly.detail.as_deref(), Some("Refreshes in 1d 12h 30m"));

        let five_hour = by_id("gemini-5h");
        assert_eq!(five_hour.label, "5h Limit");
        assert_eq!(five_hour.remaining_percent, 40);
        assert_eq!(five_hour.reset_at, None);
        assert_eq!(five_hour.detail, None);

        let claude_5h = by_id("claude-gpt-5h");
        assert_eq!(claude_5h.group.as_deref(), Some("CLAUDE AND GPT MODELS"));
        assert_eq!(claude_5h.remaining_percent, 100);
        assert_eq!(claude_5h.reset_at, None);

        let claude_weekly = by_id("claude-gpt-weekly");
        assert_eq!(claude_weekly.label, "Weekly Limit");
        assert_eq!(claude_weekly.group.as_deref(), Some("CLAUDE AND GPT MODELS"));
        assert_eq!(claude_weekly.remaining_percent, 12);
        assert_eq!(
            claude_weekly.detail.as_deref(),
            Some("Refreshes in 3d 8h 5m")
        );
    }

    #[test]
    fn official_usage_unknown_window_falls_back_to_bucket_id_and_keeps_name() {
        let fixture = r#"{
          "status": "SUCCESS",
          "command": {"data": {"groups": [{
            "name": "Gemini Models",
            "buckets": [{
              "id": "daily",
              "name": "Daily Limit Remaining",
              "remaining_fraction": 0.5,
              "reset_time": "1970-01-01T00:00:00Z"
            }]
          }]}}
        }"#;
        let snapshot = parse_only(fixture).expect("fixture must parse");
        assert_eq!(snapshot.windows.len(), 1);
        let window = &snapshot.windows[0];
        assert_eq!(window.id, "gemini-daily");
        assert_eq!(window.label, "Daily Limit Remaining");
        assert_eq!(window.group.as_deref(), Some("GEMINI MODELS"));
        assert_eq!(window.remaining_percent, 50);
        assert_eq!(window.reset_at, None);
    }

    #[test]
    fn official_usage_non_success_bad_json_and_no_bucket_are_distinct_errors() {
        let non_success = r#"{"status":"FAILED_SECRET_STATUS_MARKER","message":"user@example.com denied"}"#;
        let err = parse_only(non_success).unwrap_err();
        assert_eq!(err, "agy 状态非 SUCCESS");
        assert!(!err.contains("FAILED_SECRET_STATUS_MARKER"), "{err}");

        let bad_json = "{not-json";
        let err = parse_only(bad_json).unwrap_err();
        assert!(err.contains("JSON 解析失败"), "{err}");

        let no_bucket = r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#;
        let err = parse_only(no_bucket).unwrap_err();
        assert!(err.contains("额度窗口"), "{err}");
    }

    #[test]
    fn official_usage_percent_is_rounded_and_clamped() {
        let fixture = r#"{
          "status": "SUCCESS",
          "command": {"data": {"groups": [{
            "name": "Gemini Models",
            "buckets": [
              {"id":"a","name":"A","window":"weekly","remaining_fraction":1.7,"reset_time":"1970-01-01T00:00:00Z"},
              {"id":"b","name":"B","window":"5h","remaining_fraction":-0.2,"reset_time":"1970-01-01T00:00:00Z"}
            ]
          }]}}
        }"#;
        let snapshot = parse_only(fixture).expect("fixture must parse");
        assert_eq!(snapshot.windows[0].remaining_percent, 100);
        assert_eq!(snapshot.windows[1].remaining_percent, 0);
    }

    #[tokio::test]
    async fn query_isolated_card_passes_build_account_env_and_clears_stale_plan_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-isolated");
        insert_agy_card(
            &state,
            "agy-iso",
            &account,
            Some("user@example.com"),
            Some("Google AI Pro"),
        );
        let env_file = tmp.path().join("env-isolated.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-iso",
            &fixture_script(&format!(
                "{{ printf 'HOME=%s\\n' \"$HOME\"; printf 'AGY_SHIM_BYPASS=%s\\n' \"$AGY_SHIM_BYPASS\"; printf 'AGY_CLI_FORCE_FILE_TOKEN_STORAGE=%s\\n' \"$AGY_CLI_FORCE_FILE_TOKEN_STORAGE\"; printf 'DBUS_SESSION_BUS_ADDRESS=%s\\n' \"$DBUS_SESSION_BUS_ADDRESS\"; printf 'AGY_CLI_DISABLE_AUTO_UPDATE=%s\\n' \"$AGY_CLI_DISABLE_AUTO_UPDATE\"; }} > '{}'\ncat <<'JSON'\n{ACC1_JSON}\nJSON",
                env_file.display()
            )),
        );
        let row = state.db.get_profile("agy-iso").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                ..QueryOptions::default()
            },
        )
        .await
        .unwrap();

        assert!(snapshot.supported, "{snapshot:?}");
        assert_eq!(snapshot.windows.len(), 4);
        assert_eq!(snapshot.plan_tier, None);
        assert_eq!(snapshot.account_email.as_deref(), Some("user@example.com"));

        let env_text = fs::read_to_string(env_file).unwrap();
        assert!(env_text.contains(&format!("HOME={}", account.display())));
        assert!(env_text.contains("AGY_SHIM_BYPASS=1"));
        assert!(env_text.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"));
        assert!(env_text.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"));
        assert!(env_text.contains("AGY_CLI_DISABLE_AUTO_UPDATE=true"));
    }

    #[tokio::test]
    async fn host_default_env_for_child_matches_build_account_env_without_touching_keyring() {
        // 不经过 inspect_account_home（避免读取真实 keyring）：直接验证宿主默认
        // 形态的 build_account_env 结果真实传给子进程。
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let env_file = tmp.path().join("env-host.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-host",
            &format!(
                "{{ printf 'HOME=%s\\n' \"$HOME\"; printf 'AGY_SHIM_BYPASS=%s\\n' \"$AGY_SHIM_BYPASS\"; printf 'AGY_CLI_FORCE_FILE_TOKEN_STORAGE=%s\\n' \"$AGY_CLI_FORCE_FILE_TOKEN_STORAGE\"; }} > '{}'\nprintf 'agy 1.5.24\\n'",
                env_file.display()
            ),
        );
        let env = build_account_env(&home, true);
        let run = run_agy(
            &script,
            &["usage", "--json"],
            &home,
            &env,
            Duration::from_secs(3),
            STDOUT_LIMIT,
        )
        .await;
        assert!(matches!(run, AgyRun::Output { .. }));
        let env_text = fs::read_to_string(env_file).unwrap();
        assert!(env_text.contains(&format!("HOME={}", home.display())));
        assert!(env_text.contains("AGY_SHIM_BYPASS=1"));
        assert!(env_text.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE="));
        assert!(!env_text.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"));
    }

    #[test]
    fn agy_child_env_removes_inherited_isolation_before_applying_account_env() {
        let token_storage = OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE");
        let auto_update = OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE");
        let bus_address = OsStr::new("DBUS_SESSION_BUS_ADDRESS");
        let host_home = Path::new("/fixture/host");
        let path = OsStr::new("PATH");
        let mut parent = HashMap::from([
            (token_storage.to_owned(), "1".into()),
            (auto_update.to_owned(), "true".into()),
            (bus_address.to_owned(), "disabled:".into()),
            (path.to_owned(), "/fixture/bin".into()),
        ]);

        let host = agy_child_env(parent.clone(), &build_account_env(host_home, true));
        assert!(!host.contains_key(token_storage));
        assert!(!host.contains_key(auto_update));
        assert!(!host.contains_key(bus_address));
        assert_eq!(host[path], "/fixture/bin");

        let real_bus = "unix:path=/fixture/bus";
        parent.insert(bus_address.to_owned(), real_bus.into());
        let host_with_bus = agy_child_env(parent.clone(), &build_account_env(host_home, true));
        assert_eq!(host_with_bus[bus_address], real_bus);

        let account_home = Path::new("/fixture/isolated");
        let isolated = agy_child_env(parent, &build_account_env(account_home, false));
        assert_eq!(isolated[token_storage], "1");
        assert_eq!(isolated[auto_update], "true");
        assert_eq!(isolated[bus_address], "disabled:");
    }

    #[test]
    fn agy_child_env_strips_ssh_in_host_default_state_but_keeps_it_isolated() {
        let host_home = Path::new("/fixture/host");
        let account_home = Path::new("/fixture/isolated");
        let ssh_keys = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"];
        let ssh_values = [
            "10.0.0.1 40000 10.0.0.2 22",
            "10.0.0.1 40000 22",
            "/dev/pts/9",
        ];
        let mut parent = HashMap::from([
            (OsString::from("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"), OsString::from("1")),
            (OsString::from("AGY_CLI_DISABLE_AUTO_UPDATE"), OsString::from("true")),
            (OsString::from("PATH"), OsString::from("/fixture/bin")),
        ]);
        for (key, value) in ssh_keys.iter().zip(ssh_values) {
            parent.insert(OsString::from(*key), OsString::from(value));
        }

        // 宿主默认态：继承脏隔离 + SSH env 也必须全部剥掉。
        let host = agy_child_env(parent.clone(), &build_account_env(host_home, true));
        assert!(!host.contains_key(OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE")));
        assert!(!host.contains_key(OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE")));
        for key in ssh_keys {
            assert!(!host.contains_key(OsStr::new(key)), "host default must strip {key}");
        }
        assert_eq!(host[OsStr::new("PATH")], "/fixture/bin");

        // 隔离副号态：SSH 变量保持原样（不破坏无头回退）。
        let isolated = agy_child_env(parent, &build_account_env(account_home, false));
        for (key, value) in ssh_keys.iter().zip(ssh_values) {
            assert_eq!(isolated[OsStr::new(*key)], *value);
        }
    }

    #[test]
    fn agy_child_env_preserves_host_file_token_while_cleaning_isolated_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let host_home = tmp.path().join("host-file-token");
        let app_dir = host_home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("antigravity-oauth-token"), b"placeholder-token").unwrap();

        let token_storage = OsStr::new("AGY_CLI_FORCE_FILE_TOKEN_STORAGE");
        let auto_update = OsStr::new("AGY_CLI_DISABLE_AUTO_UPDATE");
        let bus_address = OsStr::new("DBUS_SESSION_BUS_ADDRESS");
        let path = OsStr::new("PATH");

        let account = build_account_env(&host_home, true);
        assert_eq!(
            account.get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE").map(String::as_str),
            Some("1")
        );
        assert!(!account.contains_key("DBUS_SESSION_BUS_ADDRESS"));
        assert!(!account.contains_key("AGY_CLI_DISABLE_AUTO_UPDATE"));

        // 父环境带脏 disabled: 总线与禁更新开关时，须清掉但保留文件令牌开关。
        let dirty_parent = HashMap::from([
            (token_storage.to_owned(), "0".into()),
            (auto_update.to_owned(), "true".into()),
            (bus_address.to_owned(), "disabled:".into()),
            (path.to_owned(), "/fixture/bin".into()),
        ]);
        let cleaned = agy_child_env(dirty_parent, &account);
        assert_eq!(cleaned[token_storage], "1");
        assert!(!cleaned.contains_key(auto_update));
        assert!(!cleaned.contains_key(bus_address));
        assert_eq!(cleaned[path], "/fixture/bin");

        // 父环境带真实宿主 DBUS 总线时，文件令牌态须保留真实总线不覆盖为 disabled:。
        let real_bus = "unix:path=/fixture/bus";
        let bus_parent = HashMap::from([
            (auto_update.to_owned(), "true".into()),
            (bus_address.to_owned(), real_bus.into()),
            (path.to_owned(), "/fixture/bin".into()),
        ]);
        let with_bus = agy_child_env(bus_parent, &account);
        assert_eq!(with_bus[token_storage], "1");
        assert_eq!(with_bus[bus_address], real_bus);
        assert!(!with_bus.contains_key(auto_update));
    }

    #[tokio::test]
    async fn host_default_file_token_env_for_child_passes_force_storage_without_disabled_dbus() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("host-with-file-token");
        let app_dir = home.join(".gemini").join("antigravity-cli");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("antigravity-oauth-token"), b"placeholder-token").unwrap();
        let env_file = tmp.path().join("env-host-file-token.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-host-file-token",
            &format!(
                "{{ printf 'HOME=%s\\n' \"$HOME\"; printf 'AGY_SHIM_BYPASS=%s\\n' \"$AGY_SHIM_BYPASS\"; printf 'AGY_CLI_FORCE_FILE_TOKEN_STORAGE=%s\\n' \"$AGY_CLI_FORCE_FILE_TOKEN_STORAGE\"; printf 'DBUS_SESSION_BUS_ADDRESS=%s\\n' \"$DBUS_SESSION_BUS_ADDRESS\"; printf 'AGY_CLI_DISABLE_AUTO_UPDATE=%s\\n' \"$AGY_CLI_DISABLE_AUTO_UPDATE\"; }} > '{}'\nprintf 'agy 1.5.24\\n'",
                env_file.display()
            ),
        );
        let env = build_account_env(&home, true);
        let run = run_agy(
            &script,
            &["usage", "--json"],
            &home,
            &env,
            Duration::from_secs(3),
            STDOUT_LIMIT,
        )
        .await;
        assert!(matches!(run, AgyRun::Output { .. }));
        let env_text = fs::read_to_string(env_file).unwrap();
        assert!(env_text.contains(&format!("HOME={}", home.display())));
        assert!(env_text.contains("AGY_SHIM_BYPASS=1"));
        assert!(env_text.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1"));
        assert!(!env_text.contains("DBUS_SESSION_BUS_ADDRESS=disabled:"));
        assert!(!env_text.contains("AGY_CLI_DISABLE_AUTO_UPDATE=true"));
    }

    #[tokio::test]
    async fn concurrent_queries_for_same_card_start_only_one_agy_usage_process() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-concurrent");
        insert_agy_card(&state, "agy-concurrent", &account, None, None);
        let count_file = tmp.path().join("usage-count.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-concurrent",
            &fixture_script(&format!(
                "printf 'x' >> '{}'\nsleep 0.4\ncat <<'JSON'\n{ACC1_JSON}\nJSON",
                count_file.display()
            )),
        );
        let row = state.db.get_profile("agy-concurrent").unwrap().unwrap();
        let options = QueryOptions {
            agy_binary: Some(script),
            ..QueryOptions::default()
        };
        let (first, second) = tokio::join!(
            query_profile_quota_with_options(&state, &row, options.clone()),
            query_profile_quota_with_options(&state, &row, options)
        );
        assert!(first.is_ok());
        assert!(second.is_ok());
        let calls = fs::read_to_string(count_file).unwrap_or_default();
        assert_eq!(
            calls.matches('x').count(),
            1,
            "同一张卡并发查询只能启动一个 agy usage 进程"
        );
    }

    #[tokio::test]
    async fn timeout_kills_slow_agy_process_and_returns_timeout_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-timeout");
        insert_agy_card(&state, "agy-timeout", &account, None, None);
        let pid_file = tmp.path().join("slow-agy.pid");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-slow",
            &fixture_script(&format!(
                "printf '%s' \"$$\" > '{}'\nexec sleep 60",
                pid_file.display()
            )),
        );
        let row = state.db.get_profile("agy-timeout").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                timeout: Duration::from_millis(250),
                version_timeout: Duration::from_secs(3),
            },
        )
        .await
        .unwrap();
        assert!(!snapshot.supported);
        assert!(
            snapshot
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("Antigravity 额度查询超时"),
            "{snapshot:?}"
        );

        let pid = fs::read_to_string(&pid_file)
            .expect("假 agy 必须记录 PID")
            .trim()
            .to_string();
        assert!(!pid.is_empty());
        let proc_path = format!("/proc/{pid}");
        let mut exited = false;
        for _ in 0..100 {
            if !std::path::Path::new(&proc_path).exists() {
                exited = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(exited, "超时后 agy 子进程必须已退出（PID {pid} 仍存在）");
    }

    #[tokio::test]
    async fn cancelled_leader_future_does_not_block_waiters_or_next_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-cancelled");
        insert_agy_card(&state, "agy-cancelled", &account, None, None);
        let count_file = tmp.path().join("cancelled-count.txt");
        let started_file = tmp.path().join("cancelled-started.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-cancelled",
            &fixture_script(&format!(
                "printf 'x' >> '{}'\nprintf 'started' > '{}'\nsleep 0.8\ncat <<'JSON'\n{ACC1_JSON}\nJSON",
                count_file.display(),
                started_file.display()
            )),
        );
        let row = state.db.get_profile("agy-cancelled").unwrap().unwrap();
        let options = QueryOptions {
            agy_binary: Some(script),
            ..QueryOptions::default()
        };

        let first = tokio::spawn({
            let state = state.clone();
            let row = row.clone();
            let options = options.clone();
            async move { query_profile_quota_with_options(&state, &row, options).await }
        });
        let mut started = false;
        for _ in 0..200 {
            if started_file.exists() {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started, "假 agy 必须在首请求内启动");
        first.abort();
        let _ = first.await;

        // 首请求 future 已销毁；后台查询仍应完成，第二个等待者正常取用。
        let second = query_profile_quota_with_options(&state, &row, options.clone())
            .await
            .unwrap();
        assert!(second.supported, "{second:?}");
        assert_eq!(
            fs::read_to_string(&count_file)
                .unwrap_or_default()
                .matches('x')
                .count(),
            1,
            "取消首等待者后，第二个等待者应复用同一次查询"
        );

        // 发布后槽已释放：下一次刷新可重新启动 agy。
        let third = query_profile_quota_with_options(&state, &row, options)
            .await
            .unwrap();
        assert!(third.supported, "{third:?}");
        assert_eq!(
            fs::read_to_string(&count_file)
                .unwrap_or_default()
                .matches('x')
                .count(),
            2,
            "结果发布后槽必须移除，下一次刷新可重新查询"
        );
    }

    #[tokio::test]
    async fn output_over_one_mib_returns_explicit_failure_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-oversize");
        insert_agy_card(&state, "agy-oversize", &account, None, None);
        let big_file = tmp.path().join("oversize-output.json");
        let mut payload = String::from(ACC1_JSON);
        payload.push_str(&" ".repeat(STDOUT_LIMIT + 1));
        fs::write(&big_file, payload).unwrap();
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-oversize",
            &fixture_script(&format!("cat '{}'", big_file.display())),
        );
        let row = state.db.get_profile("agy-oversize").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                ..QueryOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(!snapshot.supported, "{snapshot:?}");
        assert!(
            snapshot
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("1 MiB"),
            "{snapshot:?}"
        );
    }

    #[tokio::test]
    async fn version_below_minimum_skips_usage_and_returns_upgrade_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-version");
        insert_agy_card(&state, "agy-version", &account, None, None);
        let usage_marker = tmp.path().join("usage-ran.txt");
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-old",
            &format!(
                "if [ \"$1\" = \"--version\" ]; then\n  printf 'agy 1.5.21\\n'\n  exit 0\nfi\nprintf 'x' > '{}'\ncat <<'JSON'\n{ACC1_JSON}\nJSON",
                usage_marker.display()
            ),
        );
        let row = state.db.get_profile("agy-version").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                ..QueryOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(!snapshot.supported);
        let error = snapshot.error.as_deref().unwrap_or_default();
        assert!(error.contains("1.5.21"), "{error}");
        assert!(error.contains("1.5.22"), "{error}");
        assert!(error.contains("请升级 agy"), "{error}");
        assert!(!usage_marker.exists(), "版本过低时不得执行 usage");
    }

    #[test]
    fn diagnostic_sanitizer_redacts_bearer_and_common_credential_fields() {
        let raw = "Authorization: Bearer BEARER_SECRET_MARKER access_token=ACCESS_SECRET_MARKER refresh_token:\"REFRESH_SECRET_MARKER\" password=PASSWORD_SECRET_MARKER user@example.com";
        let sanitized = sanitize_error_text(raw);
        for marker in [
            "BEARER_SECRET_MARKER",
            "ACCESS_SECRET_MARKER",
            "REFRESH_SECRET_MARKER",
            "PASSWORD_SECRET_MARKER",
            "user@example.com",
        ] {
            assert!(!sanitized.contains(marker), "脱敏后仍含 {marker}: {sanitized}");
        }
        assert!(sanitized.contains("<redacted>"), "{sanitized}");
        assert!(sanitized.contains("<redacted-email>"), "{sanitized}");
    }

    #[test]
    fn sanitizer_handles_truncated_quoted_value_with_trailing_backslash() {
        // 文末孤立反斜线 + 未闭合引号：转义扫描不得越过实际字节长度。
        let raw = "{\"access_token\": \"TRUNCATED_SECRET_MARKER\\";
        let sanitized = sanitize_error_text(raw);
        assert!(!sanitized.contains("TRUNCATED_SECRET_MARKER"), "{sanitized}");
        assert!(sanitized.contains("<redacted>"), "{sanitized}");
    }

    #[tokio::test]
    async fn error_snapshot_redacts_credentials_and_email_with_controlled_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-error");
        insert_agy_card(&state, "agy-error", &account, Some("user@example.com"), None);
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-error",
            &fixture_script(
                "cat <<'JSON'\n{\"status\":\"FAILED_SECRET_STATUS_MARKER\",\"message\": \"user@example.com quota denied\",\"access_token\":\"ACCESS_SECRET_MARKER\",\"authorization\":\"Bearer BEARER_SECRET_MARKER\",\"refresh_token\":\"REFRESH_SECRET_MARKER\"}\nJSON",
            ),
        );
        let row = state.db.get_profile("agy-error").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                ..QueryOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(!snapshot.supported);
        let error = snapshot.error.as_deref().unwrap_or_default();
        let reason = error.split("｜agy 输出：").next().unwrap_or(error);
        assert_eq!(reason, "Antigravity 官方额度查询失败：agy 状态非 SUCCESS");
        for marker in [
            "FAILED_SECRET_STATUS_MARKER",
            "user@example.com",
            "ACCESS_SECRET_MARKER",
            "BEARER_SECRET_MARKER",
            "REFRESH_SECRET_MARKER",
        ] {
            assert!(!error.contains(marker), "错误文案不得含 {marker}: {error}");
        }
        assert!(error.contains("<redacted>"), "{error}");
        assert!(error.contains("<redacted-email>"), "{error}");
    }

    #[tokio::test]
    async fn version_parse_failure_still_attempts_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(&tmp);
        let account = tmp.path().join("acc-version-unknown");
        insert_agy_card(&state, "agy-version-unknown", &account, None, None);
        let script = write_fake_agy(
            tmp.path(),
            "fake-agy-unknown-version",
            &format!(
                "if [ \"$1\" = \"--version\" ]; then\n  printf 'unknown-build\n'\n  exit 0\nfi\ncat <<'JSON'\n{ACC1_JSON}\nJSON"
            ),
        );
        let row = state.db.get_profile("agy-version-unknown").unwrap().unwrap();
        let snapshot = query_profile_quota_with_options(
            &state,
            &row,
            QueryOptions {
                agy_binary: Some(script),
                ..QueryOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(snapshot.supported, "版本解析失败时必须照常尝试：{snapshot:?}");
        assert_eq!(snapshot.windows.len(), 4);
    }

    #[tokio::test]
    async fn bad_json_and_empty_groups_return_error_snapshots_with_sanitized_snippet() {
        let cases = [
            (
                "bad-json",
                "{not-json access_token=JSON_SECRET_MARKER user@example.com",
            ),
            ("no-bucket", r#"{"status":"SUCCESS","command":{"data":{"groups":[]}}}"#),
        ];
        for (name, output) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let state = test_state(&tmp);
            let account = tmp.path().join(format!("acc-{name}"));
            let id = format!("agy-{name}");
            insert_agy_card(&state, &id, &account, None, None);
            let script = write_fake_agy(
                tmp.path(),
                &format!("fake-agy-{name}"),
                &fixture_script(&format!("printf '%s\n' '{output}'")),
            );
            let row = state.db.get_profile(&id).unwrap().unwrap();
            let snapshot = query_profile_quota_with_options(
                &state,
                &row,
                QueryOptions {
                    agy_binary: Some(script),
                    ..QueryOptions::default()
                },
            )
            .await
            .unwrap();
            assert!(!snapshot.supported, "{name}: {snapshot:?}");
            let error = snapshot.error.as_deref().unwrap_or_default();
            let reason = error.split("｜agy 输出：").next().unwrap_or(error);
            match name {
                "bad-json" => assert_eq!(
                    reason, "Antigravity 官方额度查询失败：JSON 解析失败",
                    "{error}"
                ),
                "no-bucket" => assert_eq!(
                    reason, "Antigravity 官方额度查询失败：输出未包含任何额度窗口",
                    "{error}"
                ),
                _ => {}
            }
            assert!(!error.contains("user@example.com"), "{name}: {error}");
            assert!(!error.contains('@'), "{name}: {error}");
            assert!(!error.contains("JSON_SECRET_MARKER"), "{name}: {error}");
        }
    }

    #[test]
    fn group_slug_and_email_token_keep_legacy_contract() {
        assert_eq!(group_slug("Gemini Models"), "gemini");
        assert_eq!(group_slug("Claude and GPT models"), "claude-gpt");
        assert!(contains_email_token("Account: user@example.com"));
        assert!(!contains_email_token("Account: user"));
    }

    // ── D1 一次性清理：真隔离 tmux socket 行为实证 ────────────────────────

    async fn tmux(socket: &str, args: &[&str]) -> std::process::Output {
        tokio::process::Command::new("tmux")
            .arg("-L")
            .arg(socket)
            .args(args)
            .output()
            .await
            .expect("tmux must be available")
    }

    #[tokio::test]
    async fn cleanup_only_kills_tagged_quota_panes_and_keeps_subcli_and_untagged_panes() {
        if which::which("tmux").is_err() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let socket = format!("p086-s4-cleanup-{}", uuid::Uuid::new_v4());
        let _guard = PaneCleanupGuard(socket.clone());

        let subcli = tmux(
            &socket,
            &["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "subcli", "--", "sleep", "60"],
        )
        .await;
        assert!(subcli.status.success(), "subcli 创建失败");
        let quota = tmux(
            &socket,
            &["new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "quota", "--", "sleep", "60"],
        )
        .await;
        assert!(quota.status.success(), "quota 创建失败");
        let tagged_pane = String::from_utf8_lossy(&quota.stdout).trim().to_string();
        let untagged = tmux(
            &socket,
            &["split-window", "-d", "-P", "-F", "#{pane_id}", "-t", "quota", "--", "sleep", "60"],
        )
        .await;
        assert!(untagged.status.success(), "untagged pane 创建失败");
        let untagged_pane = String::from_utf8_lossy(&untagged.stdout).trim().to_string();
        let tag = tmux(
            &socket,
            &["set-option", "-p", "-t", &tagged_pane, "@codinghub_account", "acc12345"],
        )
        .await;
        assert!(tag.status.success(), "标签写入失败");

        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let roster = data_dir.join(LEGACY_QUOTA_ROSTER_FILE);
        fs::write(&roster, "{}").unwrap();

        cleanup_legacy_quota_monitors(&data_dir, &socket)
            .await
            .unwrap();

        assert!(!roster.exists(), "旧名单文件必须删除");
        let panes = tmux(
            &socket,
            &["list-panes", "-a", "-F", "#{pane_id}\t#{@codinghub_account}"],
        )
        .await;
        assert!(panes.status.success());
        let pane_text = String::from_utf8_lossy(&panes.stdout);
        assert!(!pane_text.lines().any(|line| line.starts_with(&tagged_pane)), "带标签的旧 pane 必须被杀");
        assert!(
            pane_text.lines().any(|line| line.starts_with(&untagged_pane) && line.ends_with('\t')),
            "无标签 pane 必须保留: {pane_text}"
        );
        assert!(
            pane_text.lines().any(|line| line.starts_with(&String::from_utf8_lossy(&subcli.stdout).trim().to_string())),
            "subcli session 的 pane 必须保留: {pane_text}"
        );
        let subcli_alive = tmux(&socket, &["has-session", "-t", "subcli"]).await;
        assert!(subcli_alive.status.success(), "subcli session 必须保留");
    }

    #[tokio::test]
    async fn cleanup_does_not_touch_same_prefix_sessions_when_exact_quota_is_absent() {
        if which::which("tmux").is_err() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let socket = format!("p086-s4-prefix-{}", uuid::Uuid::new_v4());
        let _guard = PaneCleanupGuard(socket.clone());

        // 只有 quota-other（同前缀），没有精确 quota；tmux 3.5a 对 `-t quota`
        // 会前缀回退命中它，因此清理必须使用 `=quota:` 精确目标。
        let other = tmux(
            &socket,
            &[
                "new-session", "-d", "-P", "-F", "#{pane_id}", "-s", "quota-other", "--",
                "sleep", "60",
            ],
        )
        .await;
        assert!(other.status.success(), "quota-other 创建失败");
        let other_pane = String::from_utf8_lossy(&other.stdout).trim().to_string();
        let tag = tmux(
            &socket,
            &["set-option", "-p", "-t", &other_pane, "@codinghub_account", "otheracct"],
        )
        .await;
        assert!(tag.status.success(), "标签写入失败");

        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        cleanup_legacy_quota_monitors(&data_dir, &socket)
            .await
            .unwrap();

        let panes = tmux(
            &socket,
            &["list-panes", "-a", "-F", "#{pane_id}\t#{@codinghub_account}"],
        )
        .await;
        assert!(panes.status.success());
        let pane_text = String::from_utf8_lossy(&panes.stdout);
        assert!(
            pane_text.lines().any(|line| line.starts_with(&other_pane)),
            "同前缀 quota-other 的 pane 不得被清理: {pane_text}"
        );
        let other_alive = tmux(&socket, &["has-session", "-t", "quota-other"]).await;
        assert!(other_alive.status.success(), "quota-other session 必须保留");
    }

    struct PaneCleanupGuard(String);
    impl Drop for PaneCleanupGuard {
        fn drop(&mut self) {
            let socket = self.0.clone();
            // Drop 中不能 await：使用独立短命线程同步清理（pane 级 + 无 server
            // 时移除隔离 socket 文件；绝不使用 server/session 级终止）。
            let _ = std::thread::spawn(move || {
                let socket_path = std::process::Command::new("tmux")
                    .arg("-L")
                    .arg(&socket)
                    .args(["display-message", "-p", "#{socket_path}"])
                    .output()
                    .ok()
                    .filter(|output| output.status.success())
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                    .filter(|path| !path.is_empty());

                let output = std::process::Command::new("tmux")
                    .arg("-L")
                    .arg(&socket)
                    .args(["list-panes", "-a", "-F", "#{pane_id}"])
                    .output();
                if let Ok(output) = output {
                    if output.status.success() {
                        for pane in String::from_utf8_lossy(&output.stdout)
                            .lines()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                        {
                            let _ = std::process::Command::new("tmux")
                                .arg("-L")
                                .arg(&socket)
                                .args(["kill-pane", "-t", pane])
                                .output();
                        }
                    }
                }

                // 等 server 自行退出后再删除 socket 文件，避免留下无 socket 的
                // 孤儿 server。
                for _ in 0..100 {
                    let alive = std::process::Command::new("tmux")
                        .arg("-L")
                        .arg(&socket)
                        .arg("list-sessions")
                        .output()
                        .is_ok_and(|output| output.status.success());
                    if !alive {
                        if let Some(path) = socket_path {
                            let _ = std::fs::remove_file(path);
                        }
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            })
            .join();
        }
    }

    #[tokio::test]
    async fn cleanup_is_silent_when_tmux_server_is_absent() {
        if which::which("tmux").is_err() {
            eprintln!("skip: 本机未安装 tmux");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let roster = data_dir.join(LEGACY_QUOTA_ROSTER_FILE);
        fs::write(&roster, "{}").unwrap();
        let socket = format!("p086-s4-no-server-{}", uuid::Uuid::new_v4());
        cleanup_legacy_quota_monitors(&data_dir, &socket)
            .await
            .unwrap();
        assert!(!roster.exists(), "无 server 时也必须删除旧名单");
    }

    #[test]
    fn sanitizer_redacts_account_directory_paths_email_and_tokens() {
        let raw = "failed reading /home/alice/.codinghub/accounts/acc-123/creds.json and /Users/bob/.agy/token and ~/.config/agy/auth.json for user@example.com Authorization: Bearer SECRET_TOK_999 access_token=TOK_ABC";
        let sanitized = sanitize_error_text(raw);
        for leaked in [
            "/home/alice",
            "acc-123",
            "/Users/bob",
            ".config/agy",
            "user@example.com",
            "SECRET_TOK_999",
            "TOK_ABC",
        ] {
            assert!(!sanitized.contains(leaked), "脱敏后仍含 {leaked}: {sanitized}");
        }
        assert!(sanitized.contains("<redacted-path>"), "{sanitized}");
        assert!(sanitized.contains("<redacted-email>"), "{sanitized}");
        assert!(sanitized.contains("<redacted>"), "{sanitized}");
    }
}
