use codinghub_core::herdr_adapter::{resolve_herdr_socket_path, HerdrAdapter};
use codinghub_core::rpc_server::{CoreRpcServer, CoreServerConfig, STREAM_HEARTBEAT_MS};
use codinghub_core::seat_state::SeatStateManager;
use codinghub_core::{
    claude_statusline, env_map_from_process, resolve_core_socket_path, resolve_repo_root,
};
use codinghub_engines::{assemble_mail_channel_inject, MailInjectOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn run_engines_mail_inject_cli(
    args: &[String],
    env: &HashMap<String, String>,
    repo_root: &Path,
) -> i32 {
    let mut engine: Option<String> = None;
    let mut launch_path: Option<String> = None;
    let mut seat: Option<String> = None;
    let mut project_root: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut pane_wrapped = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--seat" => {
                i += 1;
                if i < args.len() {
                    seat = Some(args[i].clone());
                }
            }
            "--project-root" => {
                i += 1;
                if i < args.len() {
                    project_root = Some(args[i].clone());
                }
            }
            "--cwd" => {
                i += 1;
                if i < args.len() {
                    cwd = Some(args[i].clone());
                }
            }
            "--no-pane-wrapped" => {
                pane_wrapped = false;
            }
            "--pane-wrapped" => {
                pane_wrapped = true;
            }
            other if !other.starts_with('-') => {
                if engine.is_none() {
                    engine = Some(other.to_string());
                } else if launch_path.is_none() {
                    launch_path = Some(other.to_string());
                }
            }
            other => {
                eprintln!("unknown option: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let (Some(eng), Some(lp)) = (engine, launch_path) else {
        eprintln!("usage: codinghub-core engines-mail-inject <engine> <launchPath> [--seat S] [--project-root P] [--cwd C]");
        return 1;
    };

    let user_home = env
        .get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let scripts_dir = repo_root.join("scripts");
    let engines_json_override = env
        .get("CODINGHUB_ENGINES_JSON")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env.get("AGENT_PANEL_ENGINES_JSON")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
        })
        .map(PathBuf::from);
    let opts = MailInjectOptions {
        seat_key: seat,
        project_root: project_root.map(PathBuf::from),
        cwd: cwd.map(PathBuf::from),
        pane_wrapped,
        engines_json_override,
        scripts_dir_override: scripts_dir
            .join("mail/channels/assets")
            .is_dir()
            .then_some(scripts_dir),
        data_dir: None,
        user_home,
    };

    match assemble_mail_channel_inject(&eng, &lp, &opts) {
        Ok(plan) => {
            use std::io::Write;
            let json = serde_json::to_string(&plan).unwrap_or_else(|_| "{}".to_string());
            if let Err(e) = writeln!(std::io::stdout(), "{json}") {
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    return 0;
                }
                eprintln!("engines-mail-inject stdout write failed: {e}");
                return 1;
            }
            0
        }
        Err(e) => {
            eprintln!("engines-mail-inject failed: {e}");
            1
        }
    }
}

