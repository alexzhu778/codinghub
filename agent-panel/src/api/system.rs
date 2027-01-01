use super::{ApiError, AppState};
use crate::account_dirs::{
    resolve_account_dir, ACCOUNT_DIR_ENV, HOST_DEFAULT_DIR_SENTINEL, ZERO_COPY_AGENTS,
};
use crate::backup;
use crate::config::{detect_clis, is_agent_cli_installed, AppConfig};
use crate::crypto::CryptoService;
use crate::db::{Db, ProfileRow};
use crate::models::{
    ActiveDefaultInfo, ActiveProjectsResponse, AgentKind, AuthKind, BackupRecord, CliStatus,
    HerdrStatus, NetworkInfo, ProfileRuntimeSettings, ProfileSummary, RotateAgentCapability,
    RotateCapabilitiesResponse, RotateModelCapability, RuntimeModelOption, SecretPayload,
    SystemCounts, SystemOverview,
};
use crate::net_access::build_access_urls;
use crate::providers::provider_for;
use axum::{
    extract::{Path, Query, State},
    Json,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path as FsPath;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub async fn health(State(state): State<AppState>) -> Json<Value> {
    let herdr_connected = state.herdr.status().await.is_ok();
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "herdrConnected": herdr_connected,
        "authEnabled": state.config.token.is_some(),
    }))
}

/// I-043: retire `is_active_default` flags for agents whose CLI binary is no
/// longer installed, based on the already-probed `clis` table (binary name ->
/// installed, matched case-insensitively). Flag-only: profile rows survive,
/// only the default flag flips to 0. Returns the number of rows cleared.
pub fn reconcile_uninstalled_active_defaults(db: &Db, clis: &[CliStatus]) -> usize {
    let installed_by_binary: HashMap<String, bool> = clis
        .iter()
        .map(|cli| (cli.binary.to_lowercase(), cli.installed))
        .collect();

    let mut cleared = 0;
    for agent in AgentKind::ALL {
        let binary_key = agent.default_binary().to_lowercase();
        if installed_by_binary.get(binary_key.as_str()).copied() == Some(false) {
            match db.clear_active_default_for_agent(agent) {
                Ok(n) if n > 0 => {
                    cleared += n;
                    tracing::info!(
                        "I-043: agent '{}' CLI '{}' not installed -> cleared {} active-default flag(s)",
                        agent.as_str(),
                        binary_key,
                        n
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "I-043: failed to clear active default for '{}': {e}",
                    agent.as_str()
                ),
            }
        }
    }
    cleared
}

/// 074 S1 (T256) / D-021 补记：五家零拷贝平台「内置宿主默认目录固定坑位」
/// 的卡 id 前缀（如 `builtin-host-claude`）。内置坑位卡不可删除、由
/// [`reconcile_builtin_host_default_accounts`] 幂等自动建卡。
pub const BUILTIN_HOST_PROFILE_PREFIX: &str = "builtin-host-";

/// True 当 id 是内置宿主坑位卡（[`BUILTIN_HOST_PROFILE_PREFIX`] 前缀）。
/// 用户旧手动创建的主号卡（如 `kimi_or`）不命中，删除通道 100% 兼容。
pub fn is_builtin_host_profile_id(id: &str) -> bool {
    id.starts_with(BUILTIN_HOST_PROFILE_PREFIX)
}

/// 074 S1 (T256)：五家零拷贝平台「内置宿主默认目录固定坑位」幂等对账
/// （纯本地零网络；调用点：`main.rs` 启动一次 + `overview` 手动
/// `?refresh=1` 或首次缓存填充时）。对每一家 CLI 已安装的零拷贝平台，若库
/// 内尚无任何绑定宿主默认目录的 OAuth 卡（内置坑位卡或用户已有主号卡如
/// `kimi_or`），自动插入内置坑位卡 `builtin-host-<agent>`（零拷贝指针
/// payload，凭据永不入库），随即执行 1 次纯本地初始检查回填实时登录态
/// （宿主目录已登录直接 `valid`；缺目录仅给待登录引导，绝不报错崩溃）。
/// 返回新插入坑位卡数。
pub fn reconcile_builtin_host_default_accounts(
    db: &Db,
    crypto: &CryptoService,
    config: &AppConfig,
    clis: &[CliStatus],
) -> usize {
    let installed_by_binary: HashMap<String, bool> = clis
        .iter()
        .map(|cli| (cli.binary.to_lowercase(), cli.installed))
        .collect();

    let mut created = 0usize;
    for agent in ZERO_COPY_AGENTS.iter().copied() {
        let binary_key = agent.default_binary().to_lowercase();
        // 未安装平台绝不自动建卡（含探测表缺行的情况，从严不建）。
        if installed_by_binary.get(binary_key.as_str()).copied() != Some(true) {
            continue;
        }
        let builtin_id = format!("{}{}", BUILTIN_HOST_PROFILE_PREFIX, agent.as_str());
        let summaries = match db.list_profiles(Some(agent)) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(
                    "074: list profiles for '{}' failed, skip builtin reconcile: {e}",
                    agent.as_str()
                );
                continue;
            }
        };
        // 幂等 + 兼容用户已有主号卡：任一 OAuth 卡命中内置坑位 id，或解密
        // 后零 token 指针解析为宿主默认目录，即跳过建卡。
        let has_host_default = summaries.iter().any(|p| {
            p.auth_kind == AuthKind::OAuth
                && (is_builtin_host_profile_id(&p.id)
                    || db
                        .get_profile(&p.id)
                        .ok()
                        .flatten()
                        .and_then(|row| {
                            let encoded = String::from_utf8_lossy(&row.encrypted_payload);
                            crypto.decrypt_json::<SecretPayload>(&encoded).ok()
                        })
                        .and_then(|payload| {
                            resolve_account_dir(agent, &payload, &config.user_home)
                        })
                        .map(|resolved| matches!(resolved, Ok((_, true))))
                        .unwrap_or(false))
        });
        if has_host_default {
            continue;
        }
        // 零拷贝宿主默认指针 payload：Antigravity 写 `AGY_ACCOUNT_HOME =
        // __HOST_DEFAULT__`，其余四家写 `PANEL_ACCOUNT_DIR = __HOST_DEFAULT__`。
        let mut payload = SecretPayload::default();
        if agent == AgentKind::Antigravity {
            payload.extra_env.insert(
                crate::providers::antigravity::AGY_ACCOUNT_HOME_ENV.to_string(),
                crate::providers::antigravity::HOST_DEFAULT_HOME_SENTINEL.to_string(),
            );
        } else {
            payload.extra_env.insert(
                ACCOUNT_DIR_ENV.to_string(),
                HOST_DEFAULT_DIR_SENTINEL.to_string(),
            );
        }
        let name = match agent {
            AgentKind::Antigravity => "Antigravity 默认账号",
            AgentKind::Claude => "Claude Code 默认账号",
            AgentKind::Codex => "Codex CLI 默认账号",
            AgentKind::Kimi => "Kimi CLI 默认账号",
            _ => "Grok CLI 默认账号",
        };
        let encrypted = match crypto.encrypt_json(&payload) {
            Ok(encoded) => encoded.into_bytes(),
            Err(e) => {
                tracing::warn!(
                    "074: encrypt builtin host payload for '{}' failed: {e}",
                    agent.as_str()
                );
                continue;
            }
        };
        let now = Utc::now().to_rfc3339();
        let summary = ProfileSummary {
            id: builtin_id.clone(),
            agent,
            name: name.to_string(),
            auth_kind: AuthKind::OAuth,
            base_url: None,
            model: None,
            credential_hint: Some("宿主主号（默认目录）".to_string()),
            tags: Vec::new(),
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
            is_host_default: None,
            host_api_remnants: None,
        };
        if let Err(e) = db.insert_profile(&ProfileRow {
            summary,
            encrypted_payload: encrypted,
        }) {
            tracing::warn!(
                "074: insert builtin host card '{}' failed: {e}",
                builtin_id
            );
            continue;
        }
        created += 1;
        // 纯本地零网络初始检查回填实时登录态（复用面板 user_home 通道；
        // 缺目录返回待登录引导，绝不报错崩溃）。
        let result =
            crate::api::profiles::check_payload_with_panel_home(agent, &payload, &config.user_home);
        if let Err(e) = db.update_check_result(
            &builtin_id,
            &result.checked_at,
            &result.status,
            &result.message,
        ) {
            tracing::warn!(
                "074: backfill check result for '{}' failed: {e}",
                builtin_id
            );
        }
        // 初始检查若识别到账号邮箱（details.account，如 Claude），回填
        // credential_hint（不改密文 payload；同 AGY check 回填范式）。
        if let Some(email) = result
            .details
            .get("account")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            if let Ok(Some(fresh)) = db.get_profile(&builtin_id) {
                if fresh.summary.credential_hint.as_deref() != Some(email) {
                    // I-309：只窄写 credential_hint + updated_at，不再整行写回。
                    let _ = db.update_profile_credential_hint(
                        &builtin_id,
                        Some(email),
                        &Utc::now().to_rfc3339(),
                    );
                }
            }
        }
        tracing::info!(
            "074: agent '{}' CLI installed without a host-default OAuth card -> auto-inserted builtin pit '{}'",
            agent.as_str(),
            builtin_id
        );
    }
    created
}

/// I-043: startup-time variant of [`reconcile_uninstalled_active_defaults`]
/// that probes installation straight from `PATH` via
/// [`crate::config::is_agent_cli_installed`] instead of a probed CLI table,
/// so boot pays no version-probe cost. Returns the number of rows cleared.
pub fn reconcile_uninstalled_active_defaults_from_path(db: &Db) -> usize {
    let mut cleared = 0;
    for agent in AgentKind::ALL {
        if !is_agent_cli_installed(agent) {
            match db.clear_active_default_for_agent(agent) {
                Ok(n) if n > 0 => {
                    cleared += n;
                    tracing::info!(
                        "I-043: agent '{}' CLI not found on PATH -> cleared {} active-default flag(s)",
                        agent.as_str(),
                        n
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "I-043: failed to clear active default for '{}': {e}",
                    agent.as_str()
                ),
            }
        }
    }
    cleared
}

/// Query parameters for `GET /system/overview`. `?refresh=1|true|yes`
/// (case-insensitive) forces a fresh CLI probe through the permanent
/// in-memory cache (074 S1: `Duration::MAX`); any other value (including
/// `0`, empty, or absent) serves from cache with zero subprocess overhead.
/// The frontend seam calls `getOverview({ refresh: true })` which serializes
/// to `?refresh=1`, so the accepted value set must not be narrowed.
#[derive(Debug, Default, Deserialize)]
pub struct OverviewQuery {
    refresh: Option<String>,
}

impl OverviewQuery {
    fn is_refresh(&self) -> bool {
        match self.refresh.as_deref() {
            Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
            None => false,
        }
    }
}

/// Shared CLI-probe cache: `Some((probed_at, snapshot))` while a snapshot is
/// cached. Probing spawns host CLI processes, so dashboard polling must not
/// re-probe on every request; 074 S1: the TTL passed by
/// [`detect_clis_cached`] is `Duration::MAX` (permanent in-memory cache —
/// entries never expire, only an explicit `force_refresh` re-probes).
struct CliCache(Mutex<Option<(Instant, Vec<CliStatus>)>>);

/// Injectable cache logic: `now`/`ttl`/`probe_fn` are all parameters, so unit
/// tests exercise hit/expiry/force-refresh paths with fake clocks and probe
/// closures, never real host CLI detection.
fn get_or_probe_with<F: FnOnce() -> Vec<CliStatus>>(
    cache: &CliCache,
    now: Instant,
    ttl: Duration,
    force_refresh: bool,
    probe_fn: F,
) -> Vec<CliStatus> {
    let mut slot = cache.0.lock().expect("CLI cache mutex poisoned");
    if !force_refresh {
        if let Some((probed_at, snapshot)) = slot.as_ref() {
            if now.duration_since(*probed_at) < ttl {
                return snapshot.clone();
            }
        }
    }
    let snapshot = probe_fn();
    *slot = Some((now, snapshot.clone()));
    snapshot
}

fn cli_cache() -> &'static CliCache {
    static CACHE: OnceLock<CliCache> = OnceLock::new();
    CACHE.get_or_init(|| CliCache(Mutex::new(None)))
}

/// 074 S1：缓存当前是否已有快照（用于 overview 判定「首次缓存填充」）。
fn cli_cache_has_snapshot() -> bool {
    cli_cache()
        .0
        .lock()
        .expect("CLI cache mutex poisoned")
        .is_some()
}

