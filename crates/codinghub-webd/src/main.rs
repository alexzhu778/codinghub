use codinghub_webd::auth::{AuthConfig, AuthEngine};
use codinghub_webd::core_forwards::CoreForwards;
use codinghub_webd::core_rpc::resolve_core_socket;
use codinghub_webd::embedded::{
    EmbedMode, EmbeddedServices, EmbeddedStartOptions, dispatch_approval_hook_args,
};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::pane_keys::PaneKeysHandler;
use codinghub_webd::panel_proxy::{PanelProxy, PanelProxyConfig};
use codinghub_webd::proxy::{
    AuthPanelMode, PortalAuthAdapter, RouteMode, S189190Bundle, WebdConfig, WsOvisBundle,
    WsOvisMode, serve_with_all,
};
use codinghub_webd::static_dist::{StaticMode, resolve_default_web_dist_dir};
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::info;

fn resolve_listen_addr(env: &HashMap<String, String>) -> Result<SocketAddr, String> {
    let host = env
        .get("INITIALIZER_HOST")
        .or_else(|| env.get("CODINGHUB_WEBD_HOST"))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let port: u16 = env
        .get("INITIALIZER_PORT")
        .or_else(|| env.get("PORTAL_PORT"))
        .or_else(|| env.get("CODINGHUB_WEBD_PORT"))
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(7320);
    let ip: IpAddr = match host {
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        Some(raw) if raw.eq_ignore_ascii_case("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(raw) => {
            let stripped = raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(raw);
            stripped
                .parse::<IpAddr>()
                .map_err(|_| format!("invalid listen host: {raw:?}"))?
        }
    };
    Ok(SocketAddr::new(ip, port))
}

