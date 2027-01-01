//! Embeddable library entry point for `codinghub-ovisd` (Stage 191-B).
//!
//! Exposes [`init_embedded_ovisd`] (returning the Axum [`Router`](axum::Router) and bounded-stop
//! [`EmbeddedOvisdHandle`]) and [`run_approval_hook_relay`] so `codinghub-webd` can host the
//! browser backend in-process while keeping the standalone `codinghub-ovisd` binary behavior
//! identical.

mod adapter_bridge;
mod approvals_runtime;
mod attach_filter;
mod codex_binding;
mod codex_store;
mod conv_runtime;
mod herdr_io;
mod herdr_stream;
mod herdr_ui;
mod process_probe;
mod routes;
mod session_core_bridge;
mod session_hub;
mod socket_guard;
mod state;
mod system_stats;

pub use approvals_runtime::run_approval_hook_relay;
pub use socket_guard::{bind_unix_socket_safely, UnixSocketGuard};
pub use state::BackendConfig;

use anyhow::Result;
use herdr_io::HerdrUdsClient;
use session_hub::SessionHub;
use state::{seed_state_dir_readonly, AppState, HerdrTransport};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Hard upper bound for `SessionHub` shutdown per Stage 191-D2 (`I-516`).
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// Startup options for running `codinghub-ovisd` embedded in-process or standalone.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedOvisdOptions {
    /// Unix domain socket path for standalone mode (falls back to `CODINGHUB_OVISD_SOCKET`).
    pub unix_socket: Option<PathBuf>,
    /// Isolated state directory (falls back to `CODINGHUB_OVISD_STATE_DIR`).
    pub state_dir: Option<PathBuf>,
    /// Optional read-only Ovis state directory for one-time initial seed
    /// (falls back to `CODINGHUB_OVIS_SEED_DIR`, `HERDR_PLUGIN_CONFIG_DIR`, `~/.config/ovis`).
    pub ovis_seed_dir: Option<PathBuf>,
    /// Explicit `herdr-core` Unix socket path (falls back to auto-discovery).
    pub herdr_socket: Option<PathBuf>,
    /// Optional herdr UI config path (falls back to `HERDR_CONFIG_PATH` / default lookup).
    pub herdr_config_path: Option<PathBuf>,
}

/// Lifecycle handle for an initialized `codinghub-ovisd` instance.
pub struct EmbeddedOvisdHandle {
    session_hub: Arc<SessionHub>,
    config: Arc<BackendConfig>,
}

impl EmbeddedOvisdHandle {
    /// Returns the resolved immutable [`BackendConfig`].
    #[must_use]
    pub fn config(&self) -> &BackendConfig {
        &self.config
    }

    /// Returns the resolved `herdr-core` socket path, if configured or discovered.
    #[must_use]
    pub fn herdr_socket(&self) -> Option<&Path> {
        self.config.herdr_socket.as_deref()
    }

    /// Stops `SessionHub` within [`DEFAULT_SHUTDOWN_TIMEOUT`] (3s).
    /// Returns `true` if shutdown completed before the deadline, `false` if it timed out.
    pub async fn stop(&self) -> bool {
        self.stop_with_timeout(DEFAULT_SHUTDOWN_TIMEOUT).await
    }

    /// Stops `SessionHub` within the specified `timeout`.
    /// Returns `true` if shutdown completed before the deadline, `false` if it timed out.
    pub async fn stop_with_timeout(&self, timeout: Duration) -> bool {
        bounded_shutdown(self.session_hub.stop(), timeout).await
    }
}

/// Runs `fut` with an upper-bound deadline, returning `true` if it completed in time.
pub async fn bounded_shutdown<F: Future<Output = ()>>(fut: F, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, fut).await.is_ok()
}

fn env_non_empty_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Resolves the runtime directory for `codinghub-ovisd` sockets and approvals.
#[must_use]
pub fn resolve_runtime_dir() -> PathBuf {
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        let trimmed = rt.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("codinghub-ovisd");
        }
    }
    PathBuf::from(format!("/tmp/codinghub-ovisd-{}", unsafe {
        libc::getuid()
    }))
}