fn run_rotate_worker_cli(args: &[String], env: &HashMap<String, String>) -> i32 {
    use codinghub_core::lifecycle_adapters::{CoreMailSender, CoreTerminalIo};
    use codinghub_lifecycle::rotate::lock::read_rotate_lock;
    use codinghub_lifecycle::rotate::prepare::{resolve_rotate_context, CmdOpts, CmdParams};
    use codinghub_lifecycle::rotate::worker::{
        cleanup_owned_lock_on_abort, finalize_worker_abort_after_signal,
        run_detached_rotate_worker_with_signal,
    };
    use codinghub_lifecycle::rotate::{
        rotate_lock_caller, RotateCaller, RotateDeps, WorkerSignalController,
    };

    let mut role: Option<String> = None;
    let mut project_root: Option<PathBuf> = None;
    let mut opts = CmdOpts {
        detached_worker: true,
        ..Default::default()
    };
    let mut claimed_watchdog_internal = false;
    let mut worker_nonce: Option<String> = None;
    let mut lock_fd: Option<i32> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project-root" => {
                i += 1;
                if i < args.len() {
                    project_root = Some(PathBuf::from(&args[i]));
                }
            }
            "--engine" => {
                i += 1;
                if i < args.len() {
                    opts.engine = Some(args[i].clone());
                }
            }
            "--model" => {
                i += 1;
                if i < args.len() {
                    opts.model = Some(args[i].clone());
                }
            }
            "--effort" => {
                i += 1;
                if i < args.len() {
                    opts.effort = Some(args[i].clone());
                }
            }
            "--profile" => {
                i += 1;
                if i < args.len() {
                    opts.profile = Some(args[i].clone());
                }
            }
            "--worker-nonce" | "--nonce" => {
                i += 1;
                if i < args.len() {
                    worker_nonce = Some(args[i].clone());
                }
            }
            "--lock-fd" => {
                i += 1;
                let parsed = args
                    .get(i)
                    .and_then(|v| v.trim().parse::<i32>().ok())
                    .filter(|fd| *fd > 2);
                match parsed {
                    Some(fd) => lock_fd = Some(fd),
                    None => {
                        eprintln!("rotate-worker: --lock-fd 缺少有效 fd 号");
                        return 2;
                    }
                }
            }
            other if other.starts_with("--lock-fd=") => {
                let parsed = other["--lock-fd=".len()..]
                    .trim()
                    .parse::<i32>()
                    .ok()
                    .filter(|fd| *fd > 2);
                match parsed {
                    Some(fd) => lock_fd = Some(fd),
                    None => {
                        eprintln!("rotate-worker: --lock-fd 缺少有效 fd 号");
                        return 2;
                    }
                }
            }
            "--hard-fallback" => opts.hard_fallback = true,
            "--watchdog-internal" => claimed_watchdog_internal = true,
            "--detached-worker" => opts.detached_worker = true,
            "--skip-wait" => opts.skip_wait = true,
            other if !other.starts_with('-') => {
                if role.is_none() {
                    role = Some(other.to_string());
                }
            }
            other => {
                eprintln!("rotate-worker: unknown option: {other}");
                return 2;
            }
        }
        i += 1;
    }

    let (Some(role), Some(root)) = (role, project_root) else {
        eprintln!("usage: codinghub-core rotate-worker <role> --project-root <dir> [options]");
        return 2;
    };

    // C1500: adopt the launcher's per-seat flock fd the moment the
    // worker starts. The fd arrives either as `--lock-fd <fd>` or via
    // `CODINGHUB_ROTATE_LOCK_FD`; normalize both into the process env
    // (read by `codinghub_lifecycle::rotate::lock::inherited_lock_fd_from_env`)
    // and immediately set `FD_CLOEXEC` back so no AI/`hc` descendant
    // can inherit the lock. The lifecycle worker entry then adopts
    // the same open file description (zero-gap lock transfer).
    let mut env_owned = env.clone();
    let inherited_fd = lock_fd.or_else(|| {
        env.get(codinghub_lifecycle::rotate::lock::ROTATE_LOCK_FD_ENV)
            .and_then(|v| v.trim().parse::<i32>().ok())
            .filter(|fd| *fd > 2)
    });
    #[cfg(unix)]
    if let Some(fd) = inherited_fd {
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
        // SAFETY: still single-threaded at worker startup — no other
        // thread reads the environment concurrently yet.
        unsafe {
            std::env::set_var(
                codinghub_lifecycle::rotate::lock::ROTATE_LOCK_FD_ENV,
                fd.to_string(),
            );
        }
        env_owned.insert(
            codinghub_lifecycle::rotate::lock::ROTATE_LOCK_FD_ENV.to_string(),
            fd.to_string(),
        );
    }

    // C1476 #3: Verify worker authorization against the lock file written by
    // the core before launching — never trust a bare CLI claim of
    // `--watchdog-internal` or `human`.
    let Some(lock) = read_rotate_lock(&root, &role) else {
        eprintln!("rotate-worker: refused — missing rotate lock for role {role}");
        return 4;
    };
    let lock_nonce = lock
        .get("workerNonce")
        .or_else(|| lock.get("nonce"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (lock_nonce, worker_nonce.as_deref().map(str::trim).filter(|s| !s.is_empty())) {
        (Some(expected), Some(got)) if expected == got => {}
        (Some(_), _) => {
            eprintln!("rotate-worker: refused — worker nonce mismatch or missing");
            return 4;
        }
        (None, Some(_)) => {
            eprintln!("rotate-worker: refused — unexpected worker nonce (lock has none)");
            return 4;
        }
        (None, None) => {
            eprintln!("rotate-worker: refused — missing worker nonce in lock and CLI");
            return 4;
        }
    }
    // C1491 / C1484 §3: Single authoritative lock-caller parser from codinghub-lifecycle.
    let lock_caller = rotate_lock_caller(&lock);
    let lock_is_watchdog = lock_caller
        .as_ref()
        .is_some_and(|c| c.role == "watchdog" || c.position.as_deref() == Some("watchdog"));
    if claimed_watchdog_internal && !lock_is_watchdog {
        eprintln!("rotate-worker: refused — --watchdog-internal not authorized by lock");
        return 4;
    }

    let (roster, member) = match resolve_rotate_context(&root, &role) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("rotate-worker: {}", e.message);
            return e.code.max(1);
        }
    };

    let terminal_io = Arc::new(CoreTerminalIo::new(env_owned.clone()));
    let mail_sender = Arc::new(CoreMailSender::new(None));
    let mut deps = RotateDeps::new(terminal_io.clone(), mail_sender);
    let screen_transport: Arc<dyn codinghub_mail::steps::screen::ScreenTransport> = Arc::new(codinghub_core::lifecycle_adapters::CoreScreenTransport::new(terminal_io.clone(), None));
    deps.screen_transport = Some(screen_transport.clone());
    deps.stash_old_draft_fn = Some(codinghub_lifecycle::rotate::blue_green::default_stash_old_draft_with_transport(screen_transport));
    deps.env = env_owned;
    deps.roster = Some(roster.clone());

    let term = member
        .hc_term
        .clone()
        .filter(|s| !s.is_empty() && s != "—")
        .unwrap_or_default();

    // C1491 / C1484 §1: Cooperative worker signal handling via `WorkerSignalController`
    // + `finalize_worker_abort_after_signal` (5s fallback deadline, always exits).
    let controller = Arc::new(WorkerSignalController::new());
    // Install the shared controller into the deps snapshot BEFORE the
    // signal thread clones it, so the signal-side fallback sees the
    // same keep-enabled state as the surgery thread.
    deps.worker_signal = Some(Arc::clone(&controller));
    #[cfg(unix)]
    {
        let sig_ctrl = Arc::clone(&controller);
        let sig_deps = deps.clone();
        let sig_root = root.clone();
        let sig_role = role.clone();
        let sig_term = term.clone();
        std::thread::spawn(move || unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::sigaddset(&mut set, libc::SIGINT);
            let mut sig: libc::c_int = 0;
            if libc::sigwait(&set, &mut sig) == 0 {
                let reason = format!("worker_signal_{sig}");
                let outcome = finalize_worker_abort_after_signal(
                    &sig_ctrl, &sig_root, &sig_role, &sig_term, &sig_deps, &reason,
                );
                if outcome.must_exit() {
                    std::process::exit(128 + sig);
                }
            }
        });
    }

    let caller = lock_caller.unwrap_or_else(RotateCaller::human);
    let params = CmdParams {
        root: root.clone(),
        roster,
        member,
        caller,
        opts,
        worker_nonce,
    };
    let on_log: codinghub_lifecycle::rotate::LogFn = Arc::new(|event, detail| {
        eprintln!("[rotate-worker] {event}: {detail}");
    });
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_detached_rotate_worker_with_signal(&params, &deps, &on_log, Arc::clone(&controller))
    }));
    match result {
        Ok(Ok(outcome)) => {
            if let Some(out) = outcome.stdout.as_deref().filter(|s| !s.is_empty()) {
                println!("{out}");
            }
            outcome.exit_code
        }
        Ok(Err(e)) => {
            eprintln!("rotate-worker failed: {}", e.message);
            e.code.max(1)
        }
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            let reason = format!("worker_panic: {msg}");
            let _ = cleanup_owned_lock_on_abort(&root, &role, &term, &deps, &reason);
            eprintln!("rotate-worker panicked: {msg}");
            101
        }
    }
}

