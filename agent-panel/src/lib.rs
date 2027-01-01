mod account_dirs;
mod agent_config;
mod agy_usage;
pub mod api;
mod backup;
pub mod config;
pub mod crypto;
pub mod db;
mod engines;
mod github_auth;
pub mod herdr;
mod keyring_store;
mod liveness;
mod models;
pub mod net_access;
pub mod oauth;
mod providers;
mod quota;
mod sessions;
mod subcli_pool;
mod vendor_query;

pub use api::{build_embedded_router, build_internal_uds_router, build_router, AppState};

use axum::Router;
use config::AppConfig;
use crypto::CryptoService;
use db::Db;
use herdr::HerdrClient;
use oauth::OAuthManager;
use std::path::PathBuf;

/// Configuration options for initializing `agent-panel` in embedded mode
/// inside `codinghub-webd`.
#[derive(Debug, Clone)]
pub struct EmbeddedPanelOptions {
    pub data_dir: Option<PathBuf>,
    pub user_home: Option<PathBuf>,
    pub token: Option<String>,
    pub allow_cidrs: Vec<String>,
    /// Run startup reconciliation, housekeeping, and background refresh tasks.
    /// Set `false` for isolated/test instances.
    pub run_startup_tasks: bool,
}

impl Default for EmbeddedPanelOptions {
    fn default() -> Self {
        Self {
            data_dir: None,
            user_home: None,
            token: None,
            allow_cidrs: Vec::new(),
            run_startup_tasks: true,
        }
    }
}

/// Embedded `agent-panel` handle returned to `codinghub-webd`.
///
/// - `router` has `AppState` / `CryptoService` erased via `.with_state(state)`
///   and intentionally omits the standalone `ip_allowlist_middleware`,
///   `auth_middleware`, and `origin_middleware` (`webd` enforces portal auth,
///   role checks, same-origin checks, and active-seat guards outside it).
/// - `internal_uds_router` omits auth/Cookie/IP/origin middleware for the
///   `0600` `$XDG_RUNTIME_DIR/codinghub-agent-panel.sock` listener used by
///   `codinghub-core`.
pub struct EmbeddedPanel {
    pub state: AppState,
    pub router: Router,
    pub internal_uds_router: Router,
}

/// Build `AppState` from a resolved, directory-prepared `AppConfig`.
///
/// When `run_startup_tasks` is `true` (outside `#[cfg(test)]`), performs
/// startup CLI discovery and active-default/host-default reconciliation.
pub fn init_panel_state(config: AppConfig, run_startup_tasks: bool) -> anyhow::Result<AppState> {
    let crypto = CryptoService::load_or_create(&config.data_dir)?;
    let db = Db::open(&config.db_path())?;
    // I-043: retire `is_active_default` flags whose agent CLI has vanished
    // (flag-only; rows are never deleted). Excluded under `cfg(test)`.
    #[cfg(not(test))]
    {
        if run_startup_tasks {
            api::system::reconcile_uninstalled_active_defaults_from_path(&db);
        }
    }
    // 074 S1 (T256): warm CLI detection cache and reconcile defaults + built-in
    // host default accounts. Excluded under `cfg(test)`.
    #[cfg(not(test))]
    {
        if run_startup_tasks {
            let startup_clis = api::system::detect_clis_cached(true);
            api::system::reconcile_uninstalled_active_defaults(&db, &startup_clis);
            api::system::reconcile_builtin_host_default_accounts(
                &db,
                &crypto,
                &config,
                &startup_clis,
            );
        }
    }
    let _ = run_startup_tasks;
    let herdr = HerdrClient::new(config.user_home.clone());
    let oauth = OAuthManager::new(db.clone(), crypto.clone());

    Ok(AppState {
        config,
        db,
        crypto,
        herdr,
        oauth,
    })
}

/// Spawn non-blocking background startup tasks (legacy quota monitor cleanup
/// and `agy models` cache refresh). Must be called inside a Tokio runtime.
pub fn spawn_startup_tasks(state: &AppState) {
    #[cfg(not(test))]
    {
        agy_usage::spawn_legacy_quota_monitor_cleanup(state.clone());
        api::profiles::spawn_agy_models_startup_refresh(state.clone());
    }
    #[cfg(test)]
    {
        let _ = state;
    }
}

/// Initialize `agent-panel` for in-process embedding inside `codinghub-webd`.
pub fn init_embedded_panel(opts: EmbeddedPanelOptions) -> anyhow::Result<EmbeddedPanel> {
    let config = AppConfig::resolve(
        opts.data_dir,
        opts.user_home,
        "127.0.0.1".to_string(),
        0,
        opts.token,
        opts.allow_cidrs,
    )?;
    config.ensure_dirs()?;
    let state = init_panel_state(config, opts.run_startup_tasks)?;
    api::run_startup_housekeeping(&state);
    if opts.run_startup_tasks {
        spawn_startup_tasks(&state);
    }
    let router = api::build_embedded_router(state.clone());
    let internal_uds_router = api::build_internal_uds_router(state.clone());
    Ok(EmbeddedPanel {
        state,
        router,
        internal_uds_router,
    })
}