/// Resolves the default isolated state directory for `codinghub-ovisd`.
#[must_use]
pub fn resolve_default_state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed)
                .join(".local")
                .join("state")
                .join("codinghub-ovisd");
        }
    }
    resolve_runtime_dir().join("state")
}

struct ResolvedPaths {
    runtime_dir: PathBuf,
    unix_socket: PathBuf,
    state_dir: PathBuf,
    approvals_dir: PathBuf,
    ovis_seed_dir: Option<PathBuf>,
    herdr_config_path: Option<PathBuf>,
}

fn resolve_paths(opts: &EmbeddedOvisdOptions) -> ResolvedPaths {
    let runtime_dir = resolve_runtime_dir();
    let unix_socket = opts
        .unix_socket
        .clone()
        .or_else(|| env_non_empty_path("CODINGHUB_OVISD_SOCKET"))
        .unwrap_or_else(|| runtime_dir.join("ovisd.sock"));
    let state_dir = opts
        .state_dir
        .clone()
        .or_else(|| env_non_empty_path("CODINGHUB_OVISD_STATE_DIR"))
        .unwrap_or_else(resolve_default_state_dir);
    let ovis_seed_dir = opts
        .ovis_seed_dir
        .clone()
        .or_else(|| env_non_empty_path("CODINGHUB_OVIS_SEED_DIR"))
        .or_else(|| env_non_empty_path("HERDR_PLUGIN_CONFIG_DIR"))
        .or_else(|| env_non_empty_path("HOME").map(|h| h.join(".config").join("ovis")));
    let approvals_dir = runtime_dir.join("approvals");
    let herdr_config_path = opts
        .herdr_config_path
        .clone()
        .or_else(|| env_non_empty_path("HERDR_CONFIG_PATH"))
        .or_else(|| {
            let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
            let home = env_map.get("HOME").cloned().unwrap_or_default();
            let platform = if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(windows) {
                "win32"
            } else {
                "linux"
            };
            let p = ovis_config_readers::herdr_sidebar::herdr_config_path(&env_map, platform, &home);
            if p.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(p))
            }
        });
    ResolvedPaths {
        runtime_dir,
        unix_socket,
        state_dir,
        approvals_dir,
        ovis_seed_dir,
        herdr_config_path,
    }
}

fn build_backend_config(paths: ResolvedPaths, herdr_socket: Option<PathBuf>) -> BackendConfig {
    BackendConfig {
        version: env!("CARGO_PKG_VERSION").to_string(),
        boot_id: Uuid::new_v4().to_string(),
        unix_socket: paths.unix_socket,
        runtime_dir: paths.runtime_dir,
        state_dir: paths.state_dir,
        approvals_dir: paths.approvals_dir,
        ovis_seed_dir: paths.ovis_seed_dir,
        herdr_socket,
        herdr_config_path: paths.herdr_config_path,
    }
}

/// Resolves a complete [`BackendConfig`] from `opts` without seeding disk or starting services.
#[must_use]
pub fn resolve_backend_config(opts: &EmbeddedOvisdOptions) -> BackendConfig {
    let paths = resolve_paths(opts);
    let herdr_socket = HerdrUdsClient::new(opts.herdr_socket.clone()).socket_path();
    build_backend_config(paths, herdr_socket)
}