/// Cached wrapper around [`crate::config::detect_clis`] with a permanent
/// in-memory TTL (074 S1 / D-021 补记：`Duration::MAX`——进程启动/首次探测后
/// 永不过期，平时切页/刷接口 0 ms 零子进程开销；仅 `force_refresh`（来自
/// `?refresh=1` 的「↻ 检测」）穿透重探并回填快照。启动预热见 `main.rs`。
pub fn detect_clis_cached(force_refresh: bool) -> Vec<CliStatus> {
    get_or_probe_with(
        cli_cache(),
        Instant::now(),
        Duration::MAX,
        force_refresh,
        detect_clis,
    )
}

pub async fn overview(
    State(state): State<AppState>,
    Query(query): Query<OverviewQuery>,
) -> Result<Json<SystemOverview>, ApiError> {
    let force_refresh = query.is_refresh();
    // 074 S1：记录本次探测前缓存是否已有快照（用于「首次缓存填充」判定：
    // 启动预热已填满时，普通请求不做坑位对账，仅 `?refresh=1` 触发）。
    let cache_pre_filled = cli_cache_has_snapshot();
    let clis = tokio::task::spawn_blocking(move || detect_clis_cached(force_refresh))
        .await
        .map_err(|e| ApiError::internal(format!("CLI detection task failed: {e}")))?;

    // I-043 + 074 S1：先归零已卸载平台的默认旗标；手动刷新（`?refresh=1`，
    // 即侧栏「↻ 检测」）或首次缓存填充时，同步幂等对账内置宿主默认坑位
    // （纯本地毫秒级）。随后再统计 profiles_total/profiles_by_agent，让
    // 新建坑位卡计入总数。运行态门禁：cfg(test) 跳过，离线集成测试绝不
    // 依赖宿主机 CLI 安装状态。
    if !cfg!(test) {
        reconcile_uninstalled_active_defaults(&state.db, &clis);
        if force_refresh || !cache_pre_filled {
            reconcile_builtin_host_default_accounts(
                &state.db,
                &state.crypto,
                &state.config,
                &clis,
            );
        }
    }

    let socket_path = state.herdr.socket_path().display().to_string();
    let (herdr, running_instances) = match state.herdr.status().await {
        Ok(status_val) => {
            let live_from_status = status_val
                .get("live")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let live_count = match live_from_status {
                Some(n) => n,
                None => state
                    .herdr
                    .list_terminals(false)
                    .await
                    .map(|v| v.len())
                    .unwrap_or(0),
            };
            (
                HerdrStatus {
                    connected: true,
                    socket_path,
                    message: status_val
                        .get("version")
                        .and_then(Value::as_str)
                        .map(|v| format!("herdr-core v{v}")),
                },
                live_count,
            )
        }
        Err(e) => (
            HerdrStatus {
                connected: false,
                socket_path,
                message: Some(e.to_string()),
            },
            0,
        ),
    };

    let (profiles_total, profiles_by_agent) = state.db.count_profiles_by_agent()?;
    let backups_total = state.db.count_backups()?;

    let mut active_defaults = HashMap::new();
    let user_home = state.config.user_home.clone();
    let live_summaries = tokio::task::spawn_blocking(move || {
        let mut map = HashMap::new();
        for agent in AgentKind::ALL {
            let provider = provider_for(agent);
            map.insert(agent, provider.detect_live_summary(&user_home));
        }
        map
    })
    .await
    .map_err(|e| ApiError::internal(format!("live detection task failed: {e}")))?;

    for agent in AgentKind::ALL {
        let active_profile = state.db.get_active_default(agent)?;
        let (detected_live, live_summary) = live_summaries
            .get(&agent)
            .cloned()
            .unwrap_or((false, "未检测到默认鉴权".to_string()));

        let info = ActiveDefaultInfo {
            profile_id: active_profile.as_ref().map(|p| p.id.clone()),
            profile_name: active_profile.as_ref().map(|p| p.name.clone()),
            detected_live,
            summary: live_summary,
        };
        active_defaults.insert(agent, info);
    }

    let network = NetworkInfo {
        bind_host: state.config.host.clone(),
        port: state.config.port,
        allowed_cidrs: state.config.allowlist.cidr_strings(),
        access_urls: build_access_urls(&state.config.host, state.config.port),
    };

    Ok(Json(SystemOverview {
        version: env!("CARGO_PKG_VERSION").to_string(),
        data_dir: state.config.data_dir.display().to_string(),
        clis,
        herdr,
        counts: SystemCounts {
            profiles_total,
            profiles_by_agent,
            running_instances,
            backups_total,
        },
        active_defaults,
        network,
    }))
}

pub async fn active_projects(
    State(state): State<AppState>,
) -> Result<Json<ActiveProjectsResponse>, ApiError> {
    let projects = crate::sessions::read_active_project_entries(&state.config.user_home);
    Ok(Json(ActiveProjectsResponse { projects }))
}

pub async fn list_backups(State(state): State<AppState>) -> Result<Json<Vec<BackupRecord>>, ApiError> {
    let backups = state.db.list_backups()?;
    Ok(Json(backups))
}

// Legacy `backup::restore_backup` entrypoint (data_dir inferred from the
// backup dir) retained for compatibility with existing callers/tests; the
// HTTP handler below always goes through `restore_backup_in` with the
// explicit data dir so account-api backups restore to their recorded root.
#[allow(dead_code)]
fn restore_backup_legacy_shim(backup: &BackupRecord, user_home: &FsPath) -> anyhow::Result<()> {
    backup::restore_backup(backup, user_home)
}

pub async fn restore_backup(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let backup = state
        .db
        .get_backup(&id)?
        .ok_or_else(|| ApiError::not_found(format!("backup {id} not found")))?;

    let backup_clone = backup.clone();
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        backup::restore_backup_in(&backup_clone, &user_home, Some(&data_dir))
    })
        .await
        .map_err(|e| ApiError::internal(format!("restore task failed: {e}")))??;

    Ok(Json(json!({
        "restored": true,
        "backup": backup,
    })))
}

// ---- I-029 / I-047: read-only rotate capabilities (S1 → S4 contract) ----
// Zero network, zero secrets: the endpoint and the atomic
// `<data_dir>/rotate-capabilities.json` snapshot only ever combine the CLI
// install state, the active-default profile summary, the persisted
// `cached_models_json` column, and (for Kimi) the host `config.toml`
// `[models]` table.

/// C231 / I-215: the rotate ("换 Agent 重生") candidate list is generated from
/// configuration instead of a hard-coded platform array:
/// `scripts/engines.json` — whose `seat` field `gen-engines.mjs` copies from
/// `config/agents/*.toml` — decides who may be a seat engine, and the
/// definition files supply `display_name`, `registry_order`, and whether the
/// CLI exposes an effort flag/format.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RotatePlatform {
    agent: AgentKind,
    engine: String,
    label: String,
    supports_effort_cli: bool,
}

/// Build the rotate candidate list from the active engine registry + agent
/// definitions. Engines with `seat = false` (zcode) or without a panel
/// `AgentKind` mapping never become candidates; entries are ordered by the
/// definition files' `registry_order` (ties broken by engine id).
fn rotate_platforms_for_paths(data_dir: &FsPath, user_home: &FsPath) -> Vec<RotatePlatform> {
    let table = crate::engines::load_for_paths(data_dir, user_home)
        .unwrap_or_else(|_| crate::engines::load_default());
    let mut ordered: Vec<(i64, String, RotatePlatform)> = Vec::new();
    for spec in table.seat_specs() {
        let Ok(agent) = spec.id.parse::<AgentKind>() else {
            continue;
        };
        let meta = crate::agent_config::load_agent_config(&spec.id, data_dir, user_home);
        // The definition file stays the seat authority (`engines.json` is
        // generated from it): a seat-less definition is never a candidate.
        if !meta.is_seat_engine() {
            continue;
        }
        let supports_effort_cli = meta.declares_effort_cli() || spec.effort_flag.is_some();
        ordered.push((
            meta.registry_order.unwrap_or(i64::MAX),
            spec.id.clone(),
            RotatePlatform {
                agent,
                engine: spec.id.clone(),
                label: meta.display_name.clone(),
                supports_effort_cli,
            },
        ));
    }
    ordered.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    ordered
        .into_iter()
        .map(|(_, _, platform)| platform)
        .collect()
}

/// D-044: omp left the panel configuration system (`panel_config = false`) and
/// usually has no DB card, so a real host installation exposes the read-only
/// host-default rotate entry. The probe is strict (`~/.omp/agent` must contain
/// a real host trace) so empty/isolated homes never grow a phantom entry.
fn omp_host_agent_dir_present(user_home: &FsPath) -> bool {
    let agent_dir = user_home.join(".omp").join("agent");
    ["config.yml", "auth.json", "agent.db"]
        .iter()
        .any(|name| agent_dir.join(name).is_file())
}


/// Install gate for the double filter. I-043-style runtime gating: under
/// `cargo test` it short-circuits to `true` so offline integration tests
/// never depend on the host's CLI installation state (same convention as
/// `ensure_agent_installed_for_activate`). Production checks the real PATH
/// (plus the Kimi Code v2 bundled binary fallback).
fn rotate_cli_installed(agent: AgentKind) -> bool {
    if cfg!(test) {
        return true;
    }
    is_agent_cli_installed(agent)
}

fn rotate_model_from_option(
    caps: &crate::models::AgentRuntimeCapabilities,
    option: &RuntimeModelOption,
    rt_settings: Option<&ProfileRuntimeSettings>,
) -> RotateModelCapability {
    // I-051：`Some(levels)` 逐字采用（空 `Some([])` 仍是「无思考档位」，如
    // Antigravity Orchestrator）；`None`（未知）才回落平台档位：优先逐模型
    // 档位，空则全局档位。Stage-088 S8: the ladder itself now comes from the
    // card-auth-aware TOML capability matrix.
    let efforts = match option.reasoning_levels.as_ref() {
        Some(levels) => levels.clone(),
        None => {
            if !caps.per_model_thinking_levels.is_empty() {
                caps.per_model_thinking_levels.clone()
            } else {
                caps.thinking_levels.clone()
            }
        }
    };
    // I-051：defaultEffort 优先取该卡运行配置的逐模型覆盖（忽略大小写匹配
    // 模型 id），无覆盖时保持模型自身 default_effort（Kimi 由宿主
    // config.toml 兑底注入，见 `kimi_rotate_models`）。
    let default_effort = rt_settings.and_then(|settings| {
        settings
            .model_thinking_levels
            .iter()
            .find(|(model, level)| {
                model.eq_ignore_ascii_case(&option.id) && !level.trim().is_empty()
            })
            .map(|(_, level)| level.trim().to_string())
    });
    RotateModelCapability {
        id: option.id.clone(),
        label: option.name.clone().unwrap_or_else(|| option.id.clone()),
        efforts,
        default_effort,
    }
}

/// Kimi models for the snapshot: the shared I-051 chain resolves the source
/// (host `config.toml` -> persisted cache -> decrypted snapshot), then the
/// host `config.toml` per-model `default_effort` — still readable at snapshot
/// time — is overlaid beneath the card's own runtime overrides.
fn kimi_rotate_models(
    caps: &crate::models::AgentRuntimeCapabilities,
    env_dir: Option<&FsPath>,
    resolved: Vec<RuntimeModelOption>,
    rt_settings: Option<&ProfileRuntimeSettings>,
) -> Vec<RotateModelCapability> {
    // Stage 166 (M2-1): 严禁向宿主 `KimiProvider::resolve_live_dir(user_home)` 回落读取；
    // 仅从调用方显式解析出的本环境目录 `env_dir/config.toml` 叠加 `default_effort`。
    let dir_defaults: std::collections::HashMap<String, String> = env_dir
        .and_then(|dir| std::fs::read_to_string(dir.join(crate::providers::kimi::CONFIG_FILE_KEY)).ok())
        .map(|toml_str| {
            crate::api::profiles::kimi_models_from_config_toml(&toml_str)
                .into_iter()
                .filter_map(|c| {
                    c.default_effort
                        .map(|eff| (c.option.id.to_ascii_lowercase(), eff))
                })
                .collect()
        })
        .unwrap_or_default();
    resolved
        .into_iter()
        .map(|option| {
            let mut cap = rotate_model_from_option(caps, &option, rt_settings);
            if cap.default_effort.is_none() {
                if let Some(eff) = dir_defaults.get(&option.id.to_ascii_lowercase()) {
                    cap.default_effort = Some(eff.clone());
                }
            }
            cap
        })
        .collect()
}

