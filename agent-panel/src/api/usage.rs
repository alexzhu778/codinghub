//! 阶段 137 契约 5（S7）：统一额度刷新端点
//! `POST/GET /api/v1/usage/refresh`。
//!
//! - 范围：全部官方鉴权账户（`auth_kind != ApiKey && agent != Omp`）+ 全部
//!   API 池条目；API 卡（`auth_kind == ApiKey`）不单独查。
//! - `POST` 请求体可选 `{ "maxAgeSeconds"?: number }`：缺省/0 = 手动全部重查
//!   （允许官方登录续期，与单项刷新既有行为一致）；`> 0` = 自动刷新（绝不
//!   触发任何续期请求，且按上次尝试时间 + 快照 `updatedAt` 双闸过滤到期项）。
//! - 单轮去重：已有一轮在跑时 `POST` 立即 202 返回当前进度、不另起新轮；
//!   否则置 `running` 后台 `tokio::spawn` 执行并立即 202 返回。
//! - 分引擎纪律：`agy` 逐个串行；Claude 官方纯本地读盘串行；其余官方网络
//!   查询与 API 池共用 `Semaphore(4)`，并发严格 <= 4。
//! - 与单项刷新共享同一 `in_flight` 集合（键 `profile:<id>` / `pool:<id>`）：
//!   同一条目正在被批量或单项查询时不重复发外部请求。

use super::{api_pool, profiles, ApiError, AppState};
use crate::models::{AgentKind, AuthKind, QuotaSnapshot};
use axum::{body::Bytes, extract::State, http::StatusCode, Json};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

// ===========================================================================
// I-499 常量：单次毛刺缓冲陈旧上限（15 分钟）与快速复核冷却（60 秒）
// ===========================================================================

/// 单次毛刺缓冲的旧快照绝对陈旧上限（15 分钟 = 900 秒）。
/// 首次失败且旧快照距今 `< QUOTA_STALE_CAP_SECONDS` 时暂不变暗；
/// 旧快照 `>= QUOTA_STALE_CAP_SECONDS` 或第 2 次连续失败时立即落盘 error 变暗。
pub(crate) const QUOTA_STALE_CAP_SECONDS: i64 = 900;

/// 首次失败后的单次快速复核冷却时间（60 秒）。
/// 仅 `consecutive_failures == 1` 时生效；成功或连续失败 `>= 2` 次后恢复常规冷却。
pub(crate) const QUOTA_RETRY_COOLDOWN_SECONDS: f64 = 60.0;

// ===========================================================================
// 进程内运行时（按 data_dir 分键：生产单实例恒一键，测试多实例互不串扰）
// ===========================================================================

#[derive(Debug, Default)]
struct UsageInner {
    running: bool,
    total: usize,
    done: usize,
    /// 每个目标（`profile:<id>` / `pool:<id>`）的上次尝试时刻，不论成败均记录。
    last_attempt_at: HashMap<String, Instant>,
    /// 每个目标（`profile:<id>` / `pool:<id>`）的连续失败次数；成功即移除。
    failure_streaks: HashMap<String, u32>,
    /// 在途条目集合，与单项刷新（`POST /profiles/{id}/quota`、
    /// `POST /api-pool/{id}/quota`）共享。
    in_flight: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UsageRefreshProgress {
    pub running: bool,
    pub total: usize,
    pub done: usize,
}

#[derive(Debug, Default)]
pub(crate) struct UsageRuntime {
    inner: StdMutex<UsageInner>,
}

/// 在途守卫：析构即释放 `in_flight` 键（正常返回、提前 return 与 panic 展开均然）。
pub(crate) struct InFlightGuard {
    runtime: Arc<UsageRuntime>,
    key: String,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut inner = self
            .runtime
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        inner.in_flight.remove(&self.key);
    }
}

fn runtime_registry() -> &'static StdMutex<HashMap<String, Arc<UsageRuntime>>> {
    static REGISTRY: OnceLock<StdMutex<HashMap<String, Arc<UsageRuntime>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// 取当前 `AppState` 实例的刷新运行时。键为 `data_dir` 规范化路径：
/// 生产进程只有一个面板实例（恒同一键）；测试中每个临时服务有独立
/// `data_dir`，轮次状态与上次尝试时间天然隔离、互不竞态。
pub(crate) fn usage_runtime_for(state: &AppState) -> Arc<UsageRuntime> {
    let canonical = std::fs::canonicalize(&state.config.data_dir)
        .unwrap_or_else(|_| state.config.data_dir.clone());
    let key = canonical.to_string_lossy().into_owned();
    let mut registry = runtime_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    registry
        .entry(key)
        .or_insert_with(|| Arc::new(UsageRuntime::default()))
        .clone()
}

impl UsageRuntime {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, UsageInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn progress_snapshot(&self) -> UsageRefreshProgress {
        let inner = self.lock_inner();
        UsageRefreshProgress {
            running: inner.running,
            total: inner.total,
            done: inner.done,
        }
    }

    /// 原子认领一轮：已在跑返回 `None`；否则置 `running`（目标为空时直接
    /// `running=false, total=0, done=0`）并返回认领时的进度快照。
    fn try_begin_round(&self, total: usize) -> Option<UsageRefreshProgress> {
        let mut inner = self.lock_inner();
        if inner.running {
            return None;
        }
        inner.total = total;
        inner.done = 0;
        inner.running = total > 0;
        Some(UsageRefreshProgress {
            running: inner.running,
            total: inner.total,
            done: inner.done,
        })
    }

    fn finish_round(&self) {
        self.lock_inner().running = false;
    }

    fn mark_done(&self) {
        let mut inner = self.lock_inner();
        if inner.done < inner.total {
            inner.done += 1;
        }
    }

    /// 记录目标的一次尝试（成败均记，调用点在真正发起查询前）。
    pub(crate) fn record_attempt(&self, key: &str) {
        self.lock_inner()
            .last_attempt_at
            .insert(key.to_string(), Instant::now());
    }

    /// 刷新成功：清零连续失败计数。
    pub(crate) fn record_success(&self, key: &str) {
        self.lock_inner().failure_streaks.remove(key);
    }

