mod account_dirs;
mod agy_quota_daemon;
mod api;
mod backup;
mod config;
mod crypto;
mod db;
mod github_auth;
mod herdr;
mod keyring_store;
mod models;
mod net_access;
mod oauth;
mod providers;
mod quota;
mod sessions;

use api::{build_router, AppState};
use clap::Parser;
use config::AppConfig;
use crypto::CryptoService;
use db::Db;
use herdr::HerdrClient;
use net_access::build_access_urls;
use oauth::OAuthManager;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[derive(Debug, Parser)]
#[command(
    name = "agent-panel",
    version,
    about = "Pure Web control plane for multi-agent auth vault and herdr-core instances"
)]
struct Cli {
    /// Host address to bind (also reads AGENT_PANEL_HOST, default 0.0.0.0)
    #[arg(long)]
    host: Option<String>,

    /// Port to listen on (ignored when --unix-socket / AGENT_PANEL_UNIX_SOCKET is set)
    #[arg(long, default_value_t = 7890)]
    port: u16,

    /// Listen on a Unix domain socket instead of a TCP port (also reads AGENT_PANEL_UNIX_SOCKET; for CodingHub embedded mode)
    #[arg(long)]
    unix_socket: Option<PathBuf>,

    /// Optional access token (disabled by default; also reads AGENT_PANEL_TOKEN)
    #[arg(long)]
    token: Option<String>,

    /// Explicitly disable access token authentication even if AGENT_PANEL_TOKEN is set (compatibility flag)
    #[arg(long, default_value_t = false)]
    no_auth: bool,

    /// Data directory (also reads AGENT_PANEL_DATA_DIR, default ~/.agent-panel)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Allowed client IP/CIDR ranges (repeatable or comma-separated; also reads AGENT_PANEL_ALLOW_CIDRS)
    #[arg(long = "allow-cidr", value_delimiter = ',')]
    allow_cidr: Vec<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("agent_panel=info,tower_http=info")),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let cli = Cli::parse();
    let host = cli
        .host
        .or_else(|| {
            std::env::var("AGENT_PANEL_HOST")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "0.0.0.0".to_string());

    let mut config = AppConfig::resolve(
        cli.data_dir,
        None,
        host,
        cli.port,
        cli.token,
        cli.allow_cidr,
    )?;
    config.ensure_dirs()?;
    let no_auth = cli.no_auth
        || matches!(
            std::env::var("AGENT_PANEL_NO_AUTH").as_deref(),
            Ok("1" | "true" | "TRUE" | "yes" | "YES")
        );
    config.apply_no_auth(no_auth);

    let crypto = CryptoService::load_or_create(&config.data_dir)?;
    let db = Db::open(&config.db_path())?;
    // I-043: at startup, retire `is_active_default` flags whose agent CLI has
    // vanished from this host (flag-only; rows are never deleted). Compiled out
    // under `cfg(test)` so offline integration tests never depend on the
    // host's CLI installation state.
    #[cfg(not(test))]
    api::system::reconcile_uninstalled_active_defaults_from_path(&db);
    let herdr = HerdrClient::new(config.user_home.clone());
    let oauth = OAuthManager::new(db.clone(), crypto.clone());

    let state = AppState {
        config: config.clone(),
        db,
        crypto,
        herdr,
        oauth,
    };

    // Stage 035 S1：Antigravity 隐藏 tmux 额度监控守护 — 后台仅做纯本地判活/拉起
    // reconcile（2s 首跑、每 60s 一轮），循环内绝不发送 /usage 抓屏。
    #[cfg(not(test))]
    agy_quota_daemon::spawn_background_watchdog(state.clone());

    let app = build_router(state);

    let unix_socket = cli.unix_socket.or_else(|| {
        std::env::var("AGENT_PANEL_UNIX_SOCKET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    });

    if let Some(sock_path) = unix_socket {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(parent) = sock_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if sock_path.exists() {
                let _ = std::fs::remove_file(&sock_path);
            }
            let unix_listener = tokio::net::UnixListener::bind(&sock_path)?;
            let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
            println!(
                "agent-panel listening on unix://{} (hub-managed, no TCP port)",
                sock_path.display()
            );
            println!("data directory: {}", config.data_dir.display());
            axum::serve(unix_listener, app).await?;
            let _ = std::fs::remove_file(&sock_path);
            return Ok(());
        }
        #[cfg(not(unix))]
        {
            anyhow::bail!("--unix-socket is only supported on Unix platforms");
        }
    }

    let addr: SocketAddr = match config.host.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, config.port),
        Err(_) => format!("{}:{}", config.host, config.port).parse()?,
    };
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(config.port);

    println!("agent-panel listening on http://{addr}");
    for url in build_access_urls(&config.host, local_port) {
        println!("  access URL: {url}");
    }
    println!(
        "allowed CIDRs: {}",
        config.allowlist.cidr_strings().join(", ")
    );
    println!("data directory: {}", config.data_dir.display());
    if config.token.is_some() {
        println!("token authentication: enabled (configured via --token / AGENT_PANEL_TOKEN)");
    } else {
        println!(
            "token authentication: disabled (default; protected by LAN IP CIDR allowlist)"
        );
    }

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}
