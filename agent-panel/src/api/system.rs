use super::{ApiError, AppState};
use crate::backup;
use crate::config::{detect_clis, is_agent_cli_installed};
use crate::crypto::CryptoService;
use crate::db::Db;
use crate::models::{
    ActiveDefaultInfo, AgentKind, AuthKind, BackupRecord, CliStatus, HerdrStatus, NetworkInfo,
    ProfileRuntimeSettings, ProfileSummary, RotateAgentCapability, RotateCapabilitiesResponse,
    RotateModelCapability, RuntimeModelOption, SystemCounts, SystemOverview,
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
/// (case-insensitive) forces a fresh CLI probe through the 30s cache; any
/// other value (including `0`, empty, or absent) serves from cache. The
/// frontend seam calls `getOverview({ refresh: true })` which serializes to
/// `?refresh=1`, so the accepted value set must not be narrowed.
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
/// re-probe on every request; entries older than the TTL (30s, see
/// [`detect_clis_cached`]) are stale and get re-probed.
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

/// Cached wrapper around [`crate::config::detect_clis`] with a 30s TTL.
/// `force_refresh` (from `?refresh=1`) probes through and repopulates.
pub fn detect_clis_cached(force_refresh: bool) -> Vec<CliStatus> {
    get_or_probe_with(
        cli_cache(),
        Instant::now(),
        Duration::from_secs(30),
        force_refresh,
        detect_clis,
    )
}

pub async fn overview(
    State(state): State<AppState>,
    Query(query): Query<OverviewQuery>,
) -> Result<Json<SystemOverview>, ApiError> {
    let force_refresh = query.is_refresh();
    let clis = tokio::task::spawn_blocking(move || detect_clis_cached(force_refresh))
        .await
        .map_err(|e| ApiError::internal(format!("CLI detection task failed: {e}")))?;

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

    // I-043: before assembling `active_defaults`, retire default flags whose
    // agent CLI vanished from this host (flag-only; rows are never deleted).
    // Runtime-gated: skipped under test so offline integration tests never
    // depend on the host's CLI installation state.
    if !cfg!(test) {
        reconcile_uninstalled_active_defaults(&state.db, &clis);
    }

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

pub async fn list_backups(State(state): State<AppState>) -> Result<Json<Vec<BackupRecord>>, ApiError> {
    let backups = state.db.list_backups()?;
    Ok(Json(backups))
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
    tokio::task::spawn_blocking(move || backup::restore_backup(&backup_clone, &user_home))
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

/// Fixed orchestration platforms in output order:
/// `(agent, engine, label, supports_effort_cli)` — `kimi` takes no effort
/// CLI flag, so its `supportsEffortCli` is `false`.
const ROTATE_PLATFORMS: &[(AgentKind, &str, &str, bool)] = &[
    (AgentKind::Claude, "claude", "Claude Code", true),
    (AgentKind::Codex, "codex", "Codex CLI", true),
    (AgentKind::Antigravity, "agy", "Antigravity", true),
    (AgentKind::Pi, "pi", "Pi", true),
    (AgentKind::Kimi, "kimi", "Kimi Code", false),
];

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
    agent: AgentKind,
    option: &RuntimeModelOption,
    rt_settings: Option<&ProfileRuntimeSettings>,
) -> RotateModelCapability {
    // I-051：`Some(levels)` 逐字采用（空 `Some([])` 仍是「无思考档位」，如
    // Antigravity Orchestrator）；`None`（未知）才回落平台档位：优先逐模型
    // 档位，空则全局档位。
    let efforts = match option.reasoning_levels.as_ref() {
        Some(levels) => levels.clone(),
        None => {
            let caps = crate::api::profiles::runtime_capabilities(agent);
            if !caps.per_model_thinking_levels.is_empty() {
                caps.per_model_thinking_levels
            } else {
                caps.thinking_levels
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
    user_home: &FsPath,
    resolved: Vec<RuntimeModelOption>,
    rt_settings: Option<&ProfileRuntimeSettings>,
) -> Vec<RotateModelCapability> {
    let live_cfg = crate::providers::kimi::KimiProvider::resolve_live_dir(user_home)
        .join(crate::providers::kimi::CONFIG_FILE_KEY);
    let default_efforts: HashMap<String, String> = std::fs::read_to_string(live_cfg)
        .map(|toml_str| {
            crate::api::profiles::kimi_models_from_config_toml(&toml_str)
                .into_iter()
                .filter_map(|cfg| cfg.default_effort.map(|effort| (cfg.option.id, effort)))
                .collect()
        })
        .unwrap_or_default();
    resolved
        .into_iter()
        .map(|option| {
            let mut capability = rotate_model_from_option(AgentKind::Kimi, &option, rt_settings);
            if capability.default_effort.is_none() {
                if let Some(effort) = default_efforts.get(&option.id) {
                    capability.default_effort = Some(effort.clone());
                }
            }
            capability
        })
        .collect()
}

/// 邮箱 token 判定（与 `agy_quota_daemon::contains_email_token` 同一定义）：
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
    for (agent, engine, label, supports_effort_cli) in ROTATE_PLATFORMS.iter().copied() {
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
                engine,
                label,
                supports_effort_cli,
            )? {
                agents.push(capability);
            }
            continue;
        }
        let Some(summary) = db.get_active_default(agent)? else {
            continue;
        };
        let rt_settings = summary.runtime_settings.clone();
        // I-051：模型来源单一同源 —— 走与 GET runtime-settings 相同的共享
        // 解析链（ApiKey 卡绝不跌落官方精选；Kimi 卡保留宿主 config.toml
        // 逐模型 default_effort）。单卡链失败（如解密失败）按卡降级为空
        // 模型列表，绝不拖垮整个快照/端点（best-effort 语义不变）。
        let models = match db.get_profile(&summary.id)? {
            Some(row) => {
                let resolved = crate::api::profiles::resolve_profile_available_models_with(
                    db, crypto, user_home, &row,
                )
                .unwrap_or_default();
                match agent {
                    AgentKind::Kimi => {
                        kimi_rotate_models(user_home, resolved, rt_settings.as_ref())
                    }
                    _ => resolved
                        .iter()
                        .map(|option| rotate_model_from_option(agent, option, rt_settings.as_ref()))
                        .collect(),
                }
            }
            None => Vec::new(),
        };
        agents.push(RotateAgentCapability {
            agent,
            engine: engine.to_string(),
            label: label.to_string(),
            binary: agent.default_binary().to_string(),
            installed: true,
            profile_id: Some(summary.id.clone()),
            profile_name: Some(sanitize_rotate_profile_name(&summary.name, label)),
            auth_kind: summary.auth_kind.as_str().to_string(),
            default_model: summary.model.clone(),
            default_effort: summary
                .runtime_settings
                .as_ref()
                .and_then(|settings| settings.default_thinking_level.clone()),
            supports_effort_cli,
            models,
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
        AgentKind::Pi,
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
fn build_pi_rotate_capability(
    db: &Db,
    crypto: &CryptoService,
    user_home: &FsPath,
    data_dir: Option<&FsPath>,
    engine: &str,
    label: &str,
    supports_effort_cli: bool,
) -> anyhow::Result<Option<RotateAgentCapability>> {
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
    if cards.is_empty() {
        let Some(default) = db.get_active_default(AgentKind::Pi)? else {
            return Ok(None);
        };
        // Reuse the annotated copy of the fallback card so its
        // `pi_provider_id` is already resolved (qualification needs it).
        match summaries.iter().find(|p| p.id == default.id).cloned() {
            Some(annotated) => cards.push(annotated),
            None => cards.push(default),
        }
    } else {
        cards.sort_by(|a, b| {
            b.is_active_default
                .cmp(&a.is_active_default)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
    }

    let first = &cards[0];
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
        let live_providers: std::collections::BTreeSet<String> = summaries
            .iter()
            .filter(|p| p.pi_live_enabled == Some(true))
            .filter_map(|p| p.pi_provider_id.clone())
            .collect();
        let mut models: Vec<RotateModelCapability> = Vec::new();
        for option in global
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
            let capability = pi_rotate_model_capability(&option, provider_id, Some(&global));
            if models.iter().any(|existing| existing.id == capability.id) {
                continue;
            }
            models.push(capability);
        }
        return Ok(Some(RotateAgentCapability {
            agent: AgentKind::Pi,
            engine: engine.to_string(),
            label: label.to_string(),
            binary: AgentKind::Pi.default_binary().to_string(),
            installed: true,
            profile_id: Some(first.id.clone()),
            profile_name: Some(sanitize_rotate_profile_name(&first.name, label)),
            auth_kind: first.auth_kind.as_str().to_string(),
            default_model: global.default_model,
            default_effort: global.default_thinking_level,
            supports_effort_cli,
            models,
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
                pi_rotate_model_capability(&option, &provider_id, card.runtime_settings.as_ref());
            if models.iter().any(|existing| existing.id == capability.id) {
                continue;
            }
            models.push(capability);
        }
    }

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
    Ok(Some(RotateAgentCapability {
        agent: AgentKind::Pi,
        engine: engine.to_string(),
        label: label.to_string(),
        binary: AgentKind::Pi.default_binary().to_string(),
        installed: true,
        profile_id: Some(first.id.clone()),
        profile_name: Some(sanitize_rotate_profile_name(&first.name, label)),
        auth_kind: first.auth_kind.as_str().to_string(),
        default_model,
        default_effort: first
            .runtime_settings
            .as_ref()
            .and_then(|settings| settings.default_thinking_level.clone()),
        supports_effort_cli,
        models,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Db, ProfileRow};
    use crate::models::{AuthKind, ProfileSummary};
    use std::cell::Cell;
    use tempfile::tempdir;

    const TEST_STAMP: &str = "2026-01-01T00:00:00Z";

    fn active_default_row(id: &str, agent: AgentKind) -> ProfileRow {
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: format!("{id} name"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: Some("test...hint".to_string()),
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: TEST_STAMP.to_string(),
                updated_at: TEST_STAMP.to_string(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
            },
            encrypted_payload: b"encrypted".to_vec(),
        }
    }

    fn activate(db: &Db, id: &str, agent: AgentKind) {
        db.insert_profile(&active_default_row(id, agent)).unwrap();
        db.set_active_default(agent, id, TEST_STAMP).unwrap();
    }

    fn cli(binary: &str, installed: bool) -> CliStatus {
        CliStatus {
            name: binary.to_string(),
            binary: binary.to_string(),
            installed,
            path: None,
            version: None,
        }
    }

    // CliStatus 未派生 PartialEq（models.rs 不在本次改动范围），比较快照
    // 内容时投影为可比较的字段元组。
    fn snapshot_key(clis: &[CliStatus]) -> Vec<(&str, &str, bool)> {
        clis.iter()
            .map(|c| (c.name.as_str(), c.binary.as_str(), c.installed))
            .collect()
    }

    // S1 契约⑥：omp（CLI 未安装）默认态被归零但卡片仍在；claude（CLI 已
    // 安装）默认态原样保留。注入模拟 CliStatus，不依赖宿主机 CLI 状态。
    #[test]
    fn reconcile_uninstalled_active_defaults_clears_flag_but_keeps_row() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        activate(&db, "omp-1", AgentKind::Omp);
        activate(&db, "claude-1", AgentKind::Claude);

        let clis = [cli("omp", false), cli("claude", true)];
        let cleared = reconcile_uninstalled_active_defaults(&db, &clis);

        assert_eq!(cleared, 1);
        // omp：默认标志归零，但 profile 行本身不删（仅改标志位）。
        let omp_row = db.get_profile("omp-1").unwrap().expect("omp card survives");
        assert!(!omp_row.summary.is_active_default);
        assert!(db.get_active_default(AgentKind::Omp).unwrap().is_none());
        // claude：CLI 在位 -> 默认态不动。
        let claude_default = db.get_active_default(AgentKind::Claude).unwrap().unwrap();
        assert_eq!(claude_default.id, "claude-1");
        assert!(claude_default.is_active_default);
    }

    // binary 表按 to_lowercase() 归一：混合大小写的 CLI 名也能命中。
    #[test]
    fn reconcile_matches_binaries_case_insensitively() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        activate(&db, "omp-1", AgentKind::Omp);
        activate(&db, "claude-1", AgentKind::Claude);

        let clis = [cli("OMP", false), cli("Claude", true)];
        let cleared = reconcile_uninstalled_active_defaults(&db, &clis);

        assert_eq!(cleared, 1);
        assert!(db.get_active_default(AgentKind::Omp).unwrap().is_none());
        assert!(db.get_active_default(AgentKind::Claude).unwrap().is_some());
    }

    // from_path 变体：归零行数与保留的默认态严格等于 `is_agent_cli_installed`
    // 对宿主机的同时求值（自洽断言，通过与否不依赖具体装了哪些 CLI）。
    #[test]
    fn reconcile_from_path_clears_exactly_uninstalled_agents() {
        let tmp = tempdir().unwrap();
        let db = Db::open(&tmp.path().join("test.db")).unwrap();
        for agent in AgentKind::ALL {
            activate(&db, &format!("{}-default", agent.as_str()), agent);
        }

        let expected: usize = AgentKind::ALL
            .iter()
            .filter(|agent| !is_agent_cli_installed(**agent))
            .count();

        let cleared = reconcile_uninstalled_active_defaults_from_path(&db);
        assert_eq!(cleared, expected);

        for agent in AgentKind::ALL {
            let has_default = db.get_active_default(agent).unwrap().is_some();
            assert_eq!(
                has_default,
                is_agent_cli_installed(agent),
                "agent {} default flag should track CLI installation",
                agent.as_str()
            );
        }
    }

    // S1 契约⑥④：TTL（30s）内第二次调用命中缓存，probe_fn 恰好被调 1 次
    // （契约原文「30s 内命中不重调 probe_fn」→ 期望 calls == 1），且返回的
    // 快照内容与首次探测一致（第二次探测返回不同内容以证明吃的是缓存）。
    #[test]
    fn get_or_probe_with_serves_cache_within_ttl() {
        let cache = CliCache(Mutex::new(None));
        let calls = Cell::new(0usize);
        let t0 = Instant::now();

        let first = get_or_probe_with(&cache, t0, Duration::from_secs(30), false, || {
            calls.set(calls.get() + 1);
            vec![cli("claude", true)]
        });
        let second = get_or_probe_with(
            &cache,
            t0 + Duration::from_secs(10),
            Duration::from_secs(30),
            false,
            || {
                calls.set(calls.get() + 1);
                vec![cli("claude", false)]
            },
        );

        assert_eq!(calls.get(), 1, "within TTL probe_fn must run exactly once");
        assert_eq!(snapshot_key(&second), snapshot_key(&first));
        assert_eq!(snapshot_key(&second), snapshot_key(&[cli("claude", true)]));
    }

    // S1 契约⑥④：过 TTL（>30s）后必须重探（契约原文「过 TTL 后重探」→
    // 期望 calls == 2），且返回新探测的快照内容。
    #[test]
    fn get_or_probe_with_reprobes_after_ttl_expiry() {
        let cache = CliCache(Mutex::new(None));
        let calls = Cell::new(0usize);
        let t0 = Instant::now();

        get_or_probe_with(&cache, t0, Duration::from_secs(30), false, || {
            calls.set(calls.get() + 1);
            vec![cli("claude", true)]
        });
        let after_ttl = get_or_probe_with(
            &cache,
            t0 + Duration::from_secs(31),
            Duration::from_secs(30),
            false,
            || {
                calls.set(calls.get() + 1);
                vec![cli("claude", false)]
            },
        );

        assert_eq!(calls.get(), 2, "after TTL expiry probe_fn must run again");
        assert_eq!(snapshot_key(&after_ttl), snapshot_key(&[cli("claude", false)]));
    }

    // S1 契约⑥④：force_refresh=true 即便缓存仍新鲜（仅 1s）也穿透重探
    // （契约原文「force_refresh=true 穿透重探」→ 期望 calls == 2）；穿透
    // 刷新缓存后，后续普通调用命中新快照、不再重调（calls 保持 2）。
    #[test]
    fn get_or_probe_with_force_refresh_probes_through() {
        let cache = CliCache(Mutex::new(None));
        let calls = Cell::new(0usize);
        let t0 = Instant::now();

        get_or_probe_with(&cache, t0, Duration::from_secs(30), false, || {
            calls.set(calls.get() + 1);
            vec![cli("claude", true)]
        });
        let forced = get_or_probe_with(
            &cache,
            t0 + Duration::from_secs(1),
            Duration::from_secs(30),
            true,
            || {
                calls.set(calls.get() + 1);
                vec![cli("claude", false)]
            },
        );

        assert_eq!(calls.get(), 2, "force_refresh must bypass the fresh cache");
        assert_eq!(snapshot_key(&forced), snapshot_key(&[cli("claude", false)]));

        let served = get_or_probe_with(
            &cache,
            t0 + Duration::from_secs(2),
            Duration::from_secs(30),
            false,
            || {
                calls.set(calls.get() + 1);
                vec![cli("codex", true)]
            },
        );
        assert_eq!(
            calls.get(),
            2,
            "post-force call must be served from the refreshed snapshot"
        );
        assert_eq!(snapshot_key(&served), snapshot_key(&[cli("claude", false)]));
    }

    // S1 契约⑥④：is_refresh 解析 1/true/yes/TRUE 不区分大小写为 true；
    // 0/空串/其他串/None 一律 false（契约原文「接受 1/true/yes（不区分大小
    // 写），其余（含 0/空/None）为 false」；?refresh=1 接缝不得收窄）。
    #[test]
    fn overview_query_is_refresh_parses_values() {
        fn q(refresh: Option<&str>) -> bool {
            OverviewQuery {
                refresh: refresh.map(str::to_string),
            }
            .is_refresh()
        }

        assert!(q(Some("1")));
        assert!(q(Some("true")));
        assert!(q(Some("yes")));
        assert!(q(Some("TRUE")));
        assert!(q(Some("Yes")));
        assert!(!q(Some("0")));
        assert!(!q(Some("")));
        assert!(!q(Some("false")));
        assert!(!q(None));
    }

    // ---- I-029 / I-047 rotate capabilities（S1 → S4 契约）----

    use crate::config::AppConfig;
    use crate::crypto::CryptoService;
    use crate::herdr::HerdrClient;
    use crate::oauth::OAuthManager;

    fn rotate_test_state(tmp: &tempfile::TempDir) -> AppState {
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let config = AppConfig::resolve(
            Some(tmp.path().join("data")),
            Some(home.clone()),
            "127.0.0.1".into(),
            0,
            None,
            Vec::new(),
        )
        .unwrap();
        let crypto = CryptoService::load_or_create(&config.data_dir).unwrap();
        let db = Db::open(&config.db_path()).unwrap();
        AppState {
            config,
            db: db.clone(),
            crypto: crypto.clone(),
            herdr: HerdrClient::new(home),
            oauth: OAuthManager::new(db, crypto),
        }
    }

    fn rotate_profile_row(id: &str, agent: AgentKind) -> ProfileRow {
        ProfileRow {
            summary: ProfileSummary {
                id: id.to_string(),
                agent,
                name: format!("{id} card"),
                auth_kind: AuthKind::ApiKey,
                base_url: None,
                model: None,
                credential_hint: None,
                tags: vec![],
                notes: None,
                is_active_default: false,
                created_at: TEST_STAMP.to_string(),
                updated_at: TEST_STAMP.to_string(),
                last_checked_at: None,
                last_check_status: None,
                last_check_message: None,
                quota: None,
                runtime_settings: None,
                cached_models: None,
                pi_provider_id: None,
                pi_live_enabled: None,
            },
            encrypted_payload: b"encrypted".to_vec(),
        }
    }

    // 双过滤门禁（注入式安装探测，不依赖宿主机）：非活跃默认卡永不出现；
    // 活跃默认但安装门禁为 false 的 agent 永不出现；两者同时满足才出现。
    #[test]
    fn rotate_capabilities_double_gate_filters_agents() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        state
            .db
            .insert_profile(&rotate_profile_row("claude-on", AgentKind::Claude))
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Claude, "claude-on", TEST_STAMP)
            .unwrap();
        // C022-a：ApiKey 卡共享链绝不回落官方精选 —— 预置持久化模型缓存供
        // 下方 models 非空断言（断言本身原样保留）。
        state
            .db
            .set_profile_cached_models(
                "claude-on",
                Some(&[crate::models::RuntimeModelOption {
                    id: "claude-cached-1".into(),
                    name: Some("Cached 1".into()),
                    context_window: None,
                    reasoning_levels: Some(vec!["low".into()]),
                }]),
            )
            .unwrap();
        // claude 非活跃默认卡：永不出现。
        state
            .db
            .insert_profile(&rotate_profile_row("claude-off", AgentKind::Claude))
            .unwrap();
        // kimi 有卡但无活跃默认：不出现。
        state
            .db
            .insert_profile(&rotate_profile_row("kimi-off", AgentKind::Kimi))
            .unwrap();
        // codex 活跃默认但安装门禁 false：不出现。
        state
            .db
            .insert_profile(&rotate_profile_row("codex-gated", AgentKind::Codex))
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Codex, "codex-gated", TEST_STAMP)
            .unwrap();

        let only_claude = |agent: AgentKind| agent == AgentKind::Claude;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &only_claude,
        )
        .unwrap();
        let ids: Vec<&str> = response.agents.iter().map(|a| a.agent.as_str()).collect();
        assert_eq!(ids, vec!["claude"]);
        let claude = &response.agents[0];
        assert_eq!(claude.engine, "claude");
        assert_eq!(claude.label, "Claude Code");
        assert_eq!(claude.binary, "claude");
        assert!(claude.installed);
        assert_eq!(claude.profile_id.as_deref(), Some("claude-on"));
        assert_eq!(claude.auth_kind, "api_key");
        assert!(claude.supports_effort_cli);
        assert!(!claude.models.is_empty());

        // 换门禁：只放行 kimi 且 kimi 激活默认 -> 只剩 kimi，且
        // supportsEffortCli=false（Kimi 无 effort 旗标）。
        state
            .db
            .set_active_default(AgentKind::Kimi, "kimi-off", TEST_STAMP)
            .unwrap();
        let only_kimi = |agent: AgentKind| agent == AgentKind::Kimi;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &only_kimi,
        )
        .unwrap();
        assert_eq!(response.agents.len(), 1);
        let kimi = &response.agents[0];
        assert_eq!(kimi.engine, "kimi");
        assert_eq!(kimi.binary, "kimi");
        assert!(!kimi.supports_effort_cli);
    }

    // 模型来源优先级：cached_models_json 持久化缓存优先，未命中回落官方
    // 精选列表；Kimi 优先零网络读宿主 config.toml（含逐模型 default_effort）。
    #[test]
    fn rotate_capabilities_models_cached_first_and_kimi_config_default_effort() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        state
            .db
            .insert_profile(&rotate_profile_row("claude-c", AgentKind::Claude))
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Claude, "claude-c", TEST_STAMP)
            .unwrap();
        state
            .db
            .set_profile_cached_models(
                "claude-c",
                Some(&[crate::models::RuntimeModelOption {
                    id: "claude-fake-9".into(),
                    name: Some("Fake 9".into()),
                    context_window: Some(200_000),
                    reasoning_levels: Some(vec!["low".into()]),
                }]),
            )
            .unwrap();
        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let claude = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Claude)
            .unwrap();
        assert_eq!(claude.models.len(), 1);
        assert_eq!(claude.models[0].id, "claude-fake-9");
        assert_eq!(claude.models[0].label, "Fake 9");
        assert_eq!(claude.models[0].efforts, vec!["low".to_string()]);
        assert_eq!(claude.models[0].default_effort, None);

        // C022-b：清空持久化缓存后 ApiKey 卡绝不回落官方精选（I-051 硬红线
        // 替换旧「清缓存回落 claude-opus-4-5」子步骤：卡仍在端点里，模型
        // 列表降级为空，不含任何官方 id）。
        state.db.set_profile_cached_models("claude-c", None).unwrap();
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let claude = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Claude)
            .unwrap();
        assert!(
            !claude.models.iter().any(|m| m.id == "claude-opus-4-5"),
            "ApiKey 卡清缓存后绝不回落官方精选"
        );
        assert!(claude.models.is_empty());

        // Kimi：宿主 config.toml [models] 段 -> display_name/efforts/default_effort。
        let cfg_toml = "[models.\"kimi-code/k3\"]\nprovider = \"managed:kimi-code\"\nmodel = \"k3\"\ndisplay_name = \"K3\"\nsupport_efforts = [\"low\", \"high\"]\ndefault_effort = \"high\"\n\n[models.\"kimi-code/fast\"]\nprovider = \"managed:kimi-code\"\nmodel = \"fast\"\ndisplay_name = \"Fast\"\n";
        std::fs::create_dir_all(state.config.user_home.join(".kimi-code")).unwrap();
        std::fs::write(
            state
                .config
                .user_home
                .join(".kimi-code/config.toml"),
            cfg_toml,
        )
        .unwrap();
        // C023-e：宿主 config.toml 快照卡场景 —— 显式 LiveSnapshot（1 行；
        // 共享链 ApiKey 先行分支保持不变，ApiKey 卡绝不读宿主 config.toml）。
        let mut kimi_row = rotate_profile_row("kimi-c", AgentKind::Kimi);
        kimi_row.summary.auth_kind = AuthKind::LiveSnapshot;
        state.db.insert_profile(&kimi_row).unwrap();
        state
            .db
            .set_active_default(AgentKind::Kimi, "kimi-c", TEST_STAMP)
            .unwrap();
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let kimi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Kimi)
            .unwrap();
        let k3 = kimi
            .models
            .iter()
            .find(|m| m.id == "kimi-code/k3")
            .unwrap();
        assert_eq!(k3.label, "K3");
        assert_eq!(k3.efforts, vec!["low".to_string(), "high".to_string()]);
        assert_eq!(k3.default_effort.as_deref(), Some("high"));
        let fast = kimi
            .models
            .iter()
            .find(|m| m.id == "kimi-code/fast")
            .unwrap();
        assert!(fast.efforts.is_empty(), "无 support_efforts -> 空数组");
        assert_eq!(fast.default_effort, None);
    }

    // 快照落盘：原子写 <data_dir>/rotate-capabilities.json；camelCase 键名逐字
    // 匹配契约 1；零密钥（payload 内的假 API Key 与 hint 都不出现）。
    #[test]
    fn rotate_snapshot_atomic_secret_free_and_schema_camelcase() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        let mut row = rotate_profile_row("claude-sec", AgentKind::Claude);
        row.summary.credential_hint = Some("sk-ab...cd".to_string());
        let payload = crate::models::SecretPayload {
            api_key: Some("sk-rotate-secret-999".into()),
            // C022-d：补主模型字段（ApiKey 共享链 model 兑底提取来源）；
            // models 非空断言与全部零密钥断言原样保留。
            model: Some("claude-fake-9".into()),
            ..Default::default()
        };
        row.encrypted_payload = state
            .crypto
            .encrypt_json(&payload)
            .unwrap()
            .into_bytes();
        state.db.insert_profile(&row).unwrap();
        state
            .db
            .set_active_default(AgentKind::Claude, "claude-sec", TEST_STAMP)
            .unwrap();

        write_rotate_capabilities_snapshot(&state).unwrap();
        let path = state.config.data_dir.join("rotate-capabilities.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-rotate-secret-999"), "零密钥红线");
        assert!(!text.contains("sk-ab...cd"), "hint 不入快照");
        let val: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(val.get("updatedAt").and_then(Value::as_str).is_some());
        let agents = val["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        for key in [
            "agent",
            "engine",
            "label",
            "binary",
            "installed",
            "profileId",
            "profileName",
            "authKind",
            "defaultModel",
            "defaultEffort",
            "supportsEffortCli",
            "models",
        ] {
            assert!(agent.get(key).is_some(), "missing key {key}");
        }
        assert_eq!(agent["supportsEffortCli"], true);
        let models = agent["models"].as_array().unwrap();
        assert!(!models.is_empty());
        for key in ["id", "label", "efforts", "defaultEffort"] {
            assert!(models[0].get(key).is_some(), "missing model key {key}");
        }
        assert!(models[0]["efforts"].is_array());
    }

    // ---- I-051：ApiKey 卡共享链 + 思考档位回退（契约新增单测）----

    // claude API 卡（enabled_models 来源）：只返回其配置的 glm 模型（带 5 档
    // 思考 + 逐模型 defaultEffort 覆盖），绝不跌落官方精选（不含
    // claude-opus-4-5 等官方 id）。
    #[test]
    fn rotate_capabilities_claude_api_card_returns_configured_glm_models_only() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        let row = rotate_profile_row("claude-glm", AgentKind::Claude);
        let mut model_thinking_levels = std::collections::HashMap::new();
        model_thinking_levels.insert("glm-5.4".to_string(), "high".to_string());
        let settings = crate::models::ProfileRuntimeSettings {
            default_model: Some("glm-5.4".into()),
            default_thinking_level: Some("medium".into()),
            model_thinking_levels,
            enabled_models: Some(vec![crate::models::RuntimeModelOption {
                id: "glm-5.4".into(),
                name: Some("GLM 5.4".into()),
                context_window: Some(200_000),
                reasoning_levels: Some(
                    ["low", "medium", "high", "xhigh", "max"]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                ),
            }]),
            ..Default::default()
        };
        state.db.insert_profile(&row).unwrap();
        // insert_profile 不写 runtime_settings_json：经正规写通道落库后再激活。
        state
            .db
            .update_runtime_settings("claude-glm", Some(&settings), TEST_STAMP)
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Claude, "claude-glm", TEST_STAMP)
            .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let claude = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Claude)
            .unwrap();
        let ids: Vec<&str> = claude.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["glm-5.4"], "ApiKey 卡只回配置模型");
        assert_eq!(
            claude.models[0].efforts,
            vec!["low", "medium", "high", "xhigh", "max"]
        );
        assert_eq!(claude.models[0].default_effort.as_deref(), Some("high"));
        assert_eq!(claude.default_effort.as_deref(), Some("medium"));
        assert!(!claude.models.iter().any(|m| m.id == "claude-opus-4-5"), "ApiKey 卡绝不跌落官方精选");
    }

    // codex API 卡（cached_models 来源）：只返回其配置的 glm 模型与
    // ["low","high","max"] 档位，不含官方 gpt-5.1-codex-max。
    #[test]
    fn rotate_capabilities_codex_api_card_returns_configured_models_only() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        state
            .db
            .insert_profile(&rotate_profile_row("codex-glm", AgentKind::Codex))
            .unwrap();
        state
            .db
            .set_profile_cached_models(
                "codex-glm",
                Some(&[crate::models::RuntimeModelOption {
                    id: "glm-5.3".into(),
                    name: Some("GLM 5.3".into()),
                    context_window: None,
                    reasoning_levels: Some(vec!["low".into(), "high".into(), "max".into()]),
                }]),
            )
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Codex, "codex-glm", TEST_STAMP)
            .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let codex = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Codex)
            .unwrap();
        let ids: Vec<&str> = codex.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["glm-5.3"], "ApiKey 卡只回配置模型");
        assert_eq!(codex.models[0].efforts, vec!["low", "high", "max"]);
        assert!(
            !codex.models.iter().any(|m| m.id == "gpt-5.1-codex-max"),
            "ApiKey 卡绝不跌落官方精选"
        );
    }

    // pi API 卡（解密 payload 提取来源）：返回真实配置模型（零官方兑底、
    // 零密钥入快照）。C028 裁决 A：夹具补 `piProviderId: "zhipu"`（保持
    // payload 提取原意），断言对齐 C027 的 `<provider_id>/<model_id>` 限定
    // 前缀与 `<name> · <provider_id>` 标签。
    #[test]
    fn rotate_capabilities_pi_api_card_returns_real_models_from_payload() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        let mut row = rotate_profile_row("pi-glm", AgentKind::Pi);
        let mut provider_options = std::collections::HashMap::new();
        provider_options.insert(
            "piModelConfigs".to_string(),
            r#"[{"id":"glm-5.4","name":"GLM 5.4"},{"id":"glm-5.3"}]"#.to_string(),
        );
        provider_options.insert("piProviderId".to_string(), "zhipu".to_string());
        let payload = crate::models::SecretPayload {
            api_key: Some("sk-pi-rotate-1".into()),
            provider_options,
            ..Default::default()
        };
        row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
        state.db.insert_profile(&row).unwrap();
        state
            .db
            .set_active_default(AgentKind::Pi, "pi-glm", TEST_STAMP)
            .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .unwrap();
        let ids: Vec<&str> = pi.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["zhipu/glm-5.4", "zhipu/glm-5.3"],
            "pi API 卡返回真实配置模型"
        );
        assert_eq!(pi.models[0].label, "GLM 5.4 · zhipu");
    }

    // rotate_model_from_option：Some([]) 严格保持无档位（Antigravity
    // Orchestrator）；None 回落平台档位（优先逐模型）；rt_settings 的
    // modelThinkingLevels 覆盖 defaultEffort（忽略大小写匹配模型 id）。
    #[test]
    fn rotate_model_from_option_some_empty_stays_empty_and_none_falls_back_to_platform() {
        let orchestrator = RuntimeModelOption {
            id: "orchestrator".into(),
            name: Some("Orchestrator".into()),
            context_window: None,
            reasoning_levels: Some(vec![]),
        };
        let cap = rotate_model_from_option(AgentKind::Antigravity, &orchestrator, None);
        assert!(cap.efforts.is_empty(), "Some([]) 必须严格保持 []");
        assert_eq!(cap.default_effort, None);

        let unknown = RuntimeModelOption {
            id: "glm-5.4".into(),
            name: None,
            context_window: None,
            reasoning_levels: None,
        };
        // Kimi：None → runtime_capabilities(Kimi).per_model_thinking_levels。
        let cap = rotate_model_from_option(AgentKind::Kimi, &unknown, None);
        assert_eq!(cap.efforts, vec!["low", "high", "max"]);
        // Antigravity：None → 五档逐模型阶梯。
        let cap = rotate_model_from_option(AgentKind::Antigravity, &unknown, None);
        assert_eq!(
            cap.efforts,
            crate::providers::antigravity::AGY_RUNTIME_THINKING_LEVELS
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        );

        // rt_settings.modelThinkingLevels 覆盖 defaultEffort（忽略大小写）。
        let mut model_thinking_levels = std::collections::HashMap::new();
        model_thinking_levels.insert("GLM-5.4".to_string(), "high".to_string());
        let settings = ProfileRuntimeSettings {
            model_thinking_levels,
            ..Default::default()
        };
        let cap = rotate_model_from_option(AgentKind::Kimi, &unknown, Some(&settings));
        assert_eq!(cap.efforts, vec!["low", "high", "max"]);
        assert_eq!(cap.default_effort.as_deref(), Some("high"));
    }

    // 快照健壮性：ApiKey 卡绝不跌落官方精选 —— 垃圾 payload（解密失败）按卡
    // 降级为空模型列表，卡片本身仍出现在端点里（不拖垮全平台响应）。
    #[test]
    fn rotate_capabilities_corrupt_api_key_card_degrades_to_empty_models() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        state
            .db
            .insert_profile(&rotate_profile_row("kimi-corrupt", AgentKind::Kimi))
            .unwrap();
        state
            .db
            .set_active_default(AgentKind::Kimi, "kimi-corrupt", TEST_STAMP)
            .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let kimi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Kimi)
            .expect("解密失败按卡降级，卡片仍在端点里");
        assert!(kimi.models.is_empty(), "解密失败降级为空模型列表");
    }

    // ---- I-056 / V1-001：能力清单 profileName 邮箱零泄露（纯脱敏单测）----

    // 含邮箱 profileName 多场景脱敏：括号包裹（半角/全角/尖括号/无空格紧贴）、
    // 裸邮箱、多邮箱、孤立括号压缩；非邮箱括号内容与无邮箱名原样保留。
    #[test]
    fn sanitize_rotate_profile_name_strips_bracketed_and_bare_email_tokens() {
        // R1 复现链原样样本：OAuth 默认命名 `{agent} ({email})`。
        assert_eq!(
            sanitize_rotate_profile_name("kimi (user@example.com)", "Kimi Code"),
            "kimi"
        );
        // 全角括号与尖括号包裹同样剥离。
        assert_eq!(
            sanitize_rotate_profile_name("kimi（user@example.com）", "Kimi Code"),
            "kimi"
        );
        assert_eq!(
            sanitize_rotate_profile_name("User <a@b.cn>", "Codex CLI"),
            "User"
        );
        // 无空格紧贴：`kimi(user@example.com)` → `kimi`。
        assert_eq!(
            sanitize_rotate_profile_name("kimi(user@example.com)", "Kimi Code"),
            "kimi"
        );
        // 括号内含首尾空白：`" ( a@b.cn ) "` → 全剥光 → fallback。
        assert_eq!(
            sanitize_rotate_profile_name(" ( a@b.cn ) ", "Pi"),
            "Pi"
        );
        // 契约样本：`"Work (a@b.cn) prod"` → `"Work prod"`（多余空白压缩）。
        assert_eq!(
            sanitize_rotate_profile_name("Work (a@b.cn) prod", "Pi"),
            "Work prod"
        );
        // 多邮箱：全部剥离，非邮箱词保留。
        assert_eq!(
            sanitize_rotate_profile_name("a@x.com and b@y.com", "Pi"),
            "and"
        );
        assert_eq!(
            sanitize_rotate_profile_name("Work (a@x.com) (b@y.com) end", "Pi"),
            "Work end"
        );
        // 裸邮箱（无任何非邮箱内容）→ fallback_label。
        assert_eq!(
            sanitize_rotate_profile_name("user@example.com", "Kimi Code"),
            "Kimi Code"
        );
        // 纯空白 → fallback_label。
        assert_eq!(sanitize_rotate_profile_name("   ", "Antigravity"), "Antigravity");
        // 孤立空括号对压缩：`"name ()"` → `"name"`。
        assert_eq!(sanitize_rotate_profile_name("name ()", "Pi"), "name");
        // 非邮箱括号内容原样保留（绝不误伤普通档案名）。
        assert_eq!(
            sanitize_rotate_profile_name("Work (draft)", "Pi"),
            "Work (draft)"
        );
        assert_eq!(
            sanitize_rotate_profile_name("Rotate Claude", "Claude Code"),
            "Rotate Claude"
        );
    }

    // 脱敏只影响输出：纯函数不触碰 DB。同链重复调用幂等；括号内层非恰一
    // 邮箱 token（含额外单词）时不整组误删，仅 token 级剥邮箱词（孤立闭括号
    // 保留——契约样本之外的边缘态，无论怎样都不会残留 `@`）。
    #[test]
    fn sanitize_rotate_profile_name_is_idempotent_and_keeps_non_email_bracket_content() {
        assert_eq!(
            sanitize_rotate_profile_name("Work (a@b.cn work)", "Pi"),
            "Work work)"
        );
        // 幂等：已脱敏名再次过链不变。
        assert_eq!(
            sanitize_rotate_profile_name(
                &sanitize_rotate_profile_name("kimi (user@example.com)", "Kimi Code"),
                "Kimi Code"
            ),
            "kimi"
        );
    }

    // ---- C027：Pi 多生效卡聚合 + `<provider>/<model>` 消歧 ----

    /// Pi 多厂商聚合：全部 `pi_live_enabled == true` 生效卡（同 provider_id
    /// 至多 1 张，默认卡排最前）的模型汇总，每条 id 限定为
    /// `<provider_id>/<model_id>`，label 注明来源 provider，default_model
    /// 同步限定 —— `zai-coding-cn/glm-5.3-flash` vs
    /// `opencode-go/glm-5.3-flash` 同名模型互不吞并。
    #[test]
    fn rotate_capabilities_pi_aggregates_live_cards_and_qualifies_provider_ids() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        // 宿主 auth.json：三家生效密钥（卡 zai-dup 故意不命中，验证互斥）。
        let agent_dir = state.config.user_home.join(".pi").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("auth.json"),
            r#"{
              "zai-coding-cn": {"type":"api_key","key":"sk-zai-rot"},
              "opencode-go": {"type":"api_key","key":"sk-ocg-rot"}
            }"#,
        )
        .unwrap();

        let make_pi_card = |id: &str, pid: &str, key: &str, active: bool| {
            let mut provider_options = std::collections::HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            provider_options.insert(
                "piModelConfigs".to_string(),
                r#"[{"id":"glm-5.3-flash","name":"GLM 5.3 Flash"}]"#.to_string(),
            );
            let payload = crate::models::SecretPayload {
                api_key: Some(key.to_string()),
                provider_options,
                ..Default::default()
            };
            let mut row = rotate_profile_row(id, AgentKind::Pi);
            row.summary.is_active_default = active;
            row.summary.model = Some("glm-5.3-flash".into());
            row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
            row
        };

        // zai 默认卡 + opencode-go 生效卡 + 同 provider 不命中卡。
        state
            .db
            .insert_profile(&make_pi_card("pi-zai", "zai-coding-cn", "sk-zai-rot", true))
            .unwrap();
        state
            .db
            .insert_profile(&make_pi_card("pi-ocg", "opencode-go", "sk-ocg-rot", false))
            .unwrap();
        state
            .db
            .insert_profile(&make_pi_card(
                "pi-dup",
                "zai-coding-cn",
                "sk-wrong-key",
                false,
            ))
            .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .expect("live cards present → Pi in response");
        let ids: Vec<&str> = pi.models.iter().map(|m| m.id.as_str()).collect();
        // 限定 ID 去重保序：同名模型两厂商各占一条，互不吞并；不命中卡绝不混入。
        assert_eq!(
            ids,
            vec!["zai-coding-cn/glm-5.3-flash", "opencode-go/glm-5.3-flash"],
            "ids: {ids:?}"
        );
        assert_eq!(pi.models[0].label, "GLM 5.3 Flash · zai-coding-cn");
        assert_eq!(pi.models[1].label, "GLM 5.3 Flash · opencode-go");
        // 默认卡排最前 → profileId 是 zai 默认卡；default_model 同步限定。
        assert_eq!(pi.profile_id.as_deref(), Some("pi-zai"));
        assert_eq!(
            pi.default_model.as_deref(),
            Some("zai-coding-cn/glm-5.3-flash")
        );
    }
    // ==================== Stage-049：rotate-capabilities 严格消费全局配置 ====================

    fn write_pi_host_auth(state: &AppState, json: &str) {
        let agent_dir = state.config.user_home.join(".pi").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("auth.json"), json).unwrap();
    }

    /// ① 全局配置存在：models 严格来自 enabled_models（≤10 截断）且仅保留
    ///    provider 仍生效的条目（限定 `<provider>/<model>`，不加就空）；
    ///    default_model / default_effort / 逐模型 default_effort 取全局配置。
    /// ② 移除厂商（auth.json 删键）→ 其模型自动过滤。
    /// ③ data_dir=None（048 原签名）→ 既有按卡聚合逻辑不变。
    #[test]
    fn rotate_capabilities_consumes_global_pi_family_config_strictly() {
        let tmp = tempdir().unwrap();
        let state = rotate_test_state(&tmp);
        // 两家生效密钥。
        write_pi_host_auth(
            &state,
            r#"{
              "zai-coding-cn": {"type":"api_key","key":"sk-zai-global"},
              "opencode-go": {"type":"api_key","key":"sk-ocg-global"}
            }"#,
        );
        let make_card = |id: &str, pid: &str, key: &str, active: bool| {
            let mut provider_options = std::collections::HashMap::new();
            provider_options.insert("piProviderId".to_string(), pid.to_string());
            provider_options.insert(
                "piModelConfigs".to_string(),
                r#"[{"id":"glm-5.3-flash","name":"GLM 5.3 Flash"}]"#.to_string(),
            );
            let payload = crate::models::SecretPayload {
                api_key: Some(key.to_string()),
                provider_options,
                ..Default::default()
            };
            let mut row = rotate_profile_row(id, AgentKind::Pi);
            row.summary.model = Some("glm-5.3-flash".into());
            row.summary.is_active_default = active;
            row.encrypted_payload = state.crypto.encrypt_json(&payload).unwrap().into_bytes();
            row
        };
        state
            .db
            .insert_profile(&make_card(
                "pi-zai-g",
                "zai-coding-cn",
                "sk-zai-global",
                true,
            ))
            .unwrap();
        state
            .db
            .insert_profile(&make_card(
                "pi-ocg-g",
                "opencode-go",
                "sk-ocg-global",
                false,
            ))
            .unwrap();

        // 全局配置：两家模型 + default_model/default_effort/逐模型档位。
        let global = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            default_thinking_level: Some("high".into()),
            model_thinking_levels: std::collections::HashMap::from([(
                "zai-coding-cn/glm-5.4".to_string(),
                "low".to_string(),
            )]),
            enabled_models: Some(vec![
                RuntimeModelOption {
                    id: "zai-coding-cn/glm-5.4".into(),
                    name: Some("GLM 5.4".into()),
                    context_window: Some(1_048_576),
                    reasoning_levels: None,
                },
                RuntimeModelOption {
                    id: "opencode-go/glm-5.3-flash".into(),
                    name: None,
                    context_window: None,
                    reasoning_levels: None,
                },
            ]),
            ..Default::default()
        };
        crate::api::profiles::save_global_pi_family_runtime_settings(
            &state.config.data_dir,
            AgentKind::Pi,
            &global,
        )
        .unwrap();

        let all = |_: AgentKind| true;
        let response = build_rotate_capabilities_response_with_data_dir(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            Some(&state.config.data_dir),
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .expect("全局配置 + 生效卡 → Pi 在响应中");
        let ids: Vec<&str> = pi.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["zai-coding-cn/glm-5.4", "opencode-go/glm-5.3-flash"],
            "严格来自全局 enabled_models 且全部生效厂商"
        );
        assert_eq!(pi.default_model.as_deref(), Some("zai-coding-cn/glm-5.4"));
        assert_eq!(pi.default_effort.as_deref(), Some("high"));
        assert_eq!(pi.models[0].default_effort.as_deref(), Some("low"));
        assert_eq!(pi.models[0].label, "GLM 5.4 · zai-coding-cn");
        // 卡片元数据仍取生效卡（active 优先 → updated_at → id；此处 id 最小）。
        assert_eq!(pi.profile_id.as_deref(), Some("pi-zai-g"));

        // ② 移除 opencode-go 厂商（auth.json 删键）→ 其模型自动过滤。
        write_pi_host_auth(
            &state,
            r#"{"zai-coding-cn": {"type":"api_key","key":"sk-zai-global"}}"#,
        );
        let response = build_rotate_capabilities_response_with_data_dir(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            Some(&state.config.data_dir),
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .unwrap();
        let ids: Vec<&str> = pi.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["zai-coding-cn/glm-5.4"], "移除厂商自动过滤");

        // 不加就空：enabled_models 清空 → models=[]，条目元数据仍在。
        let empty = ProfileRuntimeSettings {
            default_model: Some("zai-coding-cn/glm-5.4".into()),
            ..Default::default()
        };
        crate::api::profiles::save_global_pi_family_runtime_settings(
            &state.config.data_dir,
            AgentKind::Pi,
            &empty,
        )
        .unwrap();
        let response = build_rotate_capabilities_response_with_data_dir(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            Some(&state.config.data_dir),
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .unwrap();
        assert!(pi.models.is_empty(), "enabled_models 空 → models 严格为空");
        assert_eq!(pi.default_model.as_deref(), Some("zai-coding-cn/glm-5.4"));

        // 超 10 截断：11 条仅取前 10。
        let many: Vec<RuntimeModelOption> = (0..11)
            .map(|i| RuntimeModelOption {
                id: format!("zai-coding-cn/model-{i}"),
                name: None,
                context_window: None,
                reasoning_levels: None,
            })
            .collect();
        let capped = ProfileRuntimeSettings {
            enabled_models: Some(many),
            ..Default::default()
        };
        crate::api::profiles::save_global_pi_family_runtime_settings(
            &state.config.data_dir,
            AgentKind::Pi,
            &capped,
        )
        .unwrap();
        let response = build_rotate_capabilities_response_with_data_dir(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            Some(&state.config.data_dir),
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .unwrap();
        assert_eq!(
            pi.models.len(),
            crate::api::profiles::MAX_GLOBAL_ENABLED_MODELS
        );

        // ③ 048 原签名（data_dir=None）：按卡聚合逻辑不变（全局配置被忽略）。
        let response = build_rotate_capabilities_response(
            &state.db,
            &state.crypto,
            &state.config.user_home,
            &all,
        )
        .unwrap();
        let pi = response
            .agents
            .iter()
            .find(|a| a.agent == AgentKind::Pi)
            .expect("048 路径：生效卡聚合");
        let ids: Vec<&str> = pi.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["zai-coding-cn/glm-5.3-flash"],
            "仅 zai 生效卡聚合"
        );
        assert_eq!(pi.profile_id.as_deref(), Some("pi-zai-g"));
    }
}