    /// 刷新失败：递增并返回当前连续失败次数。
    pub(crate) fn record_failure(&self, key: &str) -> u32 {
        let mut inner = self.lock_inner();
        let entry = inner.failure_streaks.entry(key.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn failure_streak(&self, key: &str) -> u32 {
        self.lock_inner()
            .failure_streaks
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// 尝试占位在途键：已被占用（批量或单项在途）返回 `None`。
    pub(crate) fn try_acquire_in_flight_guard(self: &Arc<Self>, key: &str) -> Option<InFlightGuard> {
        let mut inner = self.lock_inner();
        if !inner.in_flight.insert(key.to_string()) {
            return None;
        }
        Some(InFlightGuard {
            runtime: self.clone(),
            key: key.to_string(),
        })
    }

    fn is_in_flight(&self, key: &str) -> bool {
        self.lock_inner().in_flight.contains(key)
    }

    /// 自动刷新到期过滤：上次尝试距今 `>= effective_max_age`（或从未尝试）**且**
    /// 快照 `updatedAt` 距今 `>= effective_max_age`（或无快照/时间不可解析）才到期。
    /// 连续失败恰好 1 次时，`effective_max_age` 临时缩短为 `min(max_age, 60s)`；
    /// 连续失败 `>= 2` 次或成功（0 次）时恢复 `max_age`。
    fn filter_due_targets(
        &self,
        targets: Vec<RefreshTarget>,
        max_age_seconds: f64,
    ) -> Vec<RefreshTarget> {
        let now_instant = Instant::now();
        let now = Utc::now();
        let inner = self.lock_inner();
        targets
            .into_iter()
            .filter(|target| {
                let key = target.key();
                let streak = inner.failure_streaks.get(&key).copied().unwrap_or(0);
                let effective_max_age_secs = effective_cooldown_seconds(max_age_seconds, streak);
                let effective_max_age = Duration::from_secs_f64(effective_max_age_secs);
                if let Some(last) = inner.last_attempt_at.get(&key) {
                    if now_instant.duration_since(*last) < effective_max_age {
                        return false;
                    }
                }
                if let Some(snapshot) = target.snapshot() {
                    if let Ok(dt) = DateTime::parse_from_rfc3339(&snapshot.updated_at) {
                        let dt = dt.with_timezone(&Utc);
                        let elapsed = now.signed_duration_since(dt);
                        if (elapsed.num_seconds() as f64) < effective_max_age_secs {
                            return false;
                        }
                    }
                }
                true
            })
            .collect()
    }
}

/// 按连续失败次数计算生效冷却门槛：仅第 1 次失败缩短至 `min(max_age, 60s)`。
pub(crate) fn effective_cooldown_seconds(max_age_seconds: f64, consecutive_failures: u32) -> f64 {
    if consecutive_failures == 1 {
        max_age_seconds.min(QUOTA_RETRY_COOLDOWN_SECONDS)
    } else {
        max_age_seconds
    }
}

/// 判断是否应缓冲第 1 次失败（暂不将旧干净快照标暗）。
/// 条件：非手动刷新、连续失败恰好 1 次、旧快照非空且无错误、且距今 `< 900s`。
pub(crate) fn should_buffer_first_failure(
    is_manual: bool,
    consecutive_failures: u32,
    old_snapshot: Option<&QuotaSnapshot>,
    now: DateTime<Utc>,
) -> bool {
    if is_manual || consecutive_failures != 1 {
        return false;
    }
    let Some(old) = old_snapshot else {
        return false;
    };
    if old.windows.is_empty() || old.error.is_some() {
        return false;
    }
    let Ok(dt) = DateTime::parse_from_rfc3339(&old.updated_at) else {
        return false;
    };
    let age_secs = now.signed_duration_since(dt.with_timezone(&Utc)).num_seconds();
    age_secs < QUOTA_STALE_CAP_SECONDS
}

/// 等待在途条目释放（单项刷新撞上批量/单项在途时调用）：轮询至键移除，
/// 期间不发任何外部请求；持有者完成后落盘的现态即其结果。
pub(crate) async fn wait_for_in_flight_release(runtime: &Arc<UsageRuntime>, key: &str) {
    loop {
        if !runtime.is_in_flight(key) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ===========================================================================
// 刷新目标与选定
// ===========================================================================

#[derive(Debug, Clone)]
enum RefreshTarget {
    Profile {
        id: String,
        agent: AgentKind,
        snapshot: Option<QuotaSnapshot>,
    },
    Pool {
        id: String,
        snapshot: Option<QuotaSnapshot>,
    },
}

impl RefreshTarget {
    fn key(&self) -> String {
        match self {
            RefreshTarget::Profile { id, .. } => format!("profile:{id}"),
            RefreshTarget::Pool { id, .. } => format!("pool:{id}"),
        }
    }

    fn snapshot(&self) -> Option<&QuotaSnapshot> {
        match self {
            RefreshTarget::Profile { snapshot, .. } => snapshot.as_ref(),
            RefreshTarget::Pool { snapshot, .. } => snapshot.as_ref(),
        }
    }

    fn agent_kind(&self) -> Option<AgentKind> {
        match self {
            RefreshTarget::Profile { agent, .. } => Some(*agent),
            RefreshTarget::Pool { .. } => None,
        }
    }
}

/// 全量范围：官方鉴权账户（非 ApiKey、非 Omp）+ 全部 API 池条目。
fn collect_refresh_targets(state: &AppState) -> Result<Vec<RefreshTarget>, ApiError> {
    let mut targets = Vec::new();
    for summary in state.db.list_profiles(None)? {
        if summary.auth_kind != AuthKind::ApiKey && summary.agent != AgentKind::Omp {
            targets.push(RefreshTarget::Profile {
                id: summary.id,
                agent: summary.agent,
                snapshot: summary.quota,
            });
        }
    }
    for row in state.db.list_api_pool_entries()? {
        let snapshot = row
            .quota_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        targets.push(RefreshTarget::Pool {
            id: row.id,
            snapshot,
        });
    }
    Ok(targets)
}

/// 分引擎分区：`agy`（Antigravity 官方 CLI）串行、Claude 官方本地读盘串行、
/// 其余（Codex / Kimi / 其他官方网络查询 / API 池）共用并发闸。
fn partition_targets(
    targets: Vec<RefreshTarget>,
) -> (Vec<RefreshTarget>, Vec<RefreshTarget>, Vec<RefreshTarget>) {
    let (mut agy, mut local, mut network) = (Vec::new(), Vec::new(), Vec::new());
    for target in targets {
        match target.agent_kind() {
            Some(AgentKind::Antigravity) => agy.push(target),
            Some(AgentKind::Claude) => local.push(target),
            _ => network.push(target),
        }
    }
    (agy, local, network)
}

// ===========================================================================
// 调度器：agy 与本地串行、网络 Semaphore(4) 并发（<= 4 由闸门构造保证）
// ===========================================================================

async fn schedule_targets<T, F, Fut>(
    agy_targets: Vec<T>,
    local_targets: Vec<T>,
    network_targets: Vec<T>,
    process: F,
) where
    T: Send + 'static,
    F: Fn(T) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let process = Arc::new(process);

    // agy：逐个串行执行官方 `agy usage --json`（自带超时）。
    for target in agy_targets {
        process(target).await;
    }
    // Claude 官方：纯本地读盘（零网络），串行即可。
    for target in local_targets {
        process(target).await;
    }
    // 网络类：只读请求，并发严格 <= 4。
    let semaphore = Arc::new(Semaphore::new(4));
    let mut running = JoinSet::new();
    for target in network_targets {
        let process = process.clone();
        let semaphore = semaphore.clone();
        running.spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            if _permit.is_ok() {
                process(target).await;
            }
        });
    }
    while let Some(_joined) = running.join_next().await {
        // 单项 panic 只影响其自身任务；轮次收尾恒执行（done 进度以任务
        // 正常完成计数为准，panic 项由 finish_round 收尾防永久 running）。
    }
}

// ===========================================================================
// 单目标执行（与单项刷新共用 locked 核心与保旧合并）
// ===========================================================================

async fn process_one_target(
    state: &AppState,
    runtime: &Arc<UsageRuntime>,
    target: RefreshTarget,
    allow_oauth_refresh: bool,
) {
    let key = target.key();
    let is_manual = allow_oauth_refresh;
    // 在途共享：同一条目已被单项（或另一轮次）占用时不重复发外部请求。
    let Some(_in_flight_guard) = runtime.try_acquire_in_flight_guard(&key) else {
        return;
    };
    runtime.record_attempt(&key);
    let started = Instant::now();
    match &target {
        RefreshTarget::Profile { id, agent, .. } => {
            if let Ok(Some(row)) = state.db.get_profile(id) {
                let old_snapshot = row.summary.quota.clone();
                // locked 核心内含退出登录清旧例外与失败保旧合并；
                // 登出短路（LoggedOut）时旧值已被核心按既有规则清空。
                match profiles::refresh_profile_quota_locked(state, &row, allow_oauth_refresh).await
                {
                    Ok(profiles::ProfileQuotaCoreOutcome::LoggedOut) => {
                        runtime.record_success(&key);
                    }
                    Ok(profiles::ProfileQuotaCoreOutcome::Updated(snap)) => {
                        if let Some(err_msg) = snap.error.as_deref() {
                            let streak = runtime.record_failure(&key);
                            if should_buffer_first_failure(
                                is_manual,
                                streak,
                                old_snapshot.as_ref(),
                                Utc::now(),
                            ) {
                                if let Some(clean_old) = old_snapshot.as_ref() {
                                    let _ = state.db.update_quota(id, clean_old);
                                }
                            }
                            let sanitized_reason = crate::agy_usage::sanitize_error_text(err_msg);
                            tracing::warn!(
                                profile_id = %id,
                                agent = ?agent,
                                consecutive_failures = streak,
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                reason = %sanitized_reason,
                                "quota refresh failed"
                            );
                        } else {
                            runtime.record_success(&key);
                        }
                    }
                    Err(err) => {
                        let streak = runtime.record_failure(&key);
                        let sanitized_reason =
                            crate::agy_usage::sanitize_error_text(&format!("{err:?}"));
                        tracing::warn!(
                            profile_id = %id,
                            agent = ?agent,
                            consecutive_failures = streak,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            reason = %sanitized_reason,
                            "quota refresh failed"
                        );
                    }
                }
            }
        }
        RefreshTarget::Pool { id, .. } => {
            let old_snapshot: Option<QuotaSnapshot> = state
                .db
                .get_api_pool_entry(id)
                .ok()
                .flatten()
                .and_then(|row| row.quota_json)
                .and_then(|raw| serde_json::from_str(&raw).ok());
            match api_pool::refresh_entry_quota_locked(state, id, None).await {
                Ok(Json(snap)) => {
                    if let Some(err_msg) = snap.error.as_deref() {
                        let streak = runtime.record_failure(&key);
                        if should_buffer_first_failure(
                            is_manual,
                            streak,
                            old_snapshot.as_ref(),
                            Utc::now(),
                        ) {
                            if let Some(clean_old) = old_snapshot.as_ref() {
                                if let Ok(quota_json) = serde_json::to_string(clean_old) {
                                    let _ = state.db.set_api_pool_quota_json(id, Some(&quota_json));
                                }
                            }
                        }
                        let sanitized_reason = crate::agy_usage::sanitize_error_text(err_msg);
                        tracing::warn!(
                            profile_id = %id,
                            agent = "api_pool",
                            consecutive_failures = streak,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            reason = %sanitized_reason,
                            "quota refresh failed"
                        );
                    } else {
                        runtime.record_success(&key);
                    }
                }
                Err(err) => {
                    let streak = runtime.record_failure(&key);
                    let sanitized_reason =
                        crate::agy_usage::sanitize_error_text(&format!("{err:?}"));
                    tracing::warn!(
                        profile_id = %id,
                        agent = "api_pool",
                        consecutive_failures = streak,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        reason = %sanitized_reason,
                        "quota refresh failed"
                    );
                }
            }
        }
    }
}

/// 轮次收尾守卫：正常完成或 panic 展开都保证 `running` 复位，
/// 绝不留下永久卡死的 running 轮次。
struct RoundFinishGuard {
    runtime: Arc<UsageRuntime>,
}

impl Drop for RoundFinishGuard {
    fn drop(&mut self) {
        self.runtime.finish_round();
    }
}

async fn run_usage_refresh_round(
    state: AppState,
    runtime: Arc<UsageRuntime>,
    targets: Vec<RefreshTarget>,
    allow_oauth_refresh: bool,
) {
    let _finish_guard = RoundFinishGuard {
        runtime: runtime.clone(),
    };
    let (agy_targets, local_targets, network_targets) = partition_targets(targets);
    let process_state = state.clone();
    let process_runtime = runtime.clone();
    let process = move |target: RefreshTarget| {
        let task_state = process_state.clone();
        let task_runtime = process_runtime.clone();
        async move {
            process_one_target(&task_state, &task_runtime, target, allow_oauth_refresh).await;
            task_runtime.mark_done();
        }
    };
    schedule_targets(agy_targets, local_targets, network_targets, process).await;
    runtime.finish_round();
}

// ===========================================================================
// 路由：POST /api/v1/usage/refresh 与 GET /api/v1/usage/refresh
// ===========================================================================

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageRefreshRequest {
    max_age_seconds: Option<f64>,
}

fn parse_max_age_seconds(body: &Bytes) -> Result<f64, ApiError> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(0.0);
    }
    let req: UsageRefreshRequest = serde_json::from_slice(body)
        .map_err(|e| ApiError::bad_request(format!("请求体 JSON 格式无效: {e}")))?;
    Ok(match req.max_age_seconds {
        // 钳制上限（1 年）：防极端输入令 Duration 转换溢出。
        Some(value) if value.is_finite() && value > 0.0 => value.min(31_536_000.0),
        _ => 0.0,
    })
}