fn run_subcli_pane_cli(args: &[String], env: &HashMap<String, String>) -> i32 {
    use codinghub_core::lifecycle_adapters::CoreSubcliMailNotifier;
    use codinghub_subcli::jobs::is_valid_job_id;
    use std::collections::BTreeMap;

    let mut job_id: Option<String> = None;
    let mut project_root: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--project-root" {
            let Some(val) = args.get(i + 1) else {
                eprintln!("用法：codinghub-core subcli-pane <job> --project-root <dir>");
                return 2;
            };
            project_root = Some(PathBuf::from(val));
            i += 2;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--project-root=") {
            if val.is_empty() {
                eprintln!("用法：codinghub-core subcli-pane <job> --project-root <dir>");
                return 2;
            }
            project_root = Some(PathBuf::from(val));
            i += 1;
            continue;
        }
        if arg.starts_with('-') || job_id.is_some() {
            eprintln!("用法：codinghub-core subcli-pane <job> --project-root <dir>");
            return 2;
        }
        job_id = Some(arg.clone());
        i += 1;
    }
    let (Some(job_id), Some(root)) = (job_id, project_root) else {
        eprintln!("用法：codinghub-core subcli-pane <job> --project-root <dir>");
        return 2;
    };
    if !is_valid_job_id(&job_id) || root.as_os_str().is_empty() {
        eprintln!("用法：codinghub-core subcli-pane <job> --project-root <dir>");
        return 2;
    }
    let env_btree: BTreeMap<String, String> =
        env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    // C1483 §1.2: Inject the real CoreSubcliMailNotifier so jobs finishing with no
    // active waiter deliver exactly one completion card mail straight into the
    // parent's mailbox (and kick it).
    let notifier: Arc<dyn codinghub_subcli::runner::MailNotifier> =
        Arc::new(CoreSubcliMailNotifier::standalone());
    match codinghub_subcli::runner::run_pane_with_env_and_notifier(
        &root,
        &job_id,
        &env_btree,
        Some(notifier),
    ) {
        Ok(_) => 0,
        Err(err) => {
            eprintln!("[{}] {}", err.code, err.message);
            err.exit_code.clamp(1, 255)
        }
    }
}