fn resolve_kimi_own_env_dir(
    crypto: &CryptoService,
    row: &crate::db::ProfileRow,
    user_home: &FsPath,
) -> Option<std::path::PathBuf> {
    if is_builtin_host_profile_id(&row.summary.id) {
        return Some(crate::providers::kimi::KimiProvider::resolve_live_dir(user_home));
    }
    if let Ok(payload) = crate::api::profiles::decrypt_row_payload_with(crypto, row) {
        if let Some(Ok((dir, _is_host))) =
            crate::account_dirs::resolve_account_dir(AgentKind::Kimi, &payload, user_home)
        {
            return Some(dir);
        }
    }
    if row.summary.auth_kind == AuthKind::LiveSnapshot {
        return Some(crate::providers::kimi::KimiProvider::resolve_live_dir(user_home));
    }
    None
}

/// 邮箱 token 判定（与 `agy_usage::contains_email_token` 同一定义）：
/// 空白分隔 token 含 `@` 且两侧均非空（形如 `非空白@非空白`）。
fn is_email_token(token: &str) -> bool {
    match token.split_once('@') {
        Some((local, domain)) => !local.is_empty() && !domain.is_empty(),
        None => false,
    }
}

/// 剥掉「内层去首尾空白后恰为一个邮箱 token 且无内部空白」的括号组
/// （`(...)` / `（...）` / `<...>`，各剥一层、不嵌套），例如
/// `kimi (user@example.com)` → `kimi`。
fn strip_bracketed_email_groups(input: &str) -> String {
    const PAIRS: [(char, char); 3] = [('(', ')'), ('（', '）'), ('<', '>')];
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if let Some((_, close)) = PAIRS.iter().find(|(open, _)| *open == c) {
            if let Some(offset) = chars[i + 1..].iter().position(|&ch| ch == *close) {
                let inner: String = chars[i + 1..i + 1 + offset].iter().collect();
                let trimmed = inner.trim();
                if !trimmed.is_empty()
                    && !trimmed.chars().any(char::is_whitespace)
                    && is_email_token(trimmed)
                {
                    i += offset + 2; // 跳过整个括号组（含开闭括号）
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// I-056 / V1-001：能力清单 `profileName` 输出脱敏 —— 剥掉「紧邻包裹邮箱的
/// 括号组」（`(...)` / `（...）` / `<...>`）与剩余裸邮箱 token，压缩多余空白
/// 与只剩括号字符的孤立分隔符；结果为空则回退 `fallback_label`（平台显示名）。
/// 只脱敏输出：DB 存储的 `summary.name` 一律不动。
/// 例：`"kimi (user@example.com)"` → `"kimi"`；`"user@example.com"` →
/// `fallback_label`；`"Work (a@b.cn) prod"` → `"Work prod"`。
pub fn sanitize_rotate_profile_name(raw: &str, fallback_label: &str) -> String {
    let stripped = strip_bracketed_email_groups(raw);
    let mut kept: Vec<&str> = stripped
        .split_whitespace()
        .filter(|token| !is_email_token(token))
        .collect();
    // 孤立分隔符：内层邮箱被剥掉后只剩括号字符的 token（如 `()`）丢弃；
    // 含任何非括号字符的 token（如 `(draft)`）一律保留。
    kept.retain(|token| {
        !token
            .chars()
            .all(|c| matches!(c, '(' | ')' | '（' | '）' | '<' | '>'))
    });
    let cleaned = kept.join(" ");
    if cleaned.is_empty() {
        fallback_label.to_string()
    } else {
        cleaned
    }
}

/// Build the read-only capability list (048 signature kept; thin delegate
/// over [`build_rotate_capabilities_response_with_data_dir`] passing
/// `data_dir: None` so existing unit tests keep the exact 048 behavior).
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_rotate_capabilities_response(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    cli_installed: &dyn Fn(AgentKind) -> bool,
) -> anyhow::Result<RotateCapabilitiesResponse> {
    build_rotate_capabilities_response_with_data_dir(db, crypto, user_home, None, cli_installed)
}

/// Stage-049 data_dir-aware variant: `Some(data_dir)` makes the Pi entry
/// strictly consume the saved global config
/// (`<data_dir>/pi-family-runtime-settings.json`, key `"pi"`) instead of
/// aggregating per-card model lists; `None` keeps the exact 048 behavior
/// (existing unit tests keep compiling against the original signature).
pub fn build_rotate_capabilities_response_with_data_dir(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
    cli_installed: &dyn Fn(AgentKind) -> bool,
) -> anyhow::Result<RotateCapabilitiesResponse> {
    let mut agents = Vec::new();
    let resolve_data_dir = data_dir.unwrap_or_else(|| FsPath::new(""));
    for platform in rotate_platforms_for_paths(resolve_data_dir, user_home) {
        let agent = platform.agent;
        let engine = platform.engine;
        let label = platform.label;
        let supports_effort_cli = platform.supports_effort_cli;
        if !cli_installed(agent) {
            continue;
        }
        // C027: Pi aggregates every currently-live API-key card (same
        // provider_id mutex per annotate, default card first) and qualifies
        // each model id `<provider_id>/<model_id>` so same-named models of
        // different vendors (e.g. zai-coding-cn/glm-5.3-flash vs
        // opencode-go/glm-5.3-flash) can never shadow each other.
        // Stage-049: when a saved global config exists, its enabled_models
        // are the ONLY models emitted (strictly filtered to providers still
        // live per the shared annotate judgment — "不加就空").
        if agent == AgentKind::Pi {
            if let Some(capability) = build_pi_rotate_capability(
                db,
                crypto,
                user_home,
                data_dir,
                &engine,
                &label,
                supports_effort_cli,
            )? {
                agents.push(capability);
            }
            continue;
        }
        let active_default = db.get_active_default(agent)?;
        // D-044: omp left the panel configuration system, so it typically has
        // no DB card; a real host installation still qualifies as a rotate
        // target and is emitted as the read-only host-default entry. The host
        // trace probe keeps empty/isolated homes (unit-test tempdirs included)
        // completely free of phantom omp entries.
        if active_default.is_none()
            && agent == AgentKind::Omp
            && omp_host_agent_dir_present(user_home)
        {
            let capabilities = crate::api::profiles::runtime_capabilities_for_paths(
                agent,
                None,
                None,
                data_dir.unwrap_or_else(|| FsPath::new("")),
                user_home,
            );
            let omp_rec = db.get_env_model("omp", "builtin-host-omp").ok().flatten();
            let omp_models: Vec<RotateModelCapability> = omp_rec
                .as_ref()
                .map(|rec| {
                    rec.models
                        .iter()
                        .map(|opt| rotate_model_from_option(&capabilities, opt, None))
                        .collect()
                })
                .unwrap_or_default();
            let omp_configured = omp_rec.as_ref().map(|r| r.configured).unwrap_or(false);
            let omp_profiles = if omp_models.is_empty() && !omp_configured {
                Vec::new()
            } else {
                vec![crate::models::RotateProfileCapability {
                    profile_id: "builtin-host-omp".to_string(),
                    profile_name: "OMP 宿主机默认".to_string(),
                    auth_kind: "host".to_string(),
                    is_active_default: true,
                    is_host_default: true,
                    authed: omp_configured || !omp_models.is_empty(),
                    default_model: omp_models.first().map(|m| m.id.clone()),
                    default_effort: None,
                    models: omp_models.clone(),
                }]
            };
            agents.push(RotateAgentCapability {
                agent,
                engine,
                label,
                binary: agent.default_binary().to_string(),
                installed: true,
                profile_id: Some("builtin-host-omp".to_string()),
                profile_name: Some("OMP 宿主机默认".to_string()),
                auth_kind: "host".to_string(),
                default_model: omp_models.first().map(|m| m.id.clone()),
                default_effort: None,
                supports_effort_cli,
                models: omp_models,
                profiles: omp_profiles,
            });
            continue;
        }
        // Stage 165 (C2): 彻底过滤单目录原生引擎已废弃的 AuthKind::LiveSnapshot（如 OpenCode-live）。
        let is_retired_live = |ak: AuthKind| ak == AuthKind::LiveSnapshot && is_single_dir_native_agent(agent);
        let all_agent_profiles: Vec<ProfileSummary> = db
            .list_profiles(Some(agent))
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !is_retired_live(p.auth_kind))
            .collect();
        let had_retired_live_snapshot = active_default
            .as_ref()
            .is_some_and(|s| is_retired_live(s.auth_kind));
        let active_default = active_default.filter(|s| !is_retired_live(s.auth_kind));

        // Stage 165 (C2 / C3): 单目录原生引擎统一输出 `builtin-host-<agent>`（auth_kind = "host"），
        // 并按需做零网络 `mtime` 轻量校验更新零密钥元数据缓存。
        if active_default.is_none() && is_single_dir_native_agent(agent) {
            let env_rec = ensure_native_env_model_scanned_sync(db, crypto, agent, user_home, data_dir);
            if env_rec.configured || !env_rec.models.is_empty() || had_retired_live_snapshot {
                let capabilities = crate::api::profiles::runtime_capabilities_for_paths(
                    agent,
                    None,
                    None,
                    data_dir.unwrap_or_else(|| FsPath::new("")),
                    user_home,
                );
                let host_models: Vec<RotateModelCapability> = env_rec
                    .models
                    .iter()
                    .map(|opt| rotate_model_from_option(&capabilities, opt, None))
                    .collect();
                let builtin_id = format!("builtin-host-{}", agent.as_str());
                let builtin_name = format!("{} 原生环境", label);
                let profile_cap = crate::models::RotateProfileCapability {
                    profile_id: builtin_id.clone(),
                    profile_name: builtin_name.clone(),
                    auth_kind: "host".to_string(),
                    is_active_default: true,
                    is_host_default: true,
                    authed: env_rec.configured,
                    default_model: host_models.first().map(|m| m.id.clone()),
                    default_effort: None,
                    models: host_models.clone(),
                };
                agents.push(RotateAgentCapability {
                    agent,
                    engine,
                    label,
                    binary: agent.default_binary().to_string(),
                    installed: true,
                    profile_id: Some(builtin_id),
                    profile_name: Some(builtin_name),
                    auth_kind: "host".to_string(),
                    default_model: profile_cap.default_model.clone(),
                    default_effort: None,
                    supports_effort_cli,
                    models: host_models,
                    profiles: vec![profile_cap],
                });
            }
            continue;
        }
        let Some(summary) = active_default else {
            continue;
        };
        let profile_name = sanitize_rotate_profile_name(&summary.name, &label);
        let rt_settings = summary.runtime_settings.clone();
        // Stage-088 S8: the rotation ladder is auth-kind aware; Pi additionally
        // observes the read-only pi-subagents probe.
        let pi_subagents_installed = (agent == AgentKind::Pi).then(|| {
            crate::providers::pi::detect_pi_subagents_in_agent_dir(
                &crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi),
            )
            .installed
        });
        let capabilities = crate::api::profiles::runtime_capabilities_for_paths(
            agent,
            Some(summary.auth_kind),
            pi_subagents_installed,
            data_dir.unwrap_or_else(|| FsPath::new("")),
            user_home,
        );
        // I-051 + Stage 165 (B3): 为每个可用 profile 独立解析其所属环境目录的精确模型列表，
        // Kimi/Grok 未配置空副本（authed == false）从可用目标中排除。
        let mut profile_caps: Vec<crate::models::RotateProfileCapability> = Vec::new();
        for psum in &all_agent_profiles {
            let Ok(Some(prow)) = db.get_profile(&psum.id) else {
                continue;
            };
            let (is_host_default, authed) =
                inspect_profile_env_auth_status(agent, crypto, &prow, user_home);
            if matches!(agent, AgentKind::Kimi | AgentKind::Grok) && !authed {
                continue;
            }
            let p_caps = crate::api::profiles::runtime_capabilities_for_paths(
                agent,
                Some(psum.auth_kind),
                pi_subagents_installed,
                data_dir.unwrap_or_else(|| FsPath::new("")),
                user_home,
            );
            let p_rt = psum.runtime_settings.clone();
            let resolved = if agent != AgentKind::Antigravity {
                db.get_env_model(agent.as_str(), &psum.id)
                    .ok()
                    .flatten()
                    .filter(|rec| !rec.models.is_empty())
                    .map(|rec| rec.models)
                    .unwrap_or_else(|| {
                        crate::api::profiles::resolve_profile_available_models_with_data_dir(
                            db,
                            crypto,
                            user_home,
                            data_dir,
                            &prow,
                        )
                        .unwrap_or_default()
                    })
            } else {
                crate::api::profiles::resolve_profile_available_models_with_data_dir(
                    db,
                    crypto,
                    user_home,
                    data_dir,
                    &prow,
                )
                .unwrap_or_default()
            };
            let p_models: Vec<RotateModelCapability> = match agent {
                AgentKind::Kimi => {
                    kimi_rotate_models(&p_caps, resolve_kimi_own_env_dir(crypto, &prow, user_home).as_deref(), resolved, p_rt.as_ref())
                }
                _ => resolved
                    .iter()
                    .map(|option| rotate_model_from_option(&p_caps, option, p_rt.as_ref()))
                    .collect(),
            };
            let p_default_model = p_rt
                .as_ref()
                .and_then(|s| s.default_model.as_deref())
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .or_else(|| psum.model.as_deref().map(str::trim).filter(|m| !m.is_empty()))
                .map(str::to_string);
            let p_default_effort = p_rt
                .as_ref()
                .and_then(|s| s.default_thinking_level.clone());
            profile_caps.push(crate::models::RotateProfileCapability {
                profile_id: psum.id.clone(),
                profile_name: sanitize_rotate_profile_name(&psum.name, &label),
                auth_kind: psum.auth_kind.as_str().to_string(),
                is_active_default: psum.id == summary.id,
                is_host_default,
                authed,
                default_model: p_default_model,
                default_effort: p_default_effort,
                models: p_models,
            });
        }

        let models = match db.get_profile(&summary.id)? {
            Some(row) => {
                let resolved = crate::api::profiles::resolve_profile_available_models_with_data_dir(
                    db,
                    crypto,
                    user_home,
                    data_dir,
                    &row,
                )
                .unwrap_or_default();
                match agent {
                    AgentKind::Kimi => {
                        kimi_rotate_models(&capabilities, resolve_kimi_own_env_dir(crypto, &row, user_home).as_deref(), resolved, rt_settings.as_ref())
                    }
                    _ => resolved
                        .iter()
                        .map(|option| {
                            rotate_model_from_option(&capabilities, option, rt_settings.as_ref())
                        })
                        .collect(),
                }
            }
            None => Vec::new(),
        };
        // B5-09: the runtime-settings default model wins over the legacy
        // summary model; Antigravity additionally validates the candidate
        // against its model cache (I-135) and drops the default effort
        // together with an invalid candidate.
        let runtime_default_model = rt_settings
            .as_ref()
            .and_then(|settings| settings.default_model.as_deref())
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let model_candidate = runtime_default_model
            .or_else(|| summary.model.as_deref().map(str::trim).filter(|m| !m.is_empty()));
        let effective_default_model = if agent == AgentKind::Antigravity {
            model_candidate
                .filter(|m| {
                    crate::api::profiles::is_agy_model_valid_in_cache(
                        data_dir,
                        &summary.id,
                        summary.cached_models.as_deref(),
                        m,
                    )
                })
                .map(str::to_string)
        } else {
            model_candidate.map(str::to_string)
        };
        let effective_default_effort = if agent == AgentKind::Antigravity
            && effective_default_model.is_none()
            && model_candidate.is_some()
        {
            None
        } else {
            summary
                .runtime_settings
                .as_ref()
                .and_then(|settings| settings.default_thinking_level.clone())
        };
        agents.push(RotateAgentCapability {
            agent,
            engine,
            label,
            binary: agent.default_binary().to_string(),
            installed: true,
            profile_id: Some(summary.id.clone()),
            profile_name: Some(profile_name),
            auth_kind: summary.auth_kind.as_str().to_string(),
            default_model: effective_default_model,
            default_effort: effective_default_effort,
            supports_effort_cli,
            models,
            profiles: profile_caps,
        });
    }
    Ok(RotateCapabilitiesResponse {
        updated_at: Utc::now().to_rfc3339(),
        agents,
    })
}

/// C027: one Pi model entry with the provider-qualified id, vendor-tagged
/// label (`<name> · <provider_id>`) and per-card default effort resolved by
/// the qualified id first, then the bare id (the card's runtime overrides
/// may be stored under either spelling).
fn pi_rotate_model_capability(
    caps: &crate::models::AgentRuntimeCapabilities,
    option: &RuntimeModelOption,
    provider_id: &str,
    rt_settings: Option<&ProfileRuntimeSettings>,
) -> RotateModelCapability {
    let bare_id = option
        .id
        .rsplit_once('/')
        .map(|(_, bare)| bare)
        .unwrap_or(&option.id);
    let qualified_id = if option.id.contains('/') || provider_id.is_empty() {
        option.id.clone()
    } else {
        format!("{provider_id}/{}", option.id)
    };
    // Efforts reuse the shared rotation rules (Some(levels) verbatim; None
    // falls back to the Pi platform ladder).
    let mut capability = rotate_model_from_option(
        caps,
        &RuntimeModelOption {
            id: qualified_id.clone(),
            ..option.clone()
        },
        rt_settings,
    );
    if capability.default_effort.is_none() {
        if let Some(settings) = rt_settings {
            let lookup = |id: &str| {
                settings
                    .model_thinking_levels
                    .iter()
                    .find(|(model, level)| {
                        model.eq_ignore_ascii_case(id) && !level.trim().is_empty()
                    })
                    .map(|(_, level)| level.trim().to_string())
            };
            if let Some(level) = lookup(bare_id) {
                capability.default_effort = Some(level);
            }
        }
    }
    capability.id = qualified_id;
    let display = option
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| bare_id.to_string());
    capability.label = if provider_id.is_empty() {
        display
    } else {
        format!("{display} · {provider_id}")
    };
    capability
}

/// C027: Pi capability entry aggregating all currently-live API-key cards
/// (single shared annotate judgment: same `provider_id` contributes at most
/// one card; the active-default card sorts first, then newest `updated_at`,
/// then smallest `id`). With no live hit the active-default Pi card is used
/// as the sole fallback card. Every model id is qualified
/// `<provider_id>/<model_id>` (ids already containing `/` stay verbatim) and
/// deduplicated by qualified id in card order. `None` when Pi has neither
/// live cards nor an active default.
/// I-164: host OAuth subscription providers (read-only `auth.json` `oauth`
/// entries in the Pi dir) additionally qualify — alone (host-OAuth fallback
/// entry), alongside a saved global config (unioned into the live-provider
/// filter), or alongside live API cards with no saved global config
/// (catalog models appended). `None` only when there is no card, no active
/// default, and no OAuth provider.
fn build_pi_rotate_capability(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
    engine: &str,
    label: &str,
    supports_effort_cli: bool,
) -> anyhow::Result<Option<RotateAgentCapability>> {
    // I-164: read-only host OAuth providers from the Pi dir (never tokens).
    let pi_dir = crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi);
    let oauth_providers = crate::providers::pi::read_pi_auth_oauth_providers_in(&pi_dir);
    let mut summaries = db.list_profiles(Some(AgentKind::Pi))?;
    crate::api::profiles::annotate_pi_live_status_with(db, crypto, user_home, &mut summaries);
    let mut cards: Vec<ProfileSummary> = summaries
        .iter()
        .filter(|p| {
            p.agent == AgentKind::Pi
                && p.auth_kind == AuthKind::ApiKey
                && p.pi_live_enabled == Some(true)
        })
        .cloned()
        .collect();
    // I-164 scenario 1: no live card and no active default — only the
    // host-OAuth fallback entry qualifies (when OAuth providers exist).
    let mut oauth_host_only = false;
    if cards.is_empty() {
        match db.get_active_default(AgentKind::Pi)? {
            Some(default) => {
                // Reuse the annotated copy of the fallback card so its
                // `pi_provider_id` is already resolved (qualification needs it).
                let annotated = summaries
                    .iter()
                    .find(|p| p.id == default.id)
                    .cloned()
                    .unwrap_or(default);
                // B5-09: a non-live (unmounted) active-default card must not
                // mask valid host OAuth metadata — when OAuth providers
                // exist, the host-OAuth entry wins over the stale card.
                let fallback_is_live = annotated.pi_live_enabled == Some(true);
                if !fallback_is_live && !oauth_providers.is_empty() {
                    oauth_host_only = true;
                } else {
                    cards.push(annotated);
                }
            }
            None => {
                if oauth_providers.is_empty() {
                    return Ok(None);
                }
                oauth_host_only = true;
            }
        }
    } else {
        cards.sort_by(|a, b| {
            b.is_active_default
                .cmp(&a.is_active_default)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let pi_subagents_installed =
        crate::providers::pi::detect_pi_subagents_in_agent_dir(&pi_dir).installed;
    let (profile_id, profile_name, auth_kind, capabilities) = if oauth_host_only {
        (
            Some("pi-host-oauth".to_string()),
            Some("Pi 本机 OAuth 订阅".to_string()),
            "oauth".to_string(),
            crate::api::profiles::runtime_capabilities_for_paths(
                AgentKind::Pi,
                Some(AuthKind::OAuth),
                Some(pi_subagents_installed),
                data_dir.unwrap_or_else(|| FsPath::new("")),
                user_home,
            ),
        )
    } else {
        let first = &cards[0];
        (
            Some(first.id.clone()),
            Some(sanitize_rotate_profile_name(&first.name, label)),
            first.auth_kind.as_str().to_string(),
            crate::api::profiles::runtime_capabilities_for_paths(
                AgentKind::Pi,
                Some(first.auth_kind),
                Some(pi_subagents_installed),
                data_dir.unwrap_or_else(|| FsPath::new("")),
                user_home,
            ),
        )
    };
    // Stage-049: with a saved global Pi config, models come STRICTLY from its
    // enabled_models (capped at MAX_GLOBAL_ENABLED_MODELS), filtered to
    // providers still live per the shared annotate judgment; an empty enabled
    // list emits an empty model list ("不加就空"). default_model /
    // default_effort / per-model default_effort all come from the global
    // config. The live/active-default card set above still provides the
    // entry metadata (profileId / profileName / authKind) exactly as before.
    if let Some(global) = data_dir.and_then(|dir| {
        crate::api::profiles::load_global_pi_family_runtime_settings(dir, AgentKind::Pi)
    }) {
        let mut live_providers: std::collections::BTreeSet<String> = summaries
            .iter()
            .filter(|p| p.pi_live_enabled == Some(true))
            .filter_map(|p| p.pi_provider_id.clone())
            .collect();
        // I-164 scenario 2: saved-global enabled OAuth models (no API card)
        // pass the same live-provider filter as live API-card providers.
        live_providers.extend(oauth_providers.iter().cloned());
        // Stage 156 (S1c): 对存在非空活跃 API 卡 cached_models 约束的 provider，
        // 过滤已下线的陈旧模型并优先使用当前卡最新显示名（OAuth 及无 cached_models 约束的卡零回归）。
        let mut live_card_models: std::collections::HashMap<String, Vec<RuntimeModelOption>> =
            std::collections::HashMap::new();
        for summary in summaries
            .iter()
            .filter(|p| p.pi_live_enabled == Some(true) && p.auth_kind == AuthKind::ApiKey)
        {
            let Some(pid) = summary.pi_provider_id.as_deref() else {
                continue;
            };
            let Some(cached) = summary.cached_models.as_ref().filter(|v| !v.is_empty()) else {
                continue;
            };
            let entry = live_card_models.entry(pid.to_string()).or_default();
            for opt in cached {
                let id = opt.id.trim();
                if id.is_empty() {
                    continue;
                }
                let qualified = if id.contains('/') {
                    id.to_string()
                } else {
                    format!("{pid}/{id}")
                };
                if !entry.iter().any(|e| e.id.eq_ignore_ascii_case(&qualified)) {
                    entry.push(RuntimeModelOption {
                        id: qualified,
                        ..opt.clone()
                    });
                }
            }
        }
        let mut models: Vec<RotateModelCapability> = Vec::new();
        for mut option in global
            .enabled_models
            .clone()
            .unwrap_or_default()
            .into_iter()
            .take(crate::api::profiles::MAX_GLOBAL_ENABLED_MODELS)
        {
            // Global-config ids are stored provider-qualified; entries whose
            // provider is no longer live are silently dropped (移除厂商自动过滤).
            let provider_id = option.id.split_once('/').map(|(pid, _)| pid);
            let Some(provider_id) = provider_id else {
                continue;
            };
            if !live_providers.contains(provider_id) {
                continue;
            }
            if let Some(card_opts) = live_card_models.get(provider_id) {
                let matched_card_opt = card_opts
                    .iter()
                    .find(|c| c.id.eq_ignore_ascii_case(&option.id));
                let Some(card_opt) = matched_card_opt else {
                    continue;
                };
                if let Some(fresh_name) = card_opt.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    option.name = Some(fresh_name.to_string());
                }
                if option.reasoning_levels.is_none() && card_opt.reasoning_levels.is_some() {
                    option.reasoning_levels = card_opt.reasoning_levels.clone();
                }
            }
            let capability =
                pi_rotate_model_capability(&capabilities, &option, provider_id, Some(&global));
            if models.iter().any(|existing| existing.id == capability.id) {
                continue;
            }
            models.push(capability);
        }
        let default_model = global.default_model.and_then(|dm| {
            let Some((pid, _)) = dm.split_once('/') else {
                return Some(dm);
            };
            if let Some(card_opts) = live_card_models.get(pid) {
                if card_opts.iter().any(|c| c.id.eq_ignore_ascii_case(&dm)) {
                    Some(dm)
                } else {
                    models.first().map(|m| m.id.clone())
                }
            } else {
                Some(dm)
            }
        });
        return Ok(Some(RotateAgentCapability {
            agent: AgentKind::Pi,
            engine: engine.to_string(),
            label: label.to_string(),
            binary: AgentKind::Pi.default_binary().to_string(),
            installed: true,
            profile_id: profile_id.clone(),
            profile_name: profile_name.clone(),
            auth_kind: auth_kind.clone(),
            default_model,
            default_effort: global.default_thinking_level,
            supports_effort_cli,
            models,
            profiles: Vec::new(),
        }));
    }
    let mut models: Vec<RotateModelCapability> = Vec::new();
    for card in &cards {
        let Some(row) = db.get_profile(&card.id)? else {
            continue;
        };
        let resolved = crate::api::profiles::resolve_profile_available_models_with(
            db, crypto, user_home, &row,
        )
        .unwrap_or_default();
        let provider_id = card.pi_provider_id.clone().unwrap_or_default();
        for option in resolved {
            let capability =
                pi_rotate_model_capability(
                    &capabilities,
                    &option,
                    &provider_id,
                    card.runtime_settings.as_ref(),
                );
            if models.iter().any(|existing| existing.id == capability.id) {
                continue;
            }
            models.push(capability);
        }
    }

    // I-164 scenario 3 (and scenario 1 host-only without a saved global
    // config): append OAuth catalog models after the card models. The
    // provider id is split from the qualified `<pid>/<model_id>` id so the
    // label keeps its ` · <provider_id>` suffix.
    if !oauth_providers.is_empty() {
        for option in crate::api::profiles::pi_family_active_provider_models(
            user_home,
            AgentKind::Pi,
            &oauth_providers,
            &HashMap::new(),
            &[],
        ) {
            let provider_id = option
                .id
                .split_once('/')
                .map(|(pid, _)| pid.to_string())
                .unwrap_or_default();
            let capability =
                pi_rotate_model_capability(&capabilities, &option, &provider_id, None);
            if models.iter().any(|existing| existing.id == capability.id) {
                continue;
            }
            models.push(capability);
        }
    }

    let (default_model, default_effort) = if oauth_host_only {
        (None, None)
    } else {
        let first = &cards[0];
        let default_provider_id = first.pi_provider_id.clone().unwrap_or_default();
        let default_model = first
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|m| {
                if m.contains('/') || default_provider_id.is_empty() {
                    m.to_string()
                } else {
                    format!("{default_provider_id}/{m}")
                }
            });
        let default_effort = first
            .runtime_settings
            .as_ref()
            .and_then(|settings| settings.default_thinking_level.clone());
        (default_model, default_effort)
    };
    Ok(Some(RotateAgentCapability {
        agent: AgentKind::Pi,
        engine: engine.to_string(),
        label: label.to_string(),
        binary: AgentKind::Pi.default_binary().to_string(),
        installed: true,
        profile_id,
        profile_name,
        auth_kind,
        default_model,
        default_effort,
        supports_effort_cli,
        models,
        profiles: Vec::new(),
    }))
}

/// Atomically write `<data_dir>/rotate-capabilities.json` (I-056 / V1-001:
/// `0600` 私有权限 —— OAuth 默认命名可能把邮箱混入 `profileName`，快照按
/// 敏感文件收紧落盘；输出侧已由 [`sanitize_rotate_profile_name`] 脱敏，
/// 双保险)。Callers treat failures as best-effort — snapshot staleness
/// never blocks a request.
pub fn write_rotate_capabilities_snapshot(state: &AppState) -> anyhow::Result<()> {
    let response = build_rotate_capabilities_response_with_data_dir(
        &state.db,
        &state.crypto,
        &state.config.user_home,
        Some(&state.config.data_dir),
        &rotate_cli_installed,
    )?;
    let bytes = serde_json::to_vec_pretty(&response)?;
    backup::atomic_write_file(
        &state.config.data_dir.join("rotate-capabilities.json"),
        &bytes,
        true,
    )?;
    Ok(())
}

/// `GET /api/v1/system/rotate-capabilities` — pure read, zero network,
/// zero decryption.
pub async fn rotate_capabilities(
    State(state): State<AppState>,
) -> Result<Json<RotateCapabilitiesResponse>, ApiError> {
    // I-135: trigger background agy models refresh when disk cache is missing/stale.
    #[cfg(not(test))]
    {
        let disk_stale = crate::api::profiles::agy_disk_cache_read(&state.config.data_dir)
            .is_none_or(|d| crate::api::profiles::agy_cache_is_stale(Some(&d.cached_at)));
        if disk_stale && is_agent_cli_installed(AgentKind::Antigravity) {
            crate::api::profiles::spawn_agy_models_startup_refresh(state.clone());
        }
    }
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    let response = tokio::task::spawn_blocking(move || {
        build_rotate_capabilities_response_with_data_dir(
            &db,
            &crypto,
            &user_home,
            Some(&data_dir),
            &rotate_cli_installed,
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("rotate capabilities task failed: {e}")))??;
    Ok(Json(response))
}


// ==================== Stage 166 (D-105 / M2 / M3): 统一 env_models + env_providers、指纹对号与 env-summary ====================

pub(crate) fn is_single_dir_native_agent(agent: AgentKind) -> bool {
    matches!(
        agent,
        AgentKind::Opencode
            | AgentKind::Gemini
            | AgentKind::Copilot
            | AgentKind::Zcode
            | AgentKind::Devin
            | AgentKind::Muse
    )
}

pub(crate) fn single_dir_native_root(agent: AgentKind, user_home: &FsPath) -> std::path::PathBuf {
    match agent {
        AgentKind::Opencode => crate::providers::opencode::resolve_config_dir(user_home),
        AgentKind::Gemini => user_home.join(".gemini"),
        AgentKind::Copilot => user_home.join(".copilot"),
        AgentKind::Zcode => user_home.join(".zcode"),
        AgentKind::Devin => user_home.join(".devin"),
        // Stage 166 (M2-1): 修正 Muse 原生目录为 ~/.config/muse（与 providers/muse.rs 对齐）。
        AgentKind::Muse => user_home.join(".config").join("muse"),
        AgentKind::Kimi => crate::providers::kimi::KimiProvider::resolve_live_dir(user_home),
        AgentKind::Grok => user_home.join(".grok"),
        AgentKind::Claude => user_home.join(".claude"),
        AgentKind::Codex => user_home.join(".codex"),
        AgentKind::Pi => crate::providers::pi::pi_family_dir(user_home, AgentKind::Pi),
        AgentKind::Omp => crate::providers::pi::pi_family_dir(user_home, AgentKind::Omp),
        AgentKind::Antigravity => user_home.to_path_buf(),
    }
}

fn stat_mtime_part(label: &str, path: &FsPath) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(format!("{label}:{}:{nanos}", meta.len()))
}

/// 零网络、零密钥读取：仅对关键配置文件做 `stat/mtime` 摘要。
pub(crate) fn compute_env_mtime_digest(agent: AgentKind, env_dir: &FsPath) -> String {
    compute_env_mtime_digest_with_home(agent, env_dir, None)
}

pub(crate) fn compute_env_mtime_digest_with_home(
    agent: AgentKind,
    env_dir: &FsPath,
    user_home: Option<&FsPath>,
) -> String {
    let candidates: &[&str] = match agent {
        AgentKind::Opencode => &["opencode.json", "opencode.jsonc", "auth.json"],
        AgentKind::Kimi => &["config.toml", "credentials/kimi-code.json", "credentials.json"],
        AgentKind::Grok => &["config.toml", "auth.json"],
        AgentKind::Gemini => &["settings.json", "oauth_creds.json", "google_accounts.json"],
        AgentKind::Copilot => &["config.json", "hosts.json", "apps.json"],
        AgentKind::Zcode => &["config.json", "auth.json"],
        AgentKind::Devin => &["config.json", "auth.json"],
        AgentKind::Muse => &["auth.json", "trust.json", "config.json"],
        AgentKind::Claude => &["settings.json", ".credentials.json"],
        AgentKind::Codex => &["config.toml", "auth.json", "models_cache.json"],
        AgentKind::Pi => &["auth.json", "models.json", "settings.json"],
        AgentKind::Omp => &["agent.db", "agent.db-wal", "auth.json", "models.yml", "models.yaml", "config.yml", "config.yaml"],
        _ => &[],
    };
    let mut parts = Vec::new();
    for rel in candidates {
        if let Some(p) = stat_mtime_part(rel, &env_dir.join(rel)) {
            parts.push(p);
        }
    }
    if agent == AgentKind::Opencode {
        if let Some(home) = user_home {
            let db_path = crate::providers::opencode::resolve_opencode_db_path(home);
            if let Some(p) = stat_mtime_part("opencode.db", &db_path) {
                parts.push(p);
            }
            let wal_path = std::path::PathBuf::from(format!("{}-wal", db_path.display()));
            if let Some(p) = stat_mtime_part("opencode.db-wal", &wal_path) {
                parts.push(p);
            }
        }
    }
    parts.join("|")
}

/// SHA-256(trimmed_api_key) 64 位小写十六进制摘要；空输入返回空串。
pub(crate) fn sha256_api_key_fingerprint(raw: &str) -> String {
    use sha2::{Digest, Sha256};
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 归一化端点来源为 `scheme://host[:port]/path`（小写 scheme/host、剥除默认端口与末尾 `/`）。
pub(crate) fn normalize_endpoint_origin(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let parsed = url::Url::parse(trimmed)
        .or_else(|_| url::Url::parse(&format!("https://{trimmed}")));
    let Ok(u) = parsed else {
        return trimmed.trim_end_matches('/').to_ascii_lowercase();
    };
    let scheme = u.scheme().to_ascii_lowercase();
    let Some(host) = u.host_str() else {
        return trimmed.trim_end_matches('/').to_ascii_lowercase();
    };
    let host_lower = host.to_ascii_lowercase();
    let port_part = match (scheme.as_str(), u.port()) {
        ("http", Some(80)) | ("https", Some(443)) | (_, None) => String::new(),
        (_, Some(p)) => format!(":{p}"),
    };
    let path = u.path().trim_end_matches('/');
    format!("{scheme}://{host_lower}{port_part}{path}")
}

fn origin_host_prefix(normalized_origin: &str) -> &str {
    if let Some(after_scheme) = normalized_origin.find("://") {
        let rest = &normalized_origin[after_scheme + 3..];
        if let Some(slash) = rest.find('/') {
            return &normalized_origin[..after_scheme + 3 + slash];
        }
    }
    normalized_origin
}

pub(crate) fn extract_pool_id_from_notes(notes: Option<&str>) -> Option<String> {
    let notes = notes?;
    let prefix = "managed-by: api-pool:";
    let pos = notes.find(prefix)?;
    let rest = &notes[pos + prefix.len()..];
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!id.is_empty()).then_some(id)
}

#[derive(Debug, Clone)]
struct PoolFingerprintEntry {
    pool_id: String,
    pool_name: String,
    vendor_id: String,
    provider: String,
    origins: Vec<String>,
    created_at: String,
}

#[derive(Debug, Default)]
pub(crate) struct PoolFingerprintIndex {
    by_fp: HashMap<String, Vec<PoolFingerprintEntry>>,
    names_by_id: HashMap<String, String>,
}

impl PoolFingerprintIndex {
    pub(crate) fn build(db: &Db, crypto: &CryptoService) -> Self {
        let mut index = Self::default();
        let Ok(rows) = db.list_api_pool_entries() else {
            return index;
        };
        for row in rows {
            index.names_by_id.insert(row.id.clone(), row.name.clone());
            if row.encrypted_api_key.is_empty() {
                continue;
            }
            let Ok(bytes) = crypto.decrypt(&row.encrypted_api_key) else {
                continue;
            };
            let Ok(plain) = String::from_utf8(bytes) else {
                continue;
            };
            let fp = sha256_api_key_fingerprint(&plain);
            drop(plain);
            if fp.is_empty() {
                continue;
            }
            let mut origins = Vec::new();
            let norm_base = normalize_endpoint_origin(&row.base_url);
            if !norm_base.is_empty() {
                origins.push(norm_base);
            }
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&row.custom_urls_json) {
                for v in map.values() {
                    if let Some(s) = v.as_str() {
                        let norm = normalize_endpoint_origin(s);
                        if !norm.is_empty() && !origins.contains(&norm) {
                            origins.push(norm);
                        }
                    }
                }
            }
            index.by_fp.entry(fp).or_default().push(PoolFingerprintEntry {
                pool_id: row.id,
                pool_name: row.name,
                vendor_id: row.vendor_id,
                provider: row.provider,
                origins,
                created_at: row.created_at,
            });
        }
        for list in index.by_fp.values_mut() {
            list.sort_by(|a, b| {
                a.created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.pool_id.cmp(&b.pool_id))
            });
        }
        index
    }

    pub(crate) fn match_api_provider(
        &self,
        key_fingerprint: &str,
        endpoint_origin: &str,
        raw_provider: &str,
    ) -> Option<(String, String)> {
        if key_fingerprint.is_empty() {
            return None;
        }
        let candidates = self.by_fp.get(key_fingerprint)?;
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() == 1 {
            let c = &candidates[0];
            return Some((c.pool_id.clone(), c.pool_name.clone()));
        }
        let norm_origin = normalize_endpoint_origin(endpoint_origin);
        if !norm_origin.is_empty() {
            if let Some(found) = candidates
                .iter()
                .find(|c| c.origins.iter().any(|o| o == &norm_origin))
            {
                return Some((found.pool_id.clone(), found.pool_name.clone()));
            }
            let target_host = origin_host_prefix(&norm_origin);
            if let Some(found) = candidates
                .iter()
                .find(|c| c.origins.iter().any(|o| origin_host_prefix(o) == target_host))
            {
                return Some((found.pool_id.clone(), found.pool_name.clone()));
            }
        }
        let raw_lower = raw_provider.trim().to_ascii_lowercase();
        if !raw_lower.is_empty() {
            if let Some(found) = candidates.iter().find(|c| {
                let v = c.vendor_id.trim().to_ascii_lowercase();
                let p = c.provider.trim().to_ascii_lowercase();
                (!v.is_empty() && (raw_lower == v || raw_lower.contains(&v) || v.contains(&raw_lower)))
                    || (!p.is_empty()
                        && (raw_lower == p || raw_lower.contains(&p) || p.contains(&raw_lower)))
            }) {
                return Some((found.pool_id.clone(), found.pool_name.clone()));
            }
        }
        let first = &candidates[0];
        Some((first.pool_id.clone(), first.pool_name.clone()))
    }

    pub(crate) fn pool_name(&self, pool_id: &str) -> Option<&str> {
        self.names_by_id.get(pool_id).map(String::as_str)
    }
}