/// Initializes an embeddable `codinghub-ovisd` instance, starts `SessionHub`, and returns the
/// stateful Axum [`Router`](axum::Router) alongside its bounded-shutdown [`EmbeddedOvisdHandle`].
pub async fn init_embedded_ovisd(
    opts: EmbeddedOvisdOptions,
) -> Result<(axum::Router, EmbeddedOvisdHandle)> {
    let paths = resolve_paths(&opts);

    // D-085: Ovis is strictly optional. Seed read-only if present; silently ignore any absence/failure.
    seed_state_dir_readonly(&paths.state_dir, paths.ovis_seed_dir.as_deref());

    let herdr = Arc::new(HerdrUdsClient::new(opts.herdr_socket.clone()));
    let resolved_herdr_socket = herdr.socket_path();
    let config = build_backend_config(paths, resolved_herdr_socket);

    let state = AppState::new(config, herdr);
    state.session_hub.start().await?;
    let handle = EmbeddedOvisdHandle {
        session_hub: Arc::clone(&state.session_hub),
        config: Arc::clone(&state.config),
    };
    let router = routes::build_router(state);
    Ok((router, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shutdown_timeout_is_at_most_three_seconds() {
        assert!(DEFAULT_SHUTDOWN_TIMEOUT > Duration::ZERO);
        assert!(DEFAULT_SHUTDOWN_TIMEOUT <= Duration::from_secs(3));
    }

    #[test]
    fn resolve_backend_config_honors_explicit_options() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock = tmp.path().join("ovisd.sock");
        let state_dir = tmp.path().join("state");
        let seed_dir = tmp.path().join("seed");
        let herdr_sock = tmp.path().join("herdr.sock");
        let herdr_cfg = tmp.path().join("herdr.toml");

        let opts = EmbeddedOvisdOptions {
            unix_socket: Some(sock.clone()),
            state_dir: Some(state_dir.clone()),
            ovis_seed_dir: Some(seed_dir.clone()),
            herdr_socket: Some(herdr_sock.clone()),
            herdr_config_path: Some(herdr_cfg.clone()),
        };

        let cfg = resolve_backend_config(&opts);
        assert_eq!(cfg.unix_socket, sock);
        assert_eq!(cfg.state_dir, state_dir);
        assert_eq!(cfg.ovis_seed_dir.as_deref(), Some(seed_dir.as_path()));
        assert_eq!(cfg.herdr_socket.as_deref(), Some(herdr_sock.as_path()));
        assert_eq!(cfg.herdr_config_path.as_deref(), Some(herdr_cfg.as_path()));
        assert_eq!(cfg.approvals_dir, cfg.runtime_dir.join("approvals"));
        assert!(!cfg.version.is_empty());
        assert!(Uuid::parse_str(&cfg.boot_id).is_ok());
    }

    #[tokio::test]
    async fn bounded_shutdown_completes_for_fast_future() {
        let completed = bounded_shutdown(async {}, Duration::from_millis(200)).await;
        assert!(completed, "fast shutdown future should complete within deadline");
    }

    #[tokio::test]
    async fn bounded_shutdown_times_out_for_hung_future() {
        let started = std::time::Instant::now();
        let completed =
            bounded_shutdown(std::future::pending::<()>(), Duration::from_millis(50)).await;
        assert!(!completed, "hung shutdown future should time out");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "bounded shutdown should return promptly after deadline"
        );
    }

    #[tokio::test]
    async fn embedded_handle_stop_with_timeout_is_bounded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let opts = EmbeddedOvisdOptions {
            unix_socket: Some(tmp.path().join("ovisd.sock")),
            state_dir: Some(tmp.path().join("state")),
            ovis_seed_dir: Some(tmp.path().join("seed-missing")),
            herdr_socket: Some(tmp.path().join("herdr-missing.sock")),
            herdr_config_path: None,
        };
        let cfg = resolve_backend_config(&opts);
        let herdr = Arc::new(HerdrUdsClient::new(cfg.herdr_socket.clone()));
        let state = AppState::new(cfg, herdr);
        let handle = EmbeddedOvisdHandle {
            session_hub: Arc::clone(&state.session_hub),
            config: Arc::clone(&state.config),
        };

        assert!(!handle.session_hub.is_stopped());
        let stopped_cleanly = handle.stop_with_timeout(Duration::from_millis(500)).await;
        assert!(stopped_cleanly, "idle SessionHub should stop cleanly within timeout");
        assert!(handle.session_hub.is_stopped());
    }
}