fn progress_json(progress: UsageRefreshProgress) -> Value {
    json!({
        "running": progress.running,
        "total": progress.total,
        "done": progress.done,
    })
}

/// `GET /api/v1/usage/refresh`：只读进度（200），绝不触发任何查询。
pub async fn get_usage_refresh(
    State(state): State<AppState>,
) -> Result<Json<Value>, ApiError> {
    let runtime = usage_runtime_for(&state);
    Ok(Json(progress_json(runtime.progress_snapshot())))
}

/// `POST /api/v1/usage/refresh`：触发一轮后台刷新并立即返回 202。
/// 已有轮次在跑时不另起新轮，直接返回在跑轮次的进度（202）。
pub async fn post_usage_refresh(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let max_age_seconds = parse_max_age_seconds(&body)?;
    let allow_oauth_refresh = max_age_seconds <= 0.0;
    let runtime = usage_runtime_for(&state);

    // 已有轮次在跑：复用同一轮，立即返回其进度。
    let current = runtime.progress_snapshot();
    if current.running {
        return Ok((StatusCode::ACCEPTED, Json(progress_json(current))));
    }

    let mut targets = collect_refresh_targets(&state)?;
    if max_age_seconds > 0.0 {
        targets = runtime.filter_due_targets(targets, max_age_seconds);
    }

    // 原子认领：并发到达的第二个 POST 在此撞上 running，复用本轮进度。
    let Some(claimed) = runtime.try_begin_round(targets.len()) else {
        return Ok((
            StatusCode::ACCEPTED,
            Json(progress_json(runtime.progress_snapshot())),
        ));
    };
    if targets.is_empty() {
        return Ok((StatusCode::ACCEPTED, Json(progress_json(claimed))));
    }

    let task_state = state.clone();
    let task_runtime = runtime.clone();
    tokio::spawn(async move {
        run_usage_refresh_round(task_state, task_runtime, targets, allow_oauth_refresh).await;
    });
    Ok((StatusCode::ACCEPTED, Json(progress_json(claimed))))
}