fn main() {
    if let Err(err) = codinghub_rpc_types::runtime_dir::init_runtime_dir_env() { eprintln!("{err}"); std::process::exit(1); }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = env_map_from_process();
    let repo_root = resolve_repo_root(&env);

    // C1478 §1.1: Handle ALL standalone subcommands BEFORE creating a tokio runtime
    // so zero worker threads exist when `rotate-worker` masks SIGTERM/SIGINT.
    if let Some(first) = args.first().map(|s| s.as_str()) {
        match first {
            "claude-statusline" => {
                let code = claude_statusline::run_cli(&args[1..], &env, &repo_root);
                std::process::exit(code);
            }
            "engines-mail-inject" => {
                let code = run_engines_mail_inject_cli(&args[1..], &env, &repo_root);
                std::process::exit(code);
            }
            "subcli-pane" => {
                let code = run_subcli_pane_cli(&args[1..], &env);
                std::process::exit(code);
            }
            "rotate-worker" => {
                #[cfg(unix)]
                unsafe {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut set);
                    libc::sigaddset(&mut set, libc::SIGTERM);
                    libc::sigaddset(&mut set, libc::SIGINT);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
                }
                let code = run_rotate_worker_cli(&args[1..], &env);
                std::process::exit(code);
            }
            "--version" | "-V" => {
                println!("codinghub-core {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other => {
                // C1476 #1: Never fall through to starting a second core daemon
                // on an unrecognized subcommand or argument.
                eprintln!("unknown subcommand: {other}");
                std::process::exit(2);
            }
        }
    }

    let rt = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("failed to create tokio runtime: {e}");
            std::process::exit(1);
        }
    };
    rt.block_on(run_daemon(env, repo_root));
}

