mod account_dirs;
mod agent_config;
mod agy_usage;
mod api;
mod backup;
mod config;
mod crypto;
mod db;
mod engines;
mod github_auth;
mod herdr;
mod keyring_store;
mod liveness;
mod models;
mod net_access;
mod oauth;
mod providers;
mod quota;
mod sessions;
mod subcli_pool;
mod vendor_query;

use anyhow::Context as _;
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
    /// Host address to bind (also reads AGENT_PANEL_HOST, default 127.0.0.1)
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

    /// Skip startup reconciliation and background refresh tasks (e.g. for isolated/test loopback instances)
    #[arg(long, default_value_t = false)]
    no_startup_tasks: bool,
}

/// S4a（C286-reply #1）：是否执行启动对账与后台任务。默认 `true`，仅当
/// `--no-startup-tasks` 旗标或 `AGENT_PANEL_NO_STARTUP_TASKS` 环境变量
/// （`1` / `true` / `yes`，忽略大小写与首尾空白）启用时返回 `false`。
/// 纯函数便于离线单测；默认路径（未传开关、环境变量未设置）行为 100% 不变。
fn should_run_startup_tasks(cli_no_startup_tasks: bool, env_val: Option<&str>) -> bool {
    if cli_no_startup_tasks {
        return false;
    }
    !env_val.map(str::trim).is_some_and(|value| {
        value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
    })
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let bare = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let lower = bare.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    // 127.x.y.z loopback shorthand pieces that IpAddr parsing rejects.
    let parts: Vec<&str> = lower.split('.').collect();
    parts.len() == 4
        && parts[0] == "127"
        && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

fn validate_tcp_bind_security(host: &str, has_token: bool) -> anyhow::Result<()> {
    if has_token || is_loopback_host(host) {
        return Ok(());
    }
    anyhow::bail!(
        "refusing to bind non-loopback TCP host {host:?} without an access token; \
         pass --token or set AGENT_PANEL_TOKEN, or bind 127.0.0.1 / use --unix-socket"
    )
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
    // S4a（C286-reply #1）：隔离/测试回环实例可跳过全部启动对账与后台任务，
    // 默认（未传开关、环境变量未设置）行为保持 100% 不变。
    let startup_tasks_env = std::env::var("AGENT_PANEL_NO_STARTUP_TASKS").ok();
    let run_startup_tasks =
        should_run_startup_tasks(cli.no_startup_tasks, startup_tasks_env.as_deref());
    if !run_startup_tasks {
        println!("startup tasks: disabled (--no-startup-tasks)");
    }
    let unix_socket = cli.unix_socket.or_else(|| {
        std::env::var("AGENT_PANEL_UNIX_SOCKET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    });
    let host = cli
        .host
        .or_else(|| {
            std::env::var("AGENT_PANEL_HOST")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "127.0.0.1".to_string());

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
    if unix_socket.is_none() {
        validate_tcp_bind_security(&config.host, config.token.is_some())?;
    }

    let crypto = CryptoService::load_or_create(&config.data_dir)?;
    let db = Db::open(&config.db_path())?;
    // I-043: at startup, retire `is_active_default` flags whose agent CLI has
    // vanished from this host (flag-only; rows are never deleted). Compiled out
    // under `cfg(test)` so offline integration tests never depend on the
    // host's CLI installation state.
    #[cfg(not(test))]
    {
        if run_startup_tasks {
            api::system::reconcile_uninstalled_active_defaults_from_path(&db);
        }
    }
    // 074 S1 (T256)：进程启动即刻同步全量探测一次 CLI 安装态（同时预热
    // 永久内存缓存，首个网页请求 0ms 秒开），并执行双对账：① 归零已卸载
    // 平台默认旗标；② 幂等自动补齐五家零拷贝平台内置宿主默认坑位卡并本
    // 地初检。覆盖服务重启与宿主机重启；cfg(test) 编译排除，离线集成测试
    // 绝不依赖宿主机 CLI 安装态或真实凭据。S4a：`--no-startup-tasks` 下整
    // 段跳过。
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
    let herdr = HerdrClient::new(config.user_home.clone());
    let oauth = OAuthManager::new(db.clone(), crypto.clone());

    let state = AppState {
        config: config.clone(),
        db,
        crypto,
        herdr,
        oauth,
    };

    // D1（T307）：旧版隐藏 tmux 额度监控已整体移除；面板启动后仅后台执行
    // 一次旧监控 pane / 旧名单清理（5 s 超时，失败只记日志，绝不做
    // server/session 级终止）。S4a：`--no-startup-tasks` 下跳过。
    //
    // I-135：非阻塞后台刷新 `agy models`（10s 硬超时），保留本地磁盘缓存并重建 rotate-capabilities 快照。
    #[cfg(not(test))]
    {
        if run_startup_tasks {
            agy_usage::spawn_legacy_quota_monitor_cleanup(state.clone());
            api::profiles::spawn_agy_models_startup_refresh(state.clone());
        }
    }

    let app = build_router(state);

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
            std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!(
                        "failed to set permissions 0600 on unix socket {}",
                        sock_path.display()
                    )
                })?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cli_defaults_to_running_startup_tasks() {
        let cli = Cli::try_parse_from(["agent-panel"]).unwrap();
        assert!(!cli.no_startup_tasks);
        assert!(should_run_startup_tasks(cli.no_startup_tasks, None));
        assert!(should_run_startup_tasks(false, None));
    }

    #[test]
    fn cli_flag_disables_startup_tasks() {
        let cli = Cli::try_parse_from(["agent-panel", "--no-startup-tasks"]).unwrap();
        assert!(cli.no_startup_tasks);
        assert!(!should_run_startup_tasks(cli.no_startup_tasks, None));
        // 旗标优先：即便环境变量为假值也保持禁用。
        assert!(!should_run_startup_tasks(true, Some("0")));
    }

    #[test]
    fn env_var_disables_startup_tasks_and_falsy_values_keep_them() {
        for raw in ["1", "true", "TRUE", "yes", "YES"] {
            assert!(
                !should_run_startup_tasks(false, Some(raw)),
                "env={raw} must disable startup tasks"
            );
        }
        for raw in ["0", ""] {
            assert!(
                should_run_startup_tasks(false, Some(raw)),
                "env={raw} must keep startup tasks enabled"
            );
        }
    }

    #[test]
    fn validate_tcp_bind_security_loopback_without_token_passes() {
        for host in ["127.0.0.1", "::1", "localhost", "[::1]", "LOCALHOST"] {
            assert!(
                validate_tcp_bind_security(host, false).is_ok(),
                "loopback {host} must pass without token"
            );
        }
    }

    #[test]
    fn validate_tcp_bind_security_non_loopback_without_token_fails() {
        for host in ["0.0.0.0", "::", "192.168.1.10", "example.com"] {
            let err = validate_tcp_bind_security(host, false)
                .expect_err("non-loopback without token must be rejected");
            let msg = err.to_string();
            assert!(msg.contains("--token"), "{host}: {msg}");
            assert!(msg.contains("AGENT_PANEL_TOKEN"), "{host}: {msg}");
        }
    }

    #[test]
    fn validate_tcp_bind_security_non_loopback_with_token_passes() {
        for host in ["0.0.0.0", "::", "192.168.1.10"] {
            assert!(
                validate_tcp_bind_security(host, true).is_ok(),
                "non-loopback {host} with token must pass"
            );
        }
    }
}