fn resolve_deploy_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .and_then(|p| p.parent().map(PathBuf::from))
        .and_then(|p| {
            let mut cur = Some(p.as_path());
            while let Some(dir) = cur {
                if dir.join("web").join("dist").join("index.html").is_file()
                    || dir.join("initializer").join("templates").is_dir()
                {
                    return Some(dir.to_path_buf());
                }
                cur = dir.parent();
            }
            None
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

#[cfg(feature = "test-no-auth")]
fn parse_test_no_auth_arg(raw_args: &[String]) -> Result<Option<String>, String> {
    let mut dir: Option<String> = None;
    let mut i = 1;
    while i < raw_args.len() {
        let arg = &raw_args[i];
        if arg == "--test-no-auth" {
            if dir.is_some() {
                return Err("duplicate --test-no-auth".into());
            }
            i += 1;
            let Some(val) = raw_args.get(i) else {
                return Err("--test-no-auth requires <dir>".into());
            };
            if val.is_empty() || val.starts_with("--") {
                return Err("--test-no-auth requires <dir>".into());
            }
            dir = Some(val.clone());
        } else if let Some(val) = arg.strip_prefix("--test-no-auth=") {
            if dir.is_some() {
                return Err("duplicate --test-no-auth".into());
            }
            if val.is_empty() {
                return Err("--test-no-auth requires <dir>".into());
            }
            dir = Some(val.to_string());
        } else if arg.starts_with("--") {
            return Err(format!("unknown CLI flag: {arg}"));
        } else {
            return Err(format!("unexpected positional argument: {arg}"));
        }
        i += 1;
    }
    Ok(dir)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let raw_args: Vec<String> = std::env::args().collect();
    if let Some(code) = dispatch_approval_hook_args(&raw_args) {
        std::process::exit(code);
    }
    #[cfg(feature = "test-no-auth")]
    let test_no_auth_dir = match parse_test_no_auth_arg(&raw_args) {
        Ok(d) => d,
        Err(reason) => {
            eprintln!("error: {reason}");
            std::process::exit(2);
        }
    };
    #[cfg(not(feature = "test-no-auth"))]
    {
        if raw_args.iter().skip(1).any(|a| a.starts_with("--")) {
            eprintln!("error: unknown CLI flag");
            std::process::exit(2);
        }
    }
    // Validate gates + isolated dir and replace the env BEFORE creating the Tokio runtime
    // (no worker threads exist yet, so env mutation is single-threaded).
    #[cfg(feature = "test-no-auth")]
    if let Some(dir) = test_no_auth_dir.as_deref() {
        let inherited: HashMap<String, String> = std::env::vars().collect();
        let listen_addr = match resolve_listen_addr(&inherited) {
            Ok(a) => a,
            Err(reason) => {
                eprintln!("[test-no-auth] isolation check failed: {reason}");
                std::process::exit(2);
            }
        };
        codinghub_webd::test_no_auth::prepare_or_exit(dir, listen_addr);
    }
    #[cfg(feature = "test-no-auth")]
    let test_no_auth = test_no_auth_dir.is_some();
    #[cfg(not(feature = "test-no-auth"))]
    let test_no_auth = false;
    if !test_no_auth && let Err(err) = codinghub_rpc_types::runtime_dir::init_runtime_dir_env() { eprintln!("{err}"); std::process::exit(1); }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(test_no_auth))
}

async fn async_main(test_no_auth: bool) -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let env: HashMap<String, String> = std::env::vars().collect();
    let listen_addr = resolve_listen_addr(&env)?;
    #[cfg(not(feature = "test-no-auth"))]
    let _ = test_no_auth;
    let static_mode =
        StaticMode::from_env_str(env.get("CODINGHUB_WEBD_STATIC").map(String::as_str));
    let auth_panel_mode =
        AuthPanelMode::from_env_str(env.get("CODINGHUB_WEBD_AUTH_PANEL").map(String::as_str));
    let ws_ovis_mode =
        WsOvisMode::from_env_str(env.get("CODINGHUB_WEBD_WS_OVIS").map(String::as_str));
    let embed_mode =
        EmbedMode::from_env_str(env.get("CODINGHUB_WEBD_EMBED").map(String::as_str));
    let workspaces_mode =
        RouteMode::from_env_str(env.get("CODINGHUB_WEBD_WORKSPACES").map(String::as_str));
    let core_thin_mode =
        RouteMode::from_env_str(env.get("CODINGHUB_WEBD_CORE_THIN").map(String::as_str));
    let deploy_root = resolve_deploy_root();
    let web_dist_root = resolve_default_web_dist_dir(&env, &deploy_root);
    let core_sock = resolve_core_socket(&env);
    let panel_cfg = PanelProxyConfig::from_env(&env, core_sock.clone());
    let ovis_cfg = OvisProxyConfig::from_env(&env, core_sock.clone());
    #[cfg_attr(not(feature = "test-no-auth"), allow(unused_mut))]
    let mut auth_cfg = AuthConfig::from_env(
        &env,
        listen_addr.port(),
        panel_cfg.panel_origin.clone(),
        web_dist_root.is_some(),
    );
    #[cfg(feature = "test-no-auth")]
    {
        auth_cfg.test_no_auth = test_no_auth;
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut embedded: Option<Arc<EmbeddedServices>> = None;
    let ws_ovis = if ws_ovis_mode == WsOvisMode::Rust {
        let gate = WsGate::new(WsGateConfig::new(core_sock.clone()));
        gate.spawn_core_subscriber(shutdown_rx.clone());
        let ovis_proxy = Arc::new(OvisProxy::new(ovis_cfg, Arc::clone(&gate)));
        if embed_mode == EmbedMode::On {
            let emb = EmbeddedServices::start(
                EmbeddedStartOptions::from_env(&env, core_sock.clone()),
                Arc::clone(&gate),
                Some(Arc::clone(&ovis_proxy)),
                shutdown_rx.clone(),
            )
            .await?;
            embedded = Some(emb);
        }
        Arc::new(WsOvisBundle {
            mode: WsOvisMode::Rust,
            ws_gate: Some(Arc::clone(&gate)),
            ovis_proxy: Some(ovis_proxy),
            pane_keys: Some(Arc::new(PaneKeysHandler::new(core_sock.clone(), gate))),
            embedded: embedded.clone(),
            ..Default::default()
        })
    } else {
        Arc::new(WsOvisBundle {
            mode: WsOvisMode::Node,
            ..Default::default()
        })
    };

    let auth_engine = Arc::new(AuthEngine::new(auth_cfg));
    let portal_router = (workspaces_mode == RouteMode::Rust).then(|| {
        let mut p_env: std::collections::BTreeMap<String, String> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        if !p_env.contains_key("CODINGHUB_DEPLOY_ROOT") {
            p_env.insert("CODINGHUB_DEPLOY_ROOT".into(), deploy_root.to_string_lossy().into_owned());
        }
        let p_state = Arc::new(codinghub_portal::PortalState {
            auth: Arc::new(PortalAuthAdapter(Arc::clone(&auth_engine))),
            rpc: Arc::new(codinghub_portal::UdsCoreRpcClient {
                socket_override: Some(core_sock.clone()),
            }),
            env: p_env,
        });
        codinghub_portal::router(p_state)
    });
    let core_forwards = (core_thin_mode == RouteMode::Rust).then(|| {
        Arc::new(CoreForwards::new(
            core_sock.clone(),
            Arc::clone(&auth_engine),
            listen_addr.port(),
            auth_engine.cfg.max_body_bytes,
        ))
    });
    let s189_190 = Arc::new(S189190Bundle {
        workspaces_mode,
        core_thin_mode,
        portal_router,
        core_forwards,
    });

    let cfg = Arc::new(WebdConfig {
        upstream_sock: PathBuf::new(),
        web_dist_root,
        static_mode,
        auth_panel_mode,
        auth: Some(auth_engine),
        panel: Some(Arc::new(PanelProxy::new(panel_cfg))),
        shutdown_grace: if embedded.is_some() { Duration::from_millis(1500) } else { Duration::from_secs(3) },
        test_peer_ip_override: None,
    });

    let listener = TcpListener::bind(listen_addr).await?;
    codinghub_webd::plugin_registry::sync_ovis_service_on_startup(
        codinghub_webd::plugin_registry::get_plugins_dir(),
        env.clone(),
    );
    info!(
        listen = %listen_addr,
        static_mode = ?cfg.static_mode,
        ws_ovis_mode = ?ws_ovis.mode,
        embed_mode = ?embed_mode,
        workspaces_mode = ?s189_190.workspaces_mode,
        core_thin_mode = ?s189_190.core_thin_mode,
        web_dist = ?cfg.web_dist_root,
        "codinghub-webd listening"
    );

    tokio::spawn(async move {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
        info!("codinghub-webd received stop signal, draining (max 3s)");
        let _ = shutdown_tx.send(true);
    });

    serve_with_all(listener, cfg, ws_ovis, Some(s189_190), shutdown_rx).await?;
    if let Some(emb) = embedded {
        emb.shutdown(Duration::from_millis(1200)).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn listen_addr_host_resolution() {
        let m = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        assert_eq!(resolve_listen_addr(&HashMap::new()).unwrap(), SocketAddr::from(([0, 0, 0, 0], 7320)));
        assert_eq!(resolve_listen_addr(&m("INITIALIZER_HOST", "localhost")).unwrap(), SocketAddr::from(([127, 0, 0, 1], 7320)));
        assert_eq!(resolve_listen_addr(&m("INITIALIZER_HOST", "::1")).unwrap(), "[::1]:7320".parse().unwrap());
        assert_eq!(resolve_listen_addr(&m("INITIALIZER_HOST", "[::]")).unwrap(), "[::]:7320".parse().unwrap());
        assert!(resolve_listen_addr(&m("INITIALIZER_HOST", "bad-host")).is_err());
    }
}
