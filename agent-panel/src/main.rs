use agent_panel::api::build_router;
use agent_panel::config::AppConfig;
use agent_panel::net_access::build_access_urls;
use agent_panel::{init_panel_state, spawn_startup_tasks};
use anyhow::Context as _;
use clap::Parser;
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

    let state = init_panel_state(config.clone(), run_startup_tasks)?;

    // D1（T307）：旧版隐藏 tmux 额度监控已整体移除；面板启动后仅后台执行
    // 一次旧监控 pane / 旧名单清理（5 s 超时，失败只记日志，绝不做
    // server/session 级终止）。S4a：`--no-startup-tasks` 下跳过。
    //
    // I-135：非阻塞后台刷新 `agy models`（10s 硬超时），保留本地磁盘缓存并重建 rotate-capabilities 快照。
    #[cfg(not(test))]
    {
        if run_startup_tasks {
            spawn_startup_tasks(&state);
        }
    }

    let app = build_router(state);

    if let Some(sock_path) = unix_socket {
        #[cfg(unix)]
        {
            assert_isolated_unix_socket_if_test(&sock_path)?;
            let (unix_listener, _socket_guard) = bind_unix_socket_safely(&sock_path)?;
            println!(
                "agent-panel listening on unix://{} (hub-managed, no TCP port)",
                sock_path.display()
            );
            println!("data directory: {}", config.data_dir.display());
            axum::serve(unix_listener, app).await?;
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

#[cfg(unix)]
#[derive(Debug)]
struct UnixSocketGuard {
    path: std::path::PathBuf,
    owned_id: Option<(u64, u64)>,
}

#[cfg(unix)]
impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        let Some((expected_dev, expected_ino)) = self.owned_id else {
            return;
        };
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if meta.dev() == expected_dev && meta.ino() == expected_ino {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(unix)]
fn is_temp_path(p: &std::path::Path) -> bool {
    let raw = p.to_string_lossy();
    raw.starts_with("/tmp/") || raw.starts_with("/var/tmp/")
}

#[cfg(unix)]
fn parse_passwd_home_for_uid(passwd_content: &str, uid: u32) -> Option<std::path::PathBuf> {
    let uid_str = uid.to_string();
    for line in passwd_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let _user = fields.next()?;
        let _pw = fields.next()?;
        let entry_uid = fields.next()?;
        let _gid = fields.next()?;
        let _gecos = fields.next()?;
        let home = fields.next()?;
        if entry_uid == uid_str && !home.is_empty() {
            return Some(std::path::PathBuf::from(home));
        }
    }
    None
}

#[cfg(unix)]
fn current_uid() -> u32 {
    extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: POSIX getuid() has no preconditions and never fails.
    unsafe { getuid() }
}

/// Look up the real system account home directory by current UID (independent of $HOME).
#[cfg(unix)]
fn system_account_home_dir() -> Option<std::path::PathBuf> {
    let uid = current_uid();
    let content = std::fs::read_to_string("/etc/passwd").ok()?;
    parse_passwd_home_for_uid(&content, uid)
}

#[cfg(unix)]
fn assert_isolated_unix_socket_with_env(
    sock_path: &std::path::Path,
    test_mode: bool,
    env_home: Option<&str>,
    sys_home: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let raw = sock_path.to_string_lossy();
    let is_run_user_codinghub = raw.starts_with("/run/user/") && raw.contains("/codinghub-");
    if test_mode && !is_temp_path(sock_path) {
        anyhow::bail!(
            "[CODINGHUB_TEST_GUARD] CODINGHUB_TEST=1 refuses non-temp unix socket: {}",
            sock_path.display()
        );
    }
    if is_run_user_codinghub {
        if let (Some(eh), Some(sh)) = (env_home, sys_home) {
            let trimmed = eh.trim();
            if !trimmed.is_empty() && std::path::Path::new(trimmed) != sh {
                anyhow::bail!(
                    "[CODINGHUB_TEST_GUARD] isolated HOME ({}) != system home ({}) refuses host unix socket: {}",
                    trimmed,
                    sh.display(),
                    sock_path.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn assert_isolated_unix_socket_if_test(sock_path: &std::path::Path) -> anyhow::Result<()> {
    let test_mode = std::env::var("CODINGHUB_TEST").ok().as_deref() == Some("1");
    let env_home = std::env::var("HOME").ok();
    let sys_home = system_account_home_dir();
    assert_isolated_unix_socket_with_env(
        sock_path,
        test_mode,
        env_home.as_deref(),
        sys_home.as_deref(),
    )
}

/// Safely bind a Unix domain socket:
/// 1. If a socket file already exists, try connecting first. If a live process responds,
///    refuse to unlink or hijack it and return an explicit error.
/// 2. Only unlink when connect fails with ConnectionRefused / NotFound (stale socket).
/// 3. Record (dev, ino) after bind; the returned UnixSocketGuard unlinks on drop ONLY if
///    the path still points to the same (dev, ino).
#[cfg(unix)]
fn bind_unix_socket_safely(
    sock_path: &std::path::Path,
) -> anyhow::Result<(tokio::net::UnixListener, UnixSocketGuard)> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    if let Some(parent) = sock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if sock_path.exists() || std::fs::symlink_metadata(sock_path).is_ok() {
        match std::os::unix::net::UnixStream::connect(sock_path) {
            Ok(_) => {
                anyhow::bail!(
                    "unix socket {} is already active (live process responded); refusing to unlink or hijack",
                    sock_path.display()
                );
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                let _ = std::fs::remove_file(sock_path);
            }
            Err(err) => {
                anyhow::bail!(
                    "cannot verify existing unix socket {} ({}); refusing to unlink",
                    sock_path.display(),
                    err
                );
            }
        }
    }
    let unix_listener = tokio::net::UnixListener::bind(sock_path)?;
    std::fs::set_permissions(sock_path, std::fs::Permissions::from_mode(0o600)).with_context(
        || {
            format!(
                "failed to set permissions 0600 on unix socket {}",
                sock_path.display()
            )
        },
    )?;
    let owned_id = std::fs::symlink_metadata(sock_path)
        .ok()
        .map(|m| (m.dev(), m.ino()));
    Ok((
        unix_listener,
        UnixSocketGuard {
            path: sock_path.to_path_buf(),
            owned_id,
        },
    ))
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

    #[cfg(unix)]
    #[tokio::test]
    async fn bind_unix_socket_safely_refuses_live_and_checks_inode_on_drop() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let sock = dir.path().join("panel.sock");

        // 1. First instance binds cleanly
        let (listener1, guard1) = bind_unix_socket_safely(&sock).expect("first bind");
        let ino1 = std::fs::symlink_metadata(&sock).expect("meta1").ino();

        // 2. Second instance trying to bind same live socket must fail without unlinking
        let err = bind_unix_socket_safely(&sock)
            .expect_err("must refuse live socket");
        assert!(err.to_string().contains("already active"), "err={err}");
        let ino_after = std::fs::symlink_metadata(&sock).expect("still exists").ino();
        assert_eq!(ino1, ino_after, "live socket inode must stay intact");

        // 3. If someone replaces the path with a new file (different inode), dropping guard1 must NOT delete it
        drop(listener1);
        std::fs::remove_file(&sock).expect("simulate external unlink");
        std::fs::write(&sock, b"replacement").expect("write replacement");
        let ino_repl = std::fs::symlink_metadata(&sock).expect("meta repl").ino();
        assert_ne!(ino1, ino_repl);
        drop(guard1);
        assert!(sock.exists(), "guard must not delete a different inode");
        assert_eq!(
            std::fs::symlink_metadata(&sock).expect("meta repl2").ino(),
            ino_repl
        );

        // 4. Stale socket (closed listener) can be replaced cleanly, and normal drop removes it
        std::fs::remove_file(&sock).expect("cleanup");
        {
            let _stale = std::os::unix::net::UnixListener::bind(&sock).expect("stale bind");
        }
        assert!(sock.exists());
        let (_listener2, guard2) = bind_unix_socket_safely(&sock).expect("bind over stale");
        assert!(sock.exists());
        drop(guard2);
        assert!(!sock.exists(), "normal drop must remove own socket");
    }

    #[cfg(unix)]
    #[test]
    fn isolated_home_differs_from_uid_passwd_home_refuses_host_socket() {
        let sys_home = system_account_home_dir().expect("uid must exist in /etc/passwd");
        let host_sock = std::path::PathBuf::from(format!(
            "/run/user/{}/codinghub-agent-panel.sock",
            current_uid()
        ));
        // Overridden HOME (e.g. /tmp/fake-home) differs from uid system home -> MUST refuse
        let err = assert_isolated_unix_socket_with_env(
            &host_sock,
            false,
            Some("/tmp/isolated-test-home"),
            Some(&sys_home),
        )
        .expect_err("isolated HOME must refuse host /run/user socket");
        assert!(err.to_string().contains("CODINGHUB_TEST_GUARD"), "err={err}");

        // Normal host HOME matches uid system home -> allowed
        assert!(assert_isolated_unix_socket_with_env(
            &host_sock,
            false,
            sys_home.to_str(),
            Some(&sys_home),
        )
        .is_ok());

        // Overridden HOME with temp socket -> allowed
        let temp_sock = std::path::Path::new("/tmp/isolated-rt/codinghub-agent-panel.sock");
        assert!(assert_isolated_unix_socket_with_env(
            temp_sock,
            false,
            Some("/tmp/isolated-test-home"),
            Some(&sys_home),
        )
        .is_ok());
    }
}