async fn run_daemon(env: HashMap<String, String>, repo_root: PathBuf) {

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let socket_path = match resolve_core_socket_path(&env) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(err.exit_code);
        }
    };

    let herdr_sock = resolve_herdr_socket_path(&env);
    let herdr = HerdrAdapter::new(herdr_sock);
    herdr.spawn_background();

    let seat_state = SeatStateManager::new(Arc::clone(&herdr));
    seat_state.spawn_background();

    let server = match CoreRpcServer::bind(CoreServerConfig {
        socket_path: socket_path.clone(),
        repo_root,
        env,
        herdr: Arc::clone(&herdr),
        seat_state: Arc::clone(&seat_state),
        stream_heartbeat_ms: STREAM_HEARTBEAT_MS,
    })
    .await
    {
        Ok(s) => s,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(err.exit_code);
        }
    };

    let shutdown = server.shutdown_handle();
    let herdr_for_sig = Arc::clone(&herdr);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).ok();
            let mut sigint = signal(SignalKind::interrupt()).ok();
            tokio::select! {
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
                _ = async {
                    if let Some(ref mut s) = sigint {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        herdr_for_sig.stop();
        let _ = shutdown.send(true);
    });

    let loop_handles = server.spawn_background_loops();
    tracing::info!(socket = %socket_path.display(), "codinghub-core listening");
    let serve_res = server.serve().await;
    let _ = tokio::time::timeout(
        std::time::Duration::from_millis(codinghub_core::courier_loop::SHUTDOWN_DRAIN_MS),
        async {
            for handle in loop_handles {
                let _ = handle.await;
            }
        },
    )
    .await;
    if let Err(err) = serve_res {
        eprintln!("{err}");
        std::process::exit(err.exit_code);
    }
}

#[cfg(test)]
mod stage206_wiring_tests {
    use super::*;
    #[test]
    fn stage206_r2_production_wiring_sets_stash_and_caller_term() {
        let env = HashMap::new();
        let kick = Arc::new(tokio::sync::Notify::new());
        let subcli = codinghub_core::lifecycle_adapters::build_subcli_service(PathBuf::from("/tmp"), &env, Arc::clone(&kick));
        let svc = codinghub_core::lifecycle_adapters::build_lifecycle_service(
            PathBuf::from("/tmp"), env.clone(), codinghub_core::CoreLoopFlags::from_env(&env),
            Arc::new(std::sync::RwLock::new(HashMap::new())), kick, subcli,
        );
        let caller = codinghub_rpc_types::caller::VerifiedCaller {
            seat: Some("developer-1".into()), position: None, is_host_human: false,
            is_subcli: false, subcli_job: None, subcli_name: None,
            hc_term: Some("t-staging-99".into()), cwd: PathBuf::from("/tmp"),
            project_root: None, is_external: false, source: "roster_term".into(), pid: None, lang: None,
        };
        let deps = svc.rotate_deps_for_caller(std::path::Path::new("/tmp"), Some(&caller));
        assert!(deps.stash_old_draft_fn.is_some());
        assert_eq!(deps.caller_hc_term.as_deref(), Some("t-staging-99"));
    }
    #[test]
    fn stage206_r2_8_start_terminal_honors_hc_term_and_collision_fails() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("hc.log");
        let hc = dir.path().join("fake-hc.sh");
        std::fs::write(&hc, format!("#!/bin/sh\necho \"$*\" >> '{}'\nif echo \"$*\" | grep -q 'collide'; then echo 'name_taken' >&2; exit 1; fi\necho '{{\"address\":\"t99\",\"name\":\"ok\",\"state\":\"live\"}}'\n", log.display())).unwrap();
        #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(0o755)).unwrap(); }
        let mut env = HashMap::new();
        env.insert("HC_BIN".into(), hc.to_string_lossy().into_owned());
        let io = codinghub_core::lifecycle_adapters::CoreTerminalIo::new(env);
        use codinghub_lifecycle::traits::{TerminalIo, TerminalStartRequest};
        let r1 = io.start_terminal(&TerminalStartRequest { role: "coder".into(), hc_term: Some("coder-r123456".into()), ..Default::default() }).unwrap();
        assert_eq!(r1.exit_code, 0);
        let r2 = io.start_terminal(&TerminalStartRequest { role: "coder".into(), hc_term: None, ..Default::default() }).unwrap();
        assert_eq!(r2.exit_code, 0);
        let r3 = io.start_terminal(&TerminalStartRequest { role: "coder".into(), hc_term: Some("collide".into()), ..Default::default() }).unwrap();
        assert_ne!(r3.exit_code, 0);
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert!(lines[0].contains("--name coder-r123456"), "got {}", lines[0]);
        assert!(lines[1].contains("--name coder "), "got {}", lines[1]);
    }
}