// ===========================================================================
// 测试（全部隔离于临时目录 + loopback 假服务，零外网）
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::db::{ApiPoolRow, Db, ProfileRow};
    use crate::herdr::HerdrClient;
    use crate::models::{ProfileSummary, QuotaWindow, SecretPayload};
    use crate::oauth::OAuthManager;
    use crate::providers::copilot::OAUTH_FILE_KEY as COPILOT_OAUTH_KEY;
    use crate::providers::kimi::{CONFIG_FILE_KEY as KIMI_CONFIG_KEY, KIMI_CODE_CREDENTIALS_KEY};
    use crate::quota::{merge_quota_result_preserving_old, merge_quota_snapshot_preserving_old};
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::fs;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tempfile::{tempdir, TempDir};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct TestServer {
        addr: SocketAddr,
        state: AppState,
        _tmp: TempDir,
    }

    async fn start_test_server() -> TestServer {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        fs::create_dir_all(&home).unwrap();
        let cfg = AppConfig::resolve(
            Some(data),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        cfg.ensure_dirs().unwrap();
        let crypto = CryptoService::load_or_create(&cfg.data_dir).unwrap();
        let db = Db::open(&cfg.db_path()).unwrap();
        let herdr = HerdrClient::with_socket(home, tmp.path().join("missing.sock"));
        let oauth = OAuthManager::new(db.clone(), crypto.clone());
        let state = AppState {
            config: cfg,
            db,
            crypto,
            herdr,
            oauth,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let serve_state = state.clone();
        tokio::spawn(async move {
            axum::serve(
                listener,
                crate::api::build_router(serve_state)
                    .into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        TestServer {
            addr,
            state,
            _tmp: tmp,
        }
    }

    async fn http_req(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body_bytes = body.unwrap_or("");
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if body.is_some() {
            req.push_str("Content-Type: application/json\r\n");
            req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        req.push_str("\r\n");
        req.push_str(body_bytes);
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let code: u16 = head
            .lines()
            .next()
            .unwrap_or("")
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (code, resp_body.to_string())
    }

    fn json_body(body: &str) -> Value {
        serde_json::from_str(body).unwrap_or_else(|e| panic!("invalid JSON body {body}: {e}"))
    }

    async fn wait_round_finished(addr: SocketAddr, expected_total: usize) {
        for _ in 0..500 {
            let (code, body) = http_req(addr, "GET", "/api/v1/usage/refresh", None).await;
            assert_eq!(code, 200, "{body}");
            let progress = json_body(&body);
            if progress["running"] == false
                && progress["total"] == expected_total
                && progress["done"] == expected_total
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("usage refresh round did not finish (expected total {expected_total})");
    }

    /// loopback 假上游：按 Bearer token / 路径分支（`mock401` → 401、
    /// `go-bad` → 500、`/zen/go` → Go 用量体、其余 → Kimi usages 体），
    /// 并以原子计数器实测并发峰值与逐 token 命中数。
    struct MockUpstream {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        hits_by_token: Arc<std::sync::Mutex<HashMap<String, usize>>>,
        delay_ms: Arc<AtomicU64>,
    }

    fn bearer_token(req_lower: &str) -> String {
        let Some(pos) = req_lower.find("bearer ") else {
            return String::new();
        };
        req_lower[pos + "bearer ".len()..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect()
    }

    async fn start_mock_upstream(delay_ms: u64) -> MockUpstream {
        const KIMI_BODY: &str = r#"{"usages":{"limit_5h":{"used_ratio":0.1,"reset_time":"2026-11-27T12:00:00Z"},"limit_7d":{"used_ratio":0.5},"limit_month_total":{"used_ratio":0.25},"limit_month_code":{"used_ratio":0.4}}}"#;
        const GO_BODY: &str = r#"{"usage":{"rolling":{"status":"ok","percent":25,"resetsAt":"2026-12-12T05:00:00Z"},"weekly":{"status":"ok","percent":40},"monthly":{"status":"ok","percent":10}}}"#;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let current = Arc::new(AtomicUsize::new(0));
        let hits_by_token = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let delay = Arc::new(AtomicU64::new(delay_ms));
        let (hits_c, peak_c, current_c, by_token_c, delay_c) = (
            hits.clone(),
            peak.clone(),
            current.clone(),
            hits_by_token.clone(),
            delay.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let (hits_i, peak_i, current_i, by_token_i, delay_i) = (
                    hits_c.clone(),
                    peak_c.clone(),
                    current_c.clone(),
                    by_token_c.clone(),
                    delay_c.clone(),
                );
                tokio::spawn(async move {
                    let mut received: Vec<u8> = Vec::new();
                    let mut buf = vec![0u8; 8192];
                    loop {
                        match stream.read(&mut buf).await {
                            Ok(0) => break,
                            Ok(n) => {
                                received.extend_from_slice(&buf[..n]);
                                if received.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    let req_lower = String::from_utf8_lossy(&received).to_ascii_lowercase();
                    let token = bearer_token(&req_lower);
                    hits_i.fetch_add(1, Ordering::SeqCst);
                    {
                        let mut map = by_token_i.lock().unwrap();
                        *map.entry(token.clone()).or_insert(0) += 1;
                    }
                    let in_flight_now = current_i.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_i.fetch_max(in_flight_now, Ordering::SeqCst);
                    let delay_ms = delay_i.load(Ordering::SeqCst);
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    current_i.fetch_sub(1, Ordering::SeqCst);
                    let (status, resp_body) = if token.contains("mock401") {
                        (401, r#"{"error":"unauthorized"}"#.to_string())
                    } else if token.contains("go-bad") {
                        (500, r#"{"error":"boom"}"#.to_string())
                    } else if req_lower.contains("/zen/go") {
                        (200, GO_BODY.to_string())
                    } else {
                        (200, KIMI_BODY.to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        MockUpstream {
            addr,
            hits,
            peak,
            hits_by_token,
            delay_ms: delay,
        }
    }

    fn token_hits(mock: &MockUpstream, token: &str) -> usize {
        mock.hits_by_token
            .lock()
            .unwrap()
            .get(token)
            .copied()
            .unwrap_or(0)
    }

    fn old_snapshot(updated_at: &str) -> QuotaSnapshot {
        QuotaSnapshot {
            supported: true,
            plan_tier: Some("OldPlan".to_string()),
            account_email: Some("old@example.com".to_string()),
            windows: vec![QuotaWindow {
                id: "w1".to_string(),
                label: "5 小时额度".to_string(),
                group: None,
                remaining_percent: 42,
                reset_at: None,
                detail: None, balance_text: None,
            }],
            is_forbidden: false,
            error: None,
            updated_at: updated_at.to_string(),
        }
    }

    fn insert_profile(
        state: &AppState,
        id: &str,
        agent: AgentKind,
        auth_kind: AuthKind,
        payload: SecretPayload,
        quota: Option<QuotaSnapshot>,
    ) {
        let now = Utc::now().to_rfc3339();
        let summary = ProfileSummary {
            id: id.to_string(),
            agent,
            name: id.to_string(),
            auth_kind,
            base_url: None,
            model: None,
            credential_hint: Some("test".to_string()),
            tags: Vec::new(),
            notes: None,
            is_active_default: false,
            created_at: now.clone(),
            updated_at: now,
            last_checked_at: None,
            last_check_status: None,
            last_check_message: None,
            quota,
            runtime_settings: None,
            cached_models: None,
            pi_provider_id: None,
            pi_live_enabled: None,
            is_host_default: None,
            host_api_remnants: None,
        };
        let encrypted = state.crypto.encrypt_json(&payload).unwrap();
        let quota_for_db = summary.quota.clone();
        state
            .db
            .insert_profile(&ProfileRow {
                summary,
                encrypted_payload: encrypted.into_bytes(),
            })
            .unwrap();
        // `insert_profile` 不写 quota_json 列——种子旧快照须经 update_quota 落盘，
        // 否则读路径看到的是无快照（与真实历史快照的落盘口径一致）。
        if let Some(quota) = quota_for_db {
            state.db.update_quota(id, &quota).unwrap();
        }
    }

    fn kimi_payload(mock_addr: SocketAddr, token: &str, expires_at: i64) -> SecretPayload {
        let mut files = HashMap::new();
        files.insert(
            KIMI_CONFIG_KEY.to_string(),
            format!(
                "[providers.\"managed:kimi-code\"]\ntype = \"kimi\"\nbase_url = \"http://{mock_addr}\"\n"
            ),
        );
        files.insert(
            KIMI_CODE_CREDENTIALS_KEY.to_string(),
            json!({
                "access_token": token,
                "refresh_token": format!("{token}-rt"),
                "expires_at": expires_at,
            })
            .to_string(),
        );
        SecretPayload {
            files,
            ..Default::default()
        }
    }

    fn insert_kimi_profile(
        state: &AppState,
        mock_addr: SocketAddr,
        id: &str,
        token: &str,
        expires_at: i64,
        quota: Option<QuotaSnapshot>,
    ) {
        insert_profile(
            state,
            id,
            AgentKind::Kimi,
            AuthKind::OAuth,
            kimi_payload(mock_addr, token, expires_at),
            quota,
        );
    }

    fn insert_pool_entry(
        state: &AppState,
        id: &str,
        api_key: &str,
        base_url: &str,
        quota: Option<QuotaSnapshot>,
    ) {
        let now = Utc::now().to_rfc3339();
        let row = ApiPoolRow {
            id: id.to_string(),
            name: id.to_string(),
            vendor_id: "opencode".to_string(),
            endpoint_id: "go".to_string(),
            provider: "opencode".to_string(),
            base_url: base_url.to_string(),
            custom_urls_json: "{}".to_string(),
            encrypted_api_key: state.crypto.encrypt(api_key.as_bytes()).unwrap(),
            models_json: "[]".to_string(),
            created_at: now.clone(),
            updated_at: now,
            quota_json: quota.map(|q| serde_json::to_string(&q).unwrap()),
            models_updated_at: None,
            models_stale: false,
            model_details_json: None,
        };
        state.db.insert_api_pool_entry(&row).unwrap();
    }

    fn seed_last_attempt(state: &AppState, key: &str) {
        let runtime = usage_runtime_for(state);
        runtime
            .lock_inner()
            .last_attempt_at
            .insert(key.to_string(), Instant::now());
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    // ---- 契约 5 §4.5（helper 面）：两种失败形态统一保旧 -------------------

    #[test]
    fn merge_preserving_old_covers_both_failure_forms() {
        let old = old_snapshot("2026-01-01T00:00:00Z");

        // 形态 B：Ok + error + 空 windows ⇒ 保留旧 windows/updatedAt、仅更新 error。
        let next_b = QuotaSnapshot {
            supported: true,
            plan_tier: None,
            account_email: None,
            windows: Vec::new(),
            is_forbidden: false,
            error: Some("boom-b".to_string()),
            updated_at: "2026-12-01T00:00:00Z".to_string(),
        };
        let merged_b = merge_quota_snapshot_preserving_old(Some(&old), next_b);
        assert_eq!(
            serde_json::to_value(&merged_b.windows).unwrap(),
            serde_json::to_value(&old.windows).unwrap()
        );
        assert_eq!(merged_b.updated_at, old.updated_at);
        assert_eq!(merged_b.error.as_deref(), Some("boom-b"));
        assert_eq!(merged_b.plan_tier.as_deref(), Some("OldPlan"));

        // 形态 A：Err ⇒ 同一保旧口径。
        let merged_a =
            merge_quota_result_preserving_old(Some(&old), Err(anyhow::anyhow!("boom-a")));
        assert_eq!(
            serde_json::to_value(&merged_a.windows).unwrap(),
            serde_json::to_value(&old.windows).unwrap()
        );
        assert_eq!(merged_a.updated_at, old.updated_at);
        assert_eq!(merged_a.error.as_deref(), Some("查额度失败（连不上）"));

        // 成功（有 windows）⇒ 原样透传，不保旧。
        let ok_next = QuotaSnapshot {
            updated_at: "2026-12-02T00:00:00Z".to_string(),
            ..old_snapshot("2026-12-02T00:00:00Z")
        };
        let merged_ok = merge_quota_snapshot_preserving_old(Some(&old), ok_next.clone());
        assert_eq!(merged_ok.updated_at, ok_next.updated_at);

        // 无旧快照 / 旧快照空 windows ⇒ 返回新快照本身（新 updatedAt）。
        let mut next_new = QuotaSnapshot {
            error: Some("boom-b".to_string()),
            updated_at: "2026-12-03T00:00:00Z".to_string(),
            ..old_snapshot("2026-12-03T00:00:00Z")
        };
        next_new.windows.clear();
        let merged_none = merge_quota_snapshot_preserving_old(None, next_new.clone());
        assert_eq!(merged_none.updated_at, "2026-12-03T00:00:00Z");
        let empty_old = QuotaSnapshot {
            windows: Vec::new(),
            ..old_snapshot("2026-01-01T00:00:00Z")
        };
        let merged_empty = merge_quota_snapshot_preserving_old(Some(&empty_old), next_new);
        assert_eq!(merged_empty.updated_at, "2026-12-03T00:00:00Z");
    }

    // ---- 契约 5 §4.4（调度面）：agy 串行、网络并发 <= 4 -------------------

    #[tokio::test]
    async fn scheduler_serializes_agy_and_caps_network_at_four() {
        let agy_current = Arc::new(AtomicUsize::new(0));
        let agy_peak = Arc::new(AtomicUsize::new(0));
        let net_current = Arc::new(AtomicUsize::new(0));
        let net_peak = Arc::new(AtomicUsize::new(0));
        let mut targets = Vec::new();
        for i in 0..3 {
            targets.push(RefreshTarget::Profile {
                id: format!("agy-{i}"),
                agent: AgentKind::Antigravity,
                snapshot: None,
            });
        }
        for i in 0..8 {
            targets.push(RefreshTarget::Profile {
                id: format!("kimi-{i}"),
                agent: AgentKind::Kimi,
                snapshot: None,
            });
        }
        let (agy, local, network) = partition_targets(targets);
        assert_eq!(agy.len(), 3);
        assert_eq!(local.len(), 0);
        assert_eq!(network.len(), 8);

        let (ac, ap, nc, np) = (
            agy_current.clone(),
            agy_peak.clone(),
            net_current.clone(),
            net_peak.clone(),
        );
        let process = move |target: RefreshTarget| {
            let (cur, peak) = if target.agent_kind() == Some(AgentKind::Antigravity) {
                (ac.clone(), ap.clone())
            } else {
                (nc.clone(), np.clone())
            };
            async move {
                let now = cur.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                cur.fetch_sub(1, Ordering::SeqCst);
            }
        };
        schedule_targets(agy, local, network, process).await;
        assert_eq!(agy_peak.load(Ordering::SeqCst), 1, "agy 必须逐个串行");
        let net_peak = net_peak.load(Ordering::SeqCst);
        assert!(net_peak >= 2, "网络类必须真实并发（实测峰值 {net_peak}）");
        assert!(net_peak <= 4, "网络并发峰值必须 <= 4（实测 {net_peak}）");
    }

    // ---- 契约 5 §4.1/4.4：202 单轮去重、GET 只读、并发峰值（真实网络面） --

    #[tokio::test]
    async fn usage_refresh_post_202_dedupes_rounds_and_get_never_triggers() {
        let mock = start_mock_upstream(350).await;
        let server = start_test_server().await;
        let fresh_exp = Utc::now().timestamp() + 3600;
        for i in 0..3 {
            insert_kimi_profile(
                &server.state,
                mock.addr,
                &format!("kimi-dedup-{i}"),
                &format!("tok-dedup-{i}"),
                fresh_exp,
                None,
            );
        }
        // 范围外条目：ApiKey 卡与 Omp 卡绝不入本轮。
        insert_profile(
            &server.state,
            "api-card-excluded",
            AgentKind::Claude,
            AuthKind::ApiKey,
            SecretPayload {
                api_key: Some("sk-excluded".to_string()),
                ..Default::default()
            },
            None,
        );
        insert_profile(
            &server.state,
            "omp-excluded",
            AgentKind::Omp,
            AuthKind::LiveSnapshot,
            SecretPayload::default(),
            None,
        );

        // GET 只读：200 且绝不触发查询。
        let (code, body) = http_req(server.addr, "GET", "/api/v1/usage/refresh", None).await;
        assert_eq!(code, 200, "{body}");
        let progress = json_body(&body);
        assert_eq!(progress["running"], false);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);

        // POST 立即 202。
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some("{}"),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        let first = json_body(&body);
        assert_eq!(first["running"], true, "{first}");
        assert_eq!(first["total"], 3, "{first}");
        assert_eq!(first["done"], 0, "{first}");

        // 并发第二次 POST 复用同一轮（total 不变、running=true），不另起新轮。
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some("{}"),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        let second = json_body(&body);
        assert_eq!(second["running"], true, "{second}");
        assert_eq!(second["total"], 3, "{second}");

        // GET 只读进度。
        let (code, body) = http_req(server.addr, "GET", "/api/v1/usage/refresh", None).await;
        assert_eq!(code, 200, "{body}");
        assert_eq!(json_body(&body)["running"], true);

        wait_round_finished(server.addr, 3).await;
        // 三条各只发一次真实请求：第二次 POST 没有重复发请求。
        assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
        for i in 0..3 {
            let row = server
                .state
                .db
                .get_profile(&format!("kimi-dedup-{i}"))
                .unwrap()
                .unwrap();
            let quota = row.summary.quota.expect("quota persisted");
            assert_eq!(quota.windows.len(), 4, "kimi-dedup-{i}: {quota:?}");
            assert!(quota.error.is_none(), "{quota:?}");
        }
    }

    #[tokio::test]
    async fn usage_refresh_network_concurrency_peak_at_most_four() {
        let mock = start_mock_upstream(150).await;
        let server = start_test_server().await;
        let fresh_exp = Utc::now().timestamp() + 3600;
        for i in 0..8 {
            insert_kimi_profile(
                &server.state,
                mock.addr,
                &format!("kimi-conc-{i}"),
                &format!("tok-conc-{i}"),
                fresh_exp,
                None,
            );
        }
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some("{}"),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        assert_eq!(json_body(&body)["total"], 8);
        wait_round_finished(server.addr, 8).await;
        assert_eq!(mock.hits.load(Ordering::SeqCst), 8);
        let peak = mock.peak.load(Ordering::SeqCst);
        assert!(peak >= 2, "应真实并发（实测峰值 {peak}）");
        assert!(peak <= 4, "网络并发实测峰值必须 <= 4（实测 {peak}）");
        mock.delay_ms.store(0, Ordering::SeqCst);
    }

    // ---- 契约 5 §4.1：in_flight 与单项刷新共享（不重复发请求）------------

    #[tokio::test]
    async fn usage_refresh_shares_in_flight_with_single_profile_refresh() {
        let mock = start_mock_upstream(400).await;
        let server = start_test_server().await;
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-shared",
            "tok-shared",
            Utc::now().timestamp() + 3600,
            None,
        );
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some("{}"),
        )
        .await;
        assert_eq!(code, 202, "{body}");

        // 与批量在途同条目并发的单项刷新：等待在途轮次后回读现态，零重复请求。
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles/kimi-shared/quota",
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let summary = json_body(&body);
        assert_eq!(
            summary["quota"]["windows"].as_array().unwrap().len(),
            4,
            "{summary}"
        );
        wait_round_finished(server.addr, 1).await;
        assert_eq!(token_hits(&mock, "tok-shared"), 1);
    }

    // ---- 契约 5 §4.2/4.3：自动刷新过滤 + 绝不续期 -------------------------

    #[tokio::test]
    async fn usage_refresh_auto_skips_recent_attempts_and_fresh_snapshots() {
        let mock = start_mock_upstream(0).await;
        let server = start_test_server().await;
        let stale_at = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
        let fresh_at = Utc::now().to_rfc3339();
        let fresh_exp = Utc::now().timestamp() + 3600;

        // 到期条目（快照过旧 + 从未尝试）⇒ 本轮唯一被查。
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-due",
            "tok-due",
            fresh_exp,
            Some(old_snapshot(&stale_at)),
        );
        // 上次尝试在 10 分钟窗口内（快照已过期，仍须按尝试闸跳过；上一轮失败亦然）。
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-attempted",
            "tok-attempted",
            fresh_exp,
            Some(old_snapshot(&stale_at)),
        );
        seed_last_attempt(&server.state, "profile:kimi-attempted");
        // 从未有额度但刚尝试过 ⇒ 跳过。
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-attempted-noquota",
            "tok-attempted-noquota",
            fresh_exp,
            None,
        );
        seed_last_attempt(&server.state, "profile:kimi-attempted-noquota");
        // 快照未过期（从未尝试）⇒ 跳过。
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-fresh",
            "tok-fresh",
            fresh_exp,
            Some(old_snapshot(&fresh_at)),
        );
        // 池条目：快照新鲜 ⇒ 跳过；快照过期但刚尝试 ⇒ 跳过。
        insert_pool_entry(
            &server.state,
            "pool-fresh",
            "go-token-fresh",
            "https://opencode.ai/zen/go",
            Some(old_snapshot(&fresh_at)),
        );
        insert_pool_entry(
            &server.state,
            "pool-attempted",
            "go-token-attempted",
            "https://opencode.ai/zen/go",
            Some(old_snapshot(&stale_at)),
        );
        seed_last_attempt(&server.state, "pool:pool-attempted");

        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some(r#"{"maxAgeSeconds":600}"#),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        assert_eq!(json_body(&body)["total"], 1, "{body}");
        wait_round_finished(server.addr, 1).await;

        assert_eq!(token_hits(&mock, "tok-due"), 1);
        assert_eq!(token_hits(&mock, "tok-attempted"), 0);
        assert_eq!(token_hits(&mock, "tok-attempted-noquota"), 0);
        assert_eq!(token_hits(&mock, "tok-fresh"), 0);
        assert_eq!(mock.hits.load(Ordering::SeqCst), 1);

        let due_row = server.state.db.get_profile("kimi-due").unwrap().unwrap();
        let due_quota = due_row.summary.quota.unwrap();
        assert_ne!(due_quota.updated_at, stale_at);
        assert_eq!(due_quota.windows.len(), 4);

        // 池新鲜条目 quota_json 字节不变。
        let fresh_pool = server
            .state
            .db
            .get_api_pool_entry("pool-fresh")
            .unwrap()
            .unwrap();
        assert_eq!(
            fresh_pool.quota_json.as_deref(),
            Some(serde_json::to_string(&old_snapshot(&fresh_at)).unwrap().as_str())
        );

        // 立即再来一轮自动刷新：到期条目刚尝试且快照已刷新 ⇒ total=0 立即回。
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some(r#"{"maxAgeSeconds":600}"#),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        let again = json_body(&body);
        assert_eq!(again["running"], false, "{again}");
        assert_eq!(again["total"], 0, "{again}");
        assert_eq!(again["done"], 0, "{again}");
        assert_eq!(token_hits(&mock, "tok-due"), 1);
    }

    #[tokio::test]
    async fn usage_refresh_auto_never_renews_kimi_credentials() {
        let mock = start_mock_upstream(0).await;
        let server = start_test_server().await;
        let stale_at = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
        // 临期/过期令牌：若允许续期，手动路径会向官方端点发刷新请求并回写；
        // 自动刷新整段跳过，usage 端点以该令牌回 401 后保持 401 错误形态。
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-auto-norenew",
            "mock401-kimi-tok",
            Utc::now().timestamp() - 10,
            Some(old_snapshot(&stale_at)),
        );
        let before = server
            .state
            .db
            .get_profile("kimi-auto-norenew")
            .unwrap()
            .unwrap();
        let before_encrypted = before.encrypted_payload.clone();

        // 宿主活凭据文件放哨兵：自动轮全程应逐字节不变。
        let creds_path = server
            .state
            .config
            .user_home
            .join(".kimi-code")
            .join(KIMI_CODE_CREDENTIALS_KEY);
        fs::create_dir_all(creds_path.parent().unwrap()).unwrap();
        let sentinel = br#"{"access_token":"host-sentinel","refresh_token":"host-rt","expires_at":1}"#;
        fs::write(&creds_path, sentinel).unwrap();
        let sha_before = sha256_hex(sentinel);

        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/usage/refresh",
            Some(r#"{"maxAgeSeconds":600}"#),
        )
        .await;
        assert_eq!(code, 202, "{body}");
        assert_eq!(json_body(&body)["total"], 1, "{body}");
        wait_round_finished(server.addr, 1).await;

        let after = server
            .state
            .db
            .get_profile("kimi-auto-norenew")
            .unwrap()
            .unwrap();
        // 库内密文与宿主凭据文件均零改动（无任何续期回写）。
        assert_eq!(after.encrypted_payload, before_encrypted);
        assert_eq!(
            sha256_hex(&fs::read(&creds_path).unwrap()),
            sha_before,
            "自动刷新绝不触发续期回写凭据文件"
        );
        // usage 请求恰发一次（401 后不强制续期重试），旧值按形态 B 保旧。
        assert_eq!(token_hits(&mock, "mock401-kimi-tok"), 1);
        let quota = after.summary.quota.unwrap();
        assert_eq!(
            serde_json::to_value(&quota.windows).unwrap(),
            serde_json::to_value(&old_snapshot(&stale_at).windows).unwrap()
        );
        assert_eq!(quota.updated_at, stale_at);
        assert!(
            quota.error.as_deref().unwrap_or("").contains("401"),
            "应保留 401 错误: {:?}",
            quota.error
        );
    }

    // ---- 契约 5 §4.5：单项 profile / api_pool 两路径保旧 ------------------

    #[tokio::test]
    async fn profile_single_refresh_preserves_old_on_both_failure_forms() {
        let server = start_test_server().await;
        let stale_at = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
        let old = old_snapshot(&stale_at);

        // 形态 B：Gemini 官方卡返回 Ok{error, windows:[]} 不支持快照。
        insert_profile(
            &server.state,
            "gemini-old",
            AgentKind::Gemini,
            AuthKind::OAuth,
            SecretPayload::default(),
            Some(old.clone()),
        );
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles/gemini-old/quota",
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let summary = json_body(&body);
        assert_eq!(summary["quota"]["updatedAt"], stale_at, "{summary}");
        assert_eq!(
            summary["quota"]["windows"].as_array().unwrap().len(),
            1,
            "{summary}"
        );
        assert_eq!(summary["quota"]["windows"][0]["remainingPercent"], 42);
        assert!(
            summary["quota"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("Gemini"),
            "{summary}"
        );

        // 形态 A：Copilot oauth 文件损坏 ⇒ fetch 返回 Err（解析失败）。
        let mut files = HashMap::new();
        files.insert(COPILOT_OAUTH_KEY.to_string(), "not-json{{".to_string());
        insert_profile(
            &server.state,
            "copilot-corrupt",
            AgentKind::Copilot,
            AuthKind::OAuth,
            SecretPayload {
                files,
                ..Default::default()
            },
            Some(old.clone()),
        );
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/profiles/copilot-corrupt/quota",
            None,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let summary = json_body(&body);
        assert_eq!(summary["quota"]["updatedAt"], stale_at, "{summary}");
        assert_eq!(
            summary["quota"]["windows"].as_array().unwrap().len(),
            1,
            "{summary}"
        );
        assert_eq!(summary["quota"]["windows"][0]["remainingPercent"], 42);
        assert_eq!(
            summary["quota"]["error"].as_str().unwrap_or(""),
            "查额度失败（连不上）",
            "{summary}"
        );
        // 落盘态同样保旧（旧 windows + 旧 updatedAt + 更新后的 error）。
        let row = server
            .state
            .db
            .get_profile("copilot-corrupt")
            .unwrap()
            .unwrap();
        let persisted = row.summary.quota.unwrap();
        assert_eq!(persisted.updated_at, stale_at);
        assert_eq!(persisted.windows.len(), 1);
    }

    #[tokio::test]
    async fn pool_single_refresh_preserves_old_on_error_snapshot() {
        let mock = start_mock_upstream(0).await;
        let server = start_test_server().await;
        let stale_at = (Utc::now() - chrono::Duration::seconds(3600)).to_rfc3339();
        let old = old_snapshot(&stale_at);
        insert_pool_entry(
            &server.state,
            "pool-preserve",
            "go-bad-token",
            "https://opencode.ai/zen/go",
            Some(old.clone()),
        );
        let override_url = format!("http://{}/zen/go/v1/usage", mock.addr);
        let (code, body) = http_req(
            server.addr,
            "POST",
            "/api/v1/api-pool/pool-preserve/quota",
            Some(&json!({ "quotaUrlOverride": override_url }).to_string()),
        )
        .await;
        assert_eq!(code, 200, "{body}");
        let snapshot = json_body(&body);
        assert_eq!(snapshot["updatedAt"], stale_at, "{snapshot}");
        assert_eq!(snapshot["windows"].as_array().unwrap().len(), 1, "{snapshot}");
        assert_eq!(snapshot["windows"][0]["remainingPercent"], 42);
        assert_eq!(snapshot["planTier"], "OldPlan", "{snapshot}");
        assert!(
            snapshot["error"].as_str().unwrap_or("").contains("500"),
            "{snapshot}"
        );
        // 落盘快照同样保旧。
        let row = server
            .state
            .db
            .get_api_pool_entry("pool-preserve")
            .unwrap()
            .unwrap();
        let persisted: QuotaSnapshot =
            serde_json::from_str(row.quota_json.as_deref().unwrap()).unwrap();
        assert_eq!(persisted.updated_at, stale_at);
        assert_eq!(
            serde_json::to_value(&persisted.windows).unwrap(),
            serde_json::to_value(&old.windows).unwrap()
        );
        assert!(
            persisted
                .error
                .as_deref()
                .unwrap_or("")
                .contains("500"),
            "{persisted:?}"
        );
    }

    // ---- I-499：单次毛刺缓冲 + 60s 单次复核 + 15 分钟陈旧上限 -------------

    #[test]
    fn i499_constants_and_first_failure_fresh_snapshot_no_dim_and_60s_cooldown() {
        assert_eq!(QUOTA_STALE_CAP_SECONDS, 900);
        assert_eq!(QUOTA_RETRY_COOLDOWN_SECONDS, 60.0);

        let now = Utc::now();
        let fresh_at = (now - chrono::Duration::seconds(720)).to_rfc3339();
        let fresh_snap = old_snapshot(&fresh_at);

        // 首次失败 + 旧快照 < 15min + 非手动刷新 ⇒ 暂不变暗。
        assert!(should_buffer_first_failure(
            false,
            1,
            Some(&fresh_snap),
            now
        ));

        // 冷却门槛：streak==1 时降至 min(max_age, 60s)。
        let runtime = UsageRuntime::default();
        let key = "profile:agy-1";
        assert_eq!(runtime.record_failure(key), 1);
        runtime
            .lock_inner()
            .last_attempt_at
            .insert(key.to_string(), Instant::now() - Duration::from_secs(61));
        let due = runtime.filter_due_targets(
            vec![RefreshTarget::Profile {
                id: "agy-1".to_string(),
                agent: AgentKind::Antigravity,
                snapshot: Some(fresh_snap),
            }],
            600.0,
        );
        assert_eq!(due.len(), 1, "首次失败 61s 后应到期快速复核");

        // 刚失败（< 60s）仍不重复触发。
        runtime
            .lock_inner()
            .last_attempt_at
            .insert(key.to_string(), Instant::now() - Duration::from_secs(30));
        let not_due = runtime.filter_due_targets(
            vec![RefreshTarget::Profile {
                id: "agy-1".to_string(),
                agent: AgentKind::Antigravity,
                snapshot: Some(old_snapshot(&fresh_at)),
            }],
            600.0,
        );
        assert_eq!(not_due.len(), 0, "首次失败 30s 内不应重复触发");
    }

    #[test]
    fn i499_second_consecutive_failure_dims_and_restores_600s_cooldown() {
        let now = Utc::now();
        let fresh_at = (now - chrono::Duration::seconds(720)).to_rfc3339();
        let fresh_snap = old_snapshot(&fresh_at);

        // 第 2 次连续失败 ⇒ 立即落盘 error 变暗。
        assert!(!should_buffer_first_failure(
            false,
            2,
            Some(&fresh_snap),
            now
        ));

        let runtime = UsageRuntime::default();
        let key = "profile:agy-2";
        assert_eq!(runtime.record_failure(key), 1);
        assert_eq!(runtime.record_failure(key), 2);
        runtime
            .lock_inner()
            .last_attempt_at
            .insert(key.to_string(), Instant::now() - Duration::from_secs(120));
        let due = runtime.filter_due_targets(
            vec![RefreshTarget::Profile {
                id: "agy-2".to_string(),
                agent: AgentKind::Antigravity,
                snapshot: Some(fresh_snap),
            }],
            600.0,
        );
        assert_eq!(due.len(), 0, "连续 2 次失败后应恢复 600s 常规冷却");
    }

    #[test]
    fn i499_first_failure_with_stale_snapshot_dims_immediately() {
        let now = Utc::now();
        let stale_at = (now - chrono::Duration::seconds(QUOTA_STALE_CAP_SECONDS)).to_rfc3339();
        let stale_snap = old_snapshot(&stale_at);

        assert!(
            !should_buffer_first_failure(false, 1, Some(&stale_snap), now),
            "旧快照 >= 15 分钟时即使首次失败也应立即变暗"
        );
        assert!(
            !should_buffer_first_failure(false, 1, None, now),
            "无旧快照时首次失败应立即落盘错误"
        );
    }

    #[test]
    fn i499_recovery_resets_failure_streak_and_manual_fails_visibly() {
        let now = Utc::now();
        let fresh_at = (now - chrono::Duration::seconds(720)).to_rfc3339();
        let fresh_snap = old_snapshot(&fresh_at);

        // 手动刷新（is_manual = true）绝不缓冲/隐藏错误。
        assert!(!should_buffer_first_failure(
            true,
            1,
            Some(&fresh_snap),
            now
        ));

        let runtime = UsageRuntime::default();
        let key = "profile:agy-3";
        assert_eq!(runtime.record_failure(key), 1);
        runtime.record_success(key);
        assert_eq!(runtime.failure_streak(key), 0);
        // 恢复成功后再次失败重新从 1 计数。
        assert_eq!(runtime.record_failure(key), 1);
    }

    #[tokio::test]
    async fn i499_auto_refresh_buffers_first_failure_then_dims_on_second() {
        let mock = start_mock_upstream(0).await;
        let server = start_test_server().await;
        // 12 分钟前的干净旧快照（>= 600s 会被自动刷新触发，且 < 900s 处于缓冲窗内）。
        let old_at = (Utc::now() - chrono::Duration::seconds(720)).to_rfc3339();
        let clean_old = old_snapshot(&old_at);
        insert_kimi_profile(
            &server.state,
            mock.addr,
            "kimi-glitch",
            "mock401-glitch-tok",
            Utc::now().timestamp() + 3600,
            Some(clean_old.clone()),
        );

        let runtime = usage_runtime_for(&server.state);
        let target = RefreshTarget::Profile {
            id: "kimi-glitch".to_string(),
            agent: AgentKind::Kimi,
            snapshot: Some(clean_old.clone()),
        };

        // 第 1 次自动刷新失败：库内仍保持干净旧快照（error 为 None），streak == 1。
        process_one_target(&server.state, &runtime, target.clone(), false).await;
        let after_first = server
            .state
            .db
            .get_profile("kimi-glitch")
            .unwrap()
            .unwrap()
            .summary
            .quota
            .unwrap();
        assert!(
            after_first.error.is_none(),
            "第 1 次失败且旧快照 < 15m 不应标暗: {after_first:?}"
        );
        assert_eq!(after_first.updated_at, old_at);
        assert_eq!(runtime.failure_streak("profile:kimi-glitch"), 1);

        // 第 2 次连续自动刷新失败：落盘 error 变暗，streak == 2。
        process_one_target(&server.state, &runtime, target.clone(), false).await;
        let after_second = server
            .state
            .db
            .get_profile("kimi-glitch")
            .unwrap()
            .unwrap()
            .summary
            .quota
            .unwrap();
        assert!(
            after_second.error.is_some(),
            "第 2 次连续失败应落盘 error 变暗: {after_second:?}"
        );
        assert_eq!(after_second.updated_at, old_at);
        assert_eq!(runtime.failure_streak("profile:kimi-glitch"), 2);

        // 手动刷新（allow_oauth_refresh = true）即使重置 streak 后首次失败也立刻显错。
        runtime.record_success("profile:kimi-glitch");
        server
            .state
            .db
            .update_quota("kimi-glitch", &clean_old)
            .unwrap();
        process_one_target(&server.state, &runtime, target, true).await;
        let after_manual = server
            .state
            .db
            .get_profile("kimi-glitch")
            .unwrap()
            .unwrap()
            .summary
            .quota
            .unwrap();
        assert!(
            after_manual.error.is_some(),
            "手动刷新失败应立即显错: {after_manual:?}"
        );
    }
}
