use anyhow::Result;
use clap::Parser;
use codinghub_ovisd::{
    bind_unix_socket_safely, init_embedded_ovisd, run_approval_hook_relay, EmbeddedOvisdOptions,
};
use std::path::PathBuf;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[derive(Debug, Parser)]
#[command(
    name = "codinghub-ovisd",
    version,
    about = "CodingHub pure-Rust browser backend decoupling Ovis (Unix Domain Socket)"
)]
struct Cli {
    /// Unix domain socket path to listen on (also reads CODINGHUB_OVISD_SOCKET)
    #[arg(long)]
    unix_socket: Option<PathBuf>,

    /// Isolated state directory for codinghub-ovisd (also reads CODINGHUB_OVISD_STATE_DIR)
    #[arg(long)]
    state_dir: Option<PathBuf>,

    /// Optional read-only Ovis state directory for one-time initial seed (also reads CODINGHUB_OVIS_SEED_DIR)
    #[arg(long)]
    ovis_seed_dir: Option<PathBuf>,

    /// Explicit herdr-core Unix socket path (also reads HERDR_CORE_SOCKET)
    #[arg(long)]
    herdr_socket: Option<PathBuf>,

    /// Optional herdr UI config path (also reads HERDR_CONFIG_PATH)
    #[arg(long)]
    herdr_config_path: Option<PathBuf>,
}

fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("approval-hook") {
        let code = run_approval_hook_relay(&raw_args[2..]);
        std::process::exit(code);
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("codinghub_ovisd=info")),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let cli = Cli::parse();
    let opts = EmbeddedOvisdOptions {
        unix_socket: cli.unix_socket,
        state_dir: cli.state_dir,
        ovis_seed_dir: cli.ovis_seed_dir,
        herdr_socket: cli.herdr_socket,
        herdr_config_path: cli.herdr_config_path,
    };

    let (app, handle) = init_embedded_ovisd(opts).await?;
    let unix_socket = handle.config().unix_socket.clone();
    let (listener, _socket_guard) = bind_unix_socket_safely(&unix_socket)?;
    let herdr_desc = match handle.herdr_socket() {
        Some(p) => format!("{} (exists={})", p.display(), p.exists()),
        None => "none".to_string(),
    };
    println!(
        "codinghub-ovisd listening on unix://{} (herdr-core: {}, D-085 standalone, zero proactive writes)",
        unix_socket.display(),
        herdr_desc
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    if !handle.stop().await {
        tracing::warn!("codinghub-ovisd shutdown timed out after 3s");
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