fn compute_source_kind(
    configured: bool,
    has_panel_api: bool,
    providers: &[crate::models::EnvProviderRecord],
) -> String {
    let has_auth = providers.iter().any(|p| p.kind == "auth");
    let has_api = providers.iter().any(|p| p.kind == "api");
    if !configured && !has_auth && !has_api && !has_panel_api {
        return "unconfigured".to_string();
    }
    if has_panel_api {
        if has_auth {
            return "mixed".to_string();
        }
        return "panel_api".to_string();
    }
    match (has_auth, has_api) {
        (true, true) => "mixed".to_string(),
        (false, true) => "readonly_api".to_string(),
        (true, false) => "auth".to_string(),
        (false, false) => {
            if configured {
                "auth".to_string()
            } else {
                "unconfigured".to_string()
            }
        }
    }
}

fn scan_kimi_dir_providers(
    agent_str: &str,
    profile_id: &str,
    env_dir: &FsPath,
    pool_index: &PoolFingerprintIndex,
    now: &str,
) -> (bool, Vec<crate::models::EnvProviderRecord>) {
    let mut providers = Vec::new();
    let mut configured = crate::providers::kimi::KimiProvider::account_dir_is_configured(env_dir);

    for cred_rel in ["credentials/kimi-code.json", "credentials.json"] {
        let p = env_dir.join(cred_rel);
        if p.is_file() {
            configured = true;
            if !providers.iter().any(|x: &crate::models::EnvProviderRecord| x.provider_slot == "oauth") {
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: "oauth".to_string(),
                    kind: "auth".to_string(),
                    provider_label: "Kimi".to_string(),
                    endpoint_origin: String::new(),
                    key_fingerprint: String::new(),
                    matched_api_pool_id: None,
                    updated_at: now.to_string(),
                });
            }
        }
    }

    let cfg_path = env_dir.join(crate::providers::kimi::CONFIG_FILE_KEY);
    if let Ok(toml_str) = std::fs::read_to_string(&cfg_path) {
        if let Ok(doc) = toml_str.parse::<toml_edit::DocumentMut>() {
            if let Some(table) = doc.get("providers").and_then(|v| v.as_table()) {
                for (name, item) in table.iter() {
                    let Some(ptbl) = item.as_table() else {
                        continue;
                    };
                    let api_key = ptbl
                        .get("api_key")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let base_url = ptbl
                        .get("base_url")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    let ptype = ptbl
                        .get("type")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(name);
                    if let Some(key) = api_key {
                        configured = true;
                        let fp = sha256_api_key_fingerprint(key);
                        let norm_origin = normalize_endpoint_origin(base_url);
                        let matched = pool_index.match_api_provider(&fp, &norm_origin, name);
                        providers.push(crate::models::EnvProviderRecord {
                            agent: agent_str.to_string(),
                            profile_id: profile_id.to_string(),
                            provider_slot: format!("provider:{name}"),
                            kind: "api".to_string(),
                            provider_label: name.to_string(),
                            endpoint_origin: norm_origin,
                            key_fingerprint: fp,
                            matched_api_pool_id: matched.map(|(id, _)| id),
                            updated_at: now.to_string(),
                        });
                    } else if ptbl.get("oauth").is_some() {
                        configured = true;
                        if !providers.iter().any(|x| x.provider_slot == "oauth") {
                            providers.push(crate::models::EnvProviderRecord {
                                agent: agent_str.to_string(),
                                profile_id: profile_id.to_string(),
                                provider_slot: "oauth".to_string(),
                                kind: "auth".to_string(),
                                provider_label: ptype.to_string(),
                                endpoint_origin: normalize_endpoint_origin(base_url),
                                key_fingerprint: String::new(),
                                matched_api_pool_id: None,
                                updated_at: now.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }

    (configured, providers)
}

fn scan_grok_dir_providers(
    agent_str: &str,
    profile_id: &str,
    env_dir: &FsPath,
    pool_index: &PoolFingerprintIndex,
    now: &str,
) -> (bool, Vec<crate::models::EnvProviderRecord>) {
    let mut providers = Vec::new();
    let mut configured = crate::providers::grok::GrokProvider::account_dir_is_configured(env_dir);

    let cfg_path = env_dir.join("config.toml");
    if let Ok(toml_str) = std::fs::read_to_string(&cfg_path) {
        if let Ok(doc) = toml_str.parse::<toml_edit::DocumentMut>() {
            let api_key = doc
                .get("api_key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let base_url = doc
                .get("base_url")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if let Some(key) = api_key {
                configured = true;
                let fp = sha256_api_key_fingerprint(key);
                let norm_origin = normalize_endpoint_origin(base_url);
                let matched = pool_index.match_api_provider(&fp, &norm_origin, "grok");
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: "config_api".to_string(),
                    kind: "api".to_string(),
                    provider_label: "Grok".to_string(),
                    endpoint_origin: norm_origin,
                    key_fingerprint: fp,
                    matched_api_pool_id: matched.map(|(id, _)| id),
                    updated_at: now.to_string(),
                });
            }
        }
    }

    if env_dir.join("auth.json").is_file() {
        configured = true;
        providers.push(crate::models::EnvProviderRecord {
            agent: agent_str.to_string(),
            profile_id: profile_id.to_string(),
            provider_slot: "auth".to_string(),
            kind: "auth".to_string(),
            provider_label: "Grok".to_string(),
            endpoint_origin: String::new(),
            key_fingerprint: String::new(),
            matched_api_pool_id: None,
            updated_at: now.to_string(),
        });
    }

    (configured, providers)
}

fn scan_generic_json_api_provider(
    agent: AgentKind,
    profile_id: &str,
    env_dir: &FsPath,
    pool_index: &PoolFingerprintIndex,
    now: &str,
) -> Option<crate::models::EnvProviderRecord> {
    for rel in ["config.json", "settings.json", "auth.json"] {
        let path = env_dir.join(rel);
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let key = ["apiKey", "api_key", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"]
            .iter()
            .find_map(|k| val.get(*k).and_then(Value::as_str))
            .or_else(|| {
                val.get("env")
                    .and_then(Value::as_object)
                    .and_then(|env| {
                        ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"]
                            .iter()
                            .find_map(|k| env.get(*k).and_then(Value::as_str))
                    })
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(secret) = key else {
            continue;
        };
        let base_url = ["baseUrl", "base_url", "baseURL"]
            .iter()
            .find_map(|k| val.get(*k).and_then(Value::as_str))
            .or_else(|| {
                val.get("env")
                    .and_then(Value::as_object)
                    .and_then(|env| {
                        ["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL", "GOOGLE_GEMINI_BASE_URL"]
                            .iter()
                            .find_map(|k| env.get(*k).and_then(Value::as_str))
                    })
            })
            .unwrap_or("");
        let fp = sha256_api_key_fingerprint(secret);
        let norm_origin = normalize_endpoint_origin(base_url);
        let matched = pool_index.match_api_provider(&fp, &norm_origin, agent.as_str());
        return Some(crate::models::EnvProviderRecord {
            agent: agent.as_str().to_string(),
            profile_id: profile_id.to_string(),
            provider_slot: format!("file:{rel}"),
            kind: "api".to_string(),
            provider_label: agent.as_str().to_string(),
            endpoint_origin: norm_origin,
            key_fingerprint: fp,
            matched_api_pool_id: matched.map(|(id, _)| id),
            updated_at: now.to_string(),
        });
    }
    None
}

fn scan_and_persist_env_sync(
    db: &Db,
    crypto: &CryptoService,
    agent: AgentKind,
    profile_id: &str,
    env_dir: &FsPath,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
    pool_index: &PoolFingerprintIndex,
    cli_models_override: Option<Vec<RuntimeModelOption>>,
) -> crate::models::EnvModelRecord {
    let now = Utc::now().to_rfc3339();
    let agent_str = agent.as_str();
    let mtime_digest = compute_env_mtime_digest_with_home(agent, env_dir, Some(user_home));

    if let Ok(Some(row)) = db.get_profile(profile_id) {
        if crate::account_dirs::uses_shared_api_replica(agent, row.summary.auth_kind) {
            let shared_dir = data_dir
                .map(|d| d.join(format!("{}-accounts", agent_str)).join("account-api"))
                .unwrap_or_else(|| env_dir.to_path_buf());
            let models = crate::api::profiles::resolve_profile_available_models_with_data_dir(
                db,
                crypto,
                user_home,
                data_dir,
                &row,
            )
            .unwrap_or_default();
            let mut matched_pool_id = extract_pool_id_from_notes(row.summary.notes.as_deref())
                .filter(|pid| pool_index.pool_name(pid).is_some());
            let mut fp = String::new();
            let mut norm_origin = normalize_endpoint_origin(
                row.summary.base_url.as_deref().unwrap_or(""),
            );
            if let Ok(payload) = crate::api::profiles::decrypt_row_payload_with(crypto, &row) {
                if norm_origin.is_empty() {
                    norm_origin =
                        normalize_endpoint_origin(payload.base_url.as_deref().unwrap_or(""));
                }
                if let Some(ref k) = payload.api_key {
                    fp = sha256_api_key_fingerprint(k);
                    if matched_pool_id.is_none() {
                        matched_pool_id = pool_index
                            .match_api_provider(&fp, &norm_origin, &row.summary.name)
                            .map(|(id, _)| id);
                    }
                }
            }
            let providers = vec![crate::models::EnvProviderRecord {
                agent: agent_str.to_string(),
                profile_id: profile_id.to_string(),
                provider_slot: matched_pool_id
                    .clone()
                    .unwrap_or_else(|| format!("card:{}", row.summary.id)),
                kind: "api".to_string(),
                provider_label: row.summary.name.clone(),
                endpoint_origin: norm_origin,
                key_fingerprint: fp,
                matched_api_pool_id: matched_pool_id,
                updated_at: now.clone(),
            }];
            let record = crate::models::EnvModelRecord {
                agent: agent_str.to_string(),
                profile_id: profile_id.to_string(),
                env_dir: shared_dir.display().to_string(),
                configured: true,
                source_kind: "panel_api".to_string(),
                models,
                config_mtime: compute_env_mtime_digest_with_home(agent, &shared_dir, Some(user_home)),
                scanned_at: now,
            };
            let _ = db.upsert_env_model(&record);
            let _ = db.replace_env_providers(agent_str, profile_id, &providers);
            return record;
        }
    }

    let mut providers: Vec<crate::models::EnvProviderRecord> = Vec::new();
    let mut has_panel_api = false;
    let (configured, models): (bool, Vec<RuntimeModelOption>) = match agent {
        AgentKind::Kimi => {
            let (cfgd, provs) =
                scan_kimi_dir_providers(agent_str, profile_id, env_dir, pool_index, &now);
            providers = provs;
            let models = std::fs::read_to_string(
                env_dir.join(crate::providers::kimi::CONFIG_FILE_KEY),
            )
            .ok()
            .map(|toml_str| {
                crate::api::profiles::kimi_models_from_config_toml(&toml_str)
                    .into_iter()
                    .map(|c| c.option)
                    .collect()
            })
            .unwrap_or_default();
            (cfgd, models)
        }
        AgentKind::Grok => {
            let (cfgd, provs) =
                scan_grok_dir_providers(agent_str, profile_id, env_dir, pool_index, &now);
            providers = provs;
            let models = crate::api::profiles::grok_dir_config_models(env_dir);
            (cfgd, models)
        }
        AgentKind::Opencode => {
            let (db_cfgd, raw_provs) =
                crate::providers::opencode::scan_opencode_readonly_providers(user_home);
            for rp in raw_provs {
                let norm_origin = normalize_endpoint_origin(&rp.endpoint_origin);
                let matched = if rp.kind == "api" {
                    pool_index
                        .match_api_provider(&rp.key_fingerprint, &norm_origin, &rp.raw_provider)
                        .map(|(id, _)| id)
                } else {
                    None
                };
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: rp.slot,
                    kind: rp.kind,
                    provider_label: rp.raw_provider,
                    endpoint_origin: norm_origin,
                    key_fingerprint: rp.key_fingerprint,
                    matched_api_pool_id: matched,
                    updated_at: now.clone(),
                });
            }
            let (detected, _) = provider_for(agent).detect_live_summary(user_home);
            let mut models = cli_models_override.unwrap_or_else(|| {
                data_dir
                    .and_then(|d| crate::api::profiles::load_opencode_models_cache(d))
                    .map(|c| c.models)
                    .unwrap_or_default()
            });
            for (_prov, decl) in crate::api::profiles::opencode_host_model_declarations(user_home) {
                if !models.iter().any(|m| m.id.eq_ignore_ascii_case(&decl.id)) {
                    models.push(decl);
                }
            }
            (db_cfgd || detected || !providers.is_empty(), models)
        }
        AgentKind::Omp => {
            let snapshot_parent = data_dir
                .map(|d| d.join("tmp"))
                .unwrap_or_else(|| std::env::temp_dir().join("agent-panel-omp-snapshots"));
            let omp_resp = crate::api::profiles::collect_omp_providers_with_snapshot_parent(
                env_dir,
                &snapshot_parent,
            );
            let fps = crate::api::profiles::collect_omp_provider_fingerprints(env_dir);
            let mut fallback_models: Vec<RuntimeModelOption> = Vec::new();
            for p in &omp_resp.providers {
                if p.disabled {
                    continue;
                }
                let is_oauth = p.auth_type.eq_ignore_ascii_case("oauth");
                let fp = if is_oauth {
                    String::new()
                } else {
                    fps.get(&p.provider_id).cloned().unwrap_or_default()
                };
                let norm_origin =
                    normalize_endpoint_origin(p.base_url.as_deref().unwrap_or(""));
                let matched = if !is_oauth {
                    pool_index
                        .match_api_provider(&fp, &norm_origin, &p.provider_id)
                        .or_else(|| {
                            pool_index.match_api_provider(&fp, &norm_origin, &p.display_name)
                        })
                        .map(|(id, _)| id)
                } else {
                    None
                };
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: p.provider_id.clone(),
                    kind: if is_oauth { "auth" } else { "api" }.to_string(),
                    provider_label: p.display_name.clone(),
                    endpoint_origin: norm_origin,
                    key_fingerprint: fp,
                    matched_api_pool_id: matched,
                    updated_at: now.clone(),
                });
                for mid in &p.configured_models {
                    let qualified = if mid.contains('/') {
                        mid.clone()
                    } else {
                        format!("{}/{mid}", p.provider_id)
                    };
                    if !fallback_models
                        .iter()
                        .any(|m| m.id.eq_ignore_ascii_case(&qualified))
                    {
                        fallback_models.push(RuntimeModelOption {
                            id: qualified,
                            name: None,
                            context_window: None,
                            reasoning_levels: None,
                        });
                    }
                }
            }
            let models = match cli_models_override {
                Some(list) if !list.is_empty() => list,
                _ => {
                    let prev = db
                        .get_env_model(agent_str, profile_id)
                        .ok()
                        .flatten()
                        .map(|r| r.models)
                        .unwrap_or_default();
                    if !prev.is_empty() {
                        prev
                    } else {
                        fallback_models
                    }
                }
            };
            (!providers.is_empty() || !models.is_empty(), models)
        }
        AgentKind::Pi => {
            let oauth_provs = crate::providers::pi::read_pi_auth_oauth_providers_in(env_dir);
            for op in oauth_provs {
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: format!("oauth:{op}"),
                    kind: "auth".to_string(),
                    provider_label: op,
                    endpoint_origin: String::new(),
                    key_fingerprint: String::new(),
                    matched_api_pool_id: None,
                    updated_at: now.clone(),
                });
            }
            let mut summaries = db.list_profiles(Some(AgentKind::Pi)).unwrap_or_default();
            crate::api::profiles::annotate_pi_live_status_with(db, crypto, user_home, &mut summaries);
            let mut models: Vec<RuntimeModelOption> = Vec::new();
            for psum in summaries
                .iter()
                .filter(|p| p.auth_kind == AuthKind::ApiKey && p.pi_live_enabled == Some(true))
            {
                has_panel_api = true;
                let pid = extract_pool_id_from_notes(psum.notes.as_deref())
                    .filter(|id| pool_index.pool_name(id).is_some());
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: format!("pi_card:{}", psum.id),
                    kind: "api".to_string(),
                    provider_label: psum.name.clone(),
                    endpoint_origin: normalize_endpoint_origin(
                        psum.base_url.as_deref().unwrap_or(""),
                    ),
                    key_fingerprint: String::new(),
                    matched_api_pool_id: pid,
                    updated_at: now.clone(),
                });
                if let Some(ref cached) = psum.cached_models {
                    for opt in cached {
                        let qualified = match psum.pi_provider_id.as_deref() {
                            Some(prov) if !prov.is_empty() && !opt.id.contains('/') => {
                                format!("{prov}/{}", opt.id)
                            }
                            _ => opt.id.clone(),
                        };
                        if !models.iter().any(|m| m.id.eq_ignore_ascii_case(&qualified)) {
                            models.push(RuntimeModelOption {
                                id: qualified,
                                ..opt.clone()
                            });
                        }
                    }
                }
            }
            if let Some(global) = data_dir.and_then(|d| {
                crate::api::profiles::load_global_pi_family_runtime_settings(d, AgentKind::Pi)
            }) {
                if let Some(enabled) = global.enabled_models {
                    if !enabled.is_empty() {
                        models = enabled;
                    }
                }
            }
            (!providers.is_empty() || !models.is_empty(), models)
        }
        AgentKind::Claude | AgentKind::Codex => {
            let is_native = is_builtin_host_profile_id(profile_id);
            let mut cfgd = if is_native {
                provider_for(agent).detect_live_summary(user_home).0
            } else {
                env_dir.is_dir() && !mtime_digest.is_empty()
            };
            if let Some(api_prov) =
                scan_generic_json_api_provider(agent, profile_id, env_dir, pool_index, &now)
            {
                cfgd = true;
                providers.push(api_prov);
            } else if cfgd {
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: "official".to_string(),
                    kind: "auth".to_string(),
                    provider_label: agent_str.to_string(),
                    endpoint_origin: String::new(),
                    key_fingerprint: String::new(),
                    matched_api_pool_id: None,
                    updated_at: now.clone(),
                });
            }
            let models = if let Ok(Some(row)) = db.get_profile(profile_id) {
                crate::api::profiles::resolve_profile_available_models_with_data_dir(
                    db, crypto, user_home, data_dir, &row,
                )
                .unwrap_or_default()
            } else {
                let mut host_models = data_dir
                    .map(|d| crate::api::profiles::official_runtime_model_options_for_paths(agent, d, user_home))
                    .unwrap_or_else(|| crate::api::profiles::official_runtime_model_options(agent));
                // Merge native host-default profile cached models if present (never isolated replicas or ApiKey cards).
                if let Ok(all_rows) = db.list_profiles(Some(agent)) {
                    for psum in all_rows {
                        if psum.auth_kind == AuthKind::ApiKey {
                            continue;
                        }
                        if let Ok(Some(prow)) = db.get_profile(&psum.id) {
                            let is_host_row = is_builtin_host_profile_id(&psum.id)
                                || crate::api::profiles::decrypt_row_payload_with(crypto, &prow)
                                    .ok()
                                    .and_then(|p| crate::account_dirs::resolve_account_dir(agent, &p, user_home))
                                    .and_then(|r| r.ok())
                                    .map(|(_, is_host)| is_host)
                                    .unwrap_or(psum.is_active_default);
                            if is_host_row {
                                if let Ok(ms) = crate::api::profiles::resolve_profile_available_models_with_data_dir(
                                    db, crypto, user_home, data_dir, &prow,
                                ) {
                                    for m in ms {
                                        if !host_models.iter().any(|x| x.id.eq_ignore_ascii_case(&m.id)) {
                                            host_models.push(m);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                for m in crate::api::profiles::host_config_models(user_home, agent) {
                    if !host_models.iter().any(|x| x.id.eq_ignore_ascii_case(&m.id)) {
                        host_models.push(m);
                    }
                }
                host_models
            };
            (cfgd, models)
        }
        _ => {
            let (detected, _) = provider_for(agent).detect_live_summary(user_home);
            let mut cfgd = detected || !mtime_digest.is_empty();
            if let Some(api_prov) =
                scan_generic_json_api_provider(agent, profile_id, env_dir, pool_index, &now)
            {
                cfgd = true;
                providers.push(api_prov);
            } else if cfgd {
                providers.push(crate::models::EnvProviderRecord {
                    agent: agent_str.to_string(),
                    profile_id: profile_id.to_string(),
                    provider_slot: "official".to_string(),
                    kind: "auth".to_string(),
                    provider_label: agent_str.to_string(),
                    endpoint_origin: String::new(),
                    key_fingerprint: String::new(),
                    matched_api_pool_id: None,
                    updated_at: now.clone(),
                });
            }
            let models = crate::api::profiles::host_config_models(user_home, agent);
            (cfgd, models)
        }
    };

    let source_kind = compute_source_kind(configured, has_panel_api, &providers);
    let record = crate::models::EnvModelRecord {
        agent: agent_str.to_string(),
        profile_id: profile_id.to_string(),
        env_dir: env_dir.display().to_string(),
        configured,
        source_kind,
        models,
        config_mtime: mtime_digest,
        scanned_at: now,
    };
    let _ = db.upsert_env_model(&record);
    let _ = db.replace_env_providers(agent_str, profile_id, &providers);
    record
}

/// 同步按需扫描某 Agent 原生环境入 `env_models` + `env_providers`（用于 `GET default-runtime-settings` 与 `rotate-capabilities.json`）。
pub(crate) fn ensure_native_env_model_scanned_sync(
    db: &Db,
    crypto: &CryptoService,
    agent: AgentKind,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
) -> crate::models::EnvModelRecord {
    let profile_id = format!("builtin-host-{}", agent.as_str());
    let env_dir = single_dir_native_root(agent, user_home);
    let current_digest = compute_env_mtime_digest_with_home(agent, &env_dir, Some(user_home));
    if let Ok(Some(existing)) = db.get_env_model(agent.as_str(), &profile_id) {
        if existing.config_mtime == current_digest
            && existing.env_dir == env_dir.display().to_string()
        {
            return existing;
        }
    }
    let pool_index = PoolFingerprintIndex::build(db, crypto);
    scan_and_persist_env_sync(
        db,
        crypto,
        agent,
        &profile_id,
        &env_dir,
        user_home,
        data_dir,
        &pool_index,
        None,
    )
}

fn build_env_summary_response(
    db: &Db,
    crypto: &CryptoService,
    agent: AgentKind,
    records: Vec<crate::models::EnvModelRecord>,
) -> crate::models::AgentEnvSummaryResponse {
    let pool_index = PoolFingerprintIndex::build(db, crypto);
    let agent_str = agent.as_str();
    let native_id = format!("builtin-host-{agent_str}");

    let mut envs: Vec<crate::models::EnvSummaryEntry> = Vec::with_capacity(records.len());
    for rec in records {
        let is_native = rec.profile_id == native_id || is_builtin_host_profile_id(&rec.profile_id);
        let prov_rows = db
            .list_env_providers_for_profile(agent_str, &rec.profile_id)
            .unwrap_or_default();
        let providers: Vec<crate::models::EnvSummaryProviderItem> = prov_rows
            .into_iter()
            .map(|p| {
                let matched_id = p
                    .matched_api_pool_id
                    .filter(|id| pool_index.pool_name(id).is_some());
                let matched_name = matched_id
                    .as_deref()
                    .and_then(|id| pool_index.pool_name(id))
                    .map(str::to_string);
                let display_label = matched_name
                    .clone()
                    .unwrap_or_else(|| p.provider_label.clone());
                crate::models::EnvSummaryProviderItem {
                    kind: p.kind,
                    display_label,
                    raw_provider: p.provider_label,
                    matched_api_pool_id: matched_id,
                    matched_api_pool_name: matched_name,
                }
            })
            .collect();
        let models: Vec<crate::models::EnvSummaryModelItem> = rec
            .models
            .iter()
            .map(|opt| crate::models::EnvSummaryModelItem {
                id: opt.id.clone(),
                label: opt
                    .name
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| opt.id.clone()),
                efforts: opt.reasoning_levels.clone().unwrap_or_default(),
            })
            .collect();
        envs.push(crate::models::EnvSummaryEntry {
            profile_id: rec.profile_id,
            env_dir: rec.env_dir,
            is_native,
            configured: rec.configured,
            source_kind: rec.source_kind,
            model_count: models.len(),
            models,
            providers,
            scanned_at: rec.scanned_at,
        });
    }
    envs.sort_by(|a, b| {
        b.is_native
            .cmp(&a.is_native)
            .then_with(|| a.profile_id.cmp(&b.profile_id))
    });
    crate::models::AgentEnvSummaryResponse {
        agent: agent_str.to_string(),
        envs,
    }
}

fn collect_env_targets_for_agent(
    db: &Db,
    crypto: &CryptoService,
    agent: AgentKind,
    user_home: &FsPath,
    data_dir: &FsPath,
    target_pid: Option<&str>,
) -> anyhow::Result<Vec<(String, std::path::PathBuf)>> {
    let native_id = format!("builtin-host-{}", agent.as_str());
    let mut targets: Vec<(String, std::path::PathBuf)> = Vec::new();

    if let Some(pid) = target_pid {
        if pid == "native" || pid == native_id {
            targets.push((native_id, single_dir_native_root(agent, user_home)));
        } else if let Some(row) = db.get_profile(pid)? {
            if row.summary.auth_kind != AuthKind::LiveSnapshot {
                if crate::account_dirs::uses_shared_api_replica(agent, row.summary.auth_kind) {
                    let shared_dir = data_dir
                        .join(format!("{}-accounts", agent.as_str()))
                        .join("account-api");
                    targets.push((row.summary.id, shared_dir));
                } else {
                    let payload = crate::api::profiles::decrypt_row_payload_with(crypto, &row)
                        .map_err(|e| anyhow::anyhow!(e.message))?;
                    let dir =
                        crate::account_dirs::resolve_account_dir(agent, &payload, user_home)
                            .and_then(|r| r.ok())
                            .map(|(d, _)| d)
                            .unwrap_or_else(|| single_dir_native_root(agent, user_home));
                    targets.push((row.summary.id, dir));
                }
            }
        }
        return Ok(targets);
    }

    targets.push((native_id.clone(), single_dir_native_root(agent, user_home)));
    for psum in db.list_profiles(Some(agent))? {
        if psum.auth_kind == AuthKind::LiveSnapshot {
            continue;
        }
        if crate::account_dirs::uses_shared_api_replica(agent, psum.auth_kind) {
            let shared_dir = data_dir
                .join(format!("{}-accounts", agent.as_str()))
                .join("account-api");
            if !targets.iter().any(|(id, _)| id == &psum.id) {
                targets.push((psum.id, shared_dir));
            }
            continue;
        }
        if let Some(row) = db.get_profile(&psum.id)? {
            if let Ok(payload) = crate::api::profiles::decrypt_row_payload_with(crypto, &row) {
                if let Some(Ok((dir, is_host))) =
                    crate::account_dirs::resolve_account_dir(agent, &payload, user_home)
                {
                    if !is_host && !targets.iter().any(|(id, _)| id == &row.summary.id) {
                        targets.push((row.summary.id, dir));
                    }
                }
            }
        }
    }
    Ok(targets)
}

async fn probe_cli_models_for_refresh(
    agent: AgentKind,
    user_home: &FsPath,
) -> Option<Vec<RuntimeModelOption>> {
    match agent {
        AgentKind::Opencode => {
            match crate::api::profiles::opencode_cli_models(None, user_home).await {
                Ok(models) => Some(models),
                Err(err) => {
                    tracing::warn!(error = %err, "opencode_cli_models failed during refresh-env");
                    None
                }
            }
        }
        AgentKind::Omp => {
            match crate::api::profiles::omp_cli_list_models_with_bin(
                AgentKind::Omp.default_binary(),
                user_home,
            )
            .await
            {
                Ok(rows) => {
                    let opts: Vec<RuntimeModelOption> = rows.into_iter().map(|(_prov, opt)| opt).collect();
                    Some(opts)
                }
                Err(err) => {
                    tracing::warn!(error = %err, "omp_cli_list_models_with_bin failed during refresh-env");
                    None
                }
            }
        }
        _ => None,
    }
}

/// 刷新单个 `(agent, profile_id)` 的 `env_models` 与 `env_providers`（供挂载、API 池级联刷新调用）。
pub(crate) async fn refresh_env_for_profile(
    state: &AppState,
    agent: AgentKind,
    profile_id: &str,
) -> anyhow::Result<()> {
    let cli_override = if is_builtin_host_profile_id(profile_id) {
        probe_cli_models_for_refresh(agent, &state.config.user_home).await
    } else {
        None
    };
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();
    let pid = profile_id.to_string();
    tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        let targets =
            collect_env_targets_for_agent(&db, &crypto, agent, &user_home, &data_dir, Some(&pid))?;
        let pool_index = PoolFingerprintIndex::build(&db, &crypto);
        for (target_pid, env_dir) in targets {
            let override_for_target = if is_builtin_host_profile_id(&target_pid) {
                cli_override.clone()
            } else {
                None
            };
            scan_and_persist_env_sync(
                &db,
                &crypto,
                agent,
                &target_pid,
                &env_dir,
                &user_home,
                Some(&data_dir),
                &pool_index,
                override_for_target,
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| anyhow::anyhow!("refresh_env_for_profile task failed: {e}"))??;
    Ok(())
}

/// Stage 166 (M3-3): API 池更新/探测/删除后，按 `matched_api_pool_id` 级联重刷全部关联环境目录，
/// 并重建 `rotate-capabilities.json`。
pub(crate) async fn cascade_refresh_envs_for_pool_entry(state: &AppState, pool_id: &str) {
    let linked = state
        .db
        .list_env_profiles_by_matched_pool_id(pool_id)
        .unwrap_or_default();
    let mut seen: std::collections::BTreeSet<(String, String)> = linked.into_iter().collect();

    if let Ok(all_profiles) = state.db.list_profiles(None) {
        for psum in all_profiles {
            if extract_pool_id_from_notes(psum.notes.as_deref()).as_deref() == Some(pool_id) {
                if psum.agent == AgentKind::Pi {
                    seen.insert(("pi".to_string(), "builtin-host-pi".to_string()));
                } else {
                    seen.insert((psum.agent.as_str().to_string(), psum.id.clone()));
                }
            }
        }
    }

    for (agent_str, profile_id) in seen {
        if let Ok(agent) = agent_str.parse::<AgentKind>() {
            if let Err(err) = refresh_env_for_profile(state, agent, &profile_id).await {
                tracing::warn!(
                    agent = %agent_str,
                    profile_id = %profile_id,
                    pool_id = %pool_id,
                    error = %err,
                    "cascade refresh env_models failed"
                );
            }
        }
    }
    if let Err(err) = write_rotate_capabilities_snapshot(state) {
        tracing::warn!(
            pool_id = %pool_id,
            error = %err,
            "failed to rebuild rotate-capabilities snapshot after cascade refresh"
        );
    }
}

fn inspect_profile_env_auth_status(
    agent: AgentKind,
    crypto: &CryptoService,
    row: &ProfileRow,
    user_home: &FsPath,
) -> (bool, bool) {
    let Ok(payload) = crate::api::profiles::decrypt_row_payload_with(crypto, row) else {
        return (false, true);
    };
    if let Some(Ok((dir, is_host_default))) =
        crate::account_dirs::resolve_account_dir(agent, &payload, user_home)
    {
        let authed = match agent {
            AgentKind::Kimi => crate::providers::kimi::KimiProvider::account_dir_is_configured(&dir),
            AgentKind::Grok => crate::providers::grok::GrokProvider::account_dir_is_configured(&dir),
            _ => is_host_default || dir.is_dir(),
        };
        return (is_host_default, authed);
    }
    (false, true)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshEnvRequest {
    pub profile_id: Option<String>,
}

/// Stage 166 (D-103): `GET /api/v1/agents/{agent}/env-summary` —— 只读 `env_models`/`env_providers`
/// （无记录时对原生目录做一次只读扫描入表），返回与 `POST /refresh-env` 完全一致的 camelCase 结构。
pub async fn get_agent_env_summary(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
) -> Result<Json<crate::models::AgentEnvSummaryResponse>, ApiError> {
    let agent: AgentKind = agent_raw
        .trim()
        .parse()
        .map_err(|_| ApiError::bad_request(format!("不支持的 agent: {agent_raw}")))?;

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();

    let response = tokio::task::spawn_blocking(
        move || -> anyhow::Result<crate::models::AgentEnvSummaryResponse> {
            let mut records = db.list_env_models_for_agent(agent.as_str())?;
            let native_id = format!("builtin-host-{}", agent.as_str());
            if !records.iter().any(|r| r.profile_id == native_id) {
                let native_rec = ensure_native_env_model_scanned_sync(
                    &db,
                    &crypto,
                    agent,
                    &user_home,
                    Some(&data_dir),
                );
                records.push(native_rec);
            }
            Ok(build_env_summary_response(&db, &crypto, agent, records))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("env-summary task failed: {e}")))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(response))
}

/// Stage 166 (D-103): `POST /api/v1/agents/{agent}/refresh-env` —— 只读扫描目标环境目录
/// 凭据与模型，持久化零明文密钥的 `env_models` / `env_providers`，立即重建
/// `rotate-capabilities.json`，并返回与 `GET /env-summary` 完全一致的 camelCase 结构。
pub async fn refresh_agent_env(
    State(state): State<AppState>,
    Path(agent_raw): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<crate::models::AgentEnvSummaryResponse>, ApiError> {
    let agent: AgentKind = agent_raw
        .trim()
        .parse()
        .map_err(|_| ApiError::bad_request(format!("不支持的 agent: {agent_raw}")))?;
    let req: RefreshEnvRequest = if body.is_empty() {
        RefreshEnvRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(format!("无效的刷新请求体: {e}")))?
    };

    let target_pid = req
        .profile_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let native_id = format!("builtin-host-{}", agent.as_str());
    let should_probe_cli = target_pid
        .as_deref()
        .map(|p| p == "native" || p == native_id)
        .unwrap_or(true);
    let cli_override = if should_probe_cli {
        probe_cli_models_for_refresh(agent, &state.config.user_home).await
    } else {
        None
    };

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let user_home = state.config.user_home.clone();
    let data_dir = state.config.data_dir.clone();

    let response = tokio::task::spawn_blocking(
        move || -> anyhow::Result<crate::models::AgentEnvSummaryResponse> {
            let targets = collect_env_targets_for_agent(
                &db,
                &crypto,
                agent,
                &user_home,
                &data_dir,
                target_pid.as_deref(),
            )?;
            let pool_index = PoolFingerprintIndex::build(&db, &crypto);
            for (pid, env_dir) in targets {
                let override_for_target = if is_builtin_host_profile_id(&pid) {
                    cli_override.clone()
                } else {
                    None
                };
                scan_and_persist_env_sync(
                    &db,
                    &crypto,
                    agent,
                    &pid,
                    env_dir.as_path(),
                    &user_home,
                    Some(&data_dir),
                    &pool_index,
                    override_for_target,
                );
            }
            let records = db.list_env_models_for_agent(agent.as_str())?;
            Ok(build_env_summary_response(&db, &crypto, agent, records))
        },
    )
    .await
    .map_err(|e| ApiError::internal(format!("refresh env task failed: {e}")))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let _ = write_rotate_capabilities_snapshot(&state);

    Ok(Json(response))
}

#[cfg(test)]
mod tests;
