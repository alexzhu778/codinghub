//! S1 boot watchdog: active `herdr-core` bootstrap, cold-start detection,
//! 60s timeout alerting, and herdr-ready -> startup hooks -> Pass 1 -> +60s Pass 2 -> 300s periodic schedule.
use crate::courier_loop::{
    registered_roots, spawn_project_loop, watchdog_tick_interval_ms, LifecycleLoopDeps,
    ProjectLoopConfig, MAX_CONCURRENT_DELIVERY_PROJECTS,
};
use crate::herdr_adapter::resolve_herdr_socket_path;
use crate::lifecycle_adapters::{CoreMailSender, CoreTerminalIo};
use crate::now_ms;
use codinghub_lifecycle::rotate::lock::{enqueue_mail_record, kick_mail_file, EnqueueMailReq};
use codinghub_lifecycle::traits::{MailSender, SeatStateSource, TerminalIo, TerminalSnapshot};
use codinghub_lifecycle::watchdog::{
    ledger_path_for, load_ledger, record_ledger_event, save_ledger, with_cold_boot_pass,
};
use codinghub_lifecycle::watchdog_daemon::stuck_reminder::{
    check_stuck_seats, resolve_stuck_remind_minutes, StuckReminderCtx, StuckReminderReport,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const DEFAULT_HERDR_BOOT_TIMEOUT_MS: u64 = 60_000;
const COLD_START_AGE_THRESHOLD_MS: u64 = 45_000;
const HERDR_MIN_STABLE_AGE_MS: u64 = 3_000;
const DEFAULT_STABLE_INTERVAL_MS: u64 = 1_500;
const DEFAULT_STABLE_MAX_MS: u64 = 15_000;
const DEFAULT_BOOT_PASS2_DELAY_MS: u64 = 60_000;
const DEFAULT_LATE_RECOVERY_POLL_MS: u64 = 5_000;
const BACKOFF_MS: &[u64] = &[1_000, 2_000, 3_000, 5_000];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootstrapOutcome {
    Ready { cold_start: bool },
    TimedOut(String),
    Shutdown,
}

fn env_u64(env: &HashMap<String, String>, key: &str, default: u64) -> u64 {
    env.get(key).and_then(|s| s.trim().parse::<u64>().ok()).unwrap_or(default)
}

/// Scan `/proc` for a live `herdr-core` process and return its age in milliseconds.
pub fn herdr_proc_age_ms(proc_root: &Path) -> Option<u64> {
    let uptime: f64 = std::fs::read_to_string(proc_root.join("uptime")).ok()?
        .split_ascii_whitespace().next()?.parse().ok()?;
    let mut best: Option<u64> = None;
    for ent in std::fs::read_dir(proc_root).ok()?.flatten() {
        let Ok(pid) = ent.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(raw) = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) else { continue };
        let (Some(o), Some(c)) = (raw.find('('), raw.rfind(')')) else { continue };
        if &raw[o + 1..c] != "herdr-core" { continue; }
        let mut f = raw[c + 1..].split_ascii_whitespace();
        let Some(st) = f.next().and_then(|s| s.chars().next()) else { continue };
        if matches!(st, 'Z' | 'X' | 'x') { continue; }
        let Some(ticks) = f.nth(18).and_then(|s| s.parse::<u64>().ok()) else { continue };
        let age = ((uptime - (ticks as f64) / 100.0).max(0.0) * 1000.0) as u64;
        best = Some(best.map_or(age, |prev| prev.max(age)));
    }
    best
}

fn sorted_term_names(snaps: &[TerminalSnapshot]) -> BTreeSet<String> {
    snaps.iter().filter_map(|t| t.name.clone().or_else(|| t.address.clone()).or_else(|| (!t.hc_term.is_empty()).then(|| t.hc_term.clone()))).collect()
}

/// Write `hcCoreDown=true` and at most 1 per-boot deduplicated signed `notify` mail to each project's leader queue.
/// Deduplication uses in-process `alerted_roots` so a stale `hcCoreDown=true` left in `watchdog.md`
/// from a prior crash/boot never swallows the current boot's timeout alert.
pub fn record_herdr_boot_timeout(
    roots: &[PathBuf],
    env: &HashMap<String, String>,
    now_ms_val: i64,
    reason: &str,
    alerted_roots: &mut BTreeSet<PathBuf>,
) {
    tracing::error!(reason = %reason, projects = roots.len(), "ALERT_HERDR_BOOT_TIMEOUT");
    for root in roots {
        let ledger_path = ledger_path_for(root, false);
        if let Some(p) = ledger_path.parent() { let _ = std::fs::create_dir_all(p); }
        let mut ledger = load_ledger(&ledger_path);
        if !ledger.machine.is_object() { ledger.machine = json!({}); }
        if let Some(obj) = ledger.machine.as_object_mut() {
            obj.insert("hcCoreDown".into(), Value::Bool(true));
        }
        record_ledger_event(&mut ledger, "ALERT_HERDR_BOOT_TIMEOUT", &format!("herdr-core 60s 未就绪: {reason}"), now_ms_val);
        let _ = save_ledger(&ledger, &ledger_path, Some(env));
        if alerted_roots.insert(root.clone()) {
            let signed = format!(
                "ALERT_HERDR_BOOT_TIMEOUT: herdr-core 启动超时（{reason}），已持续轮询等待恢复，恢复后自动执行冷启动双轮自愈"
            );
            let req = EnqueueMailReq {
                from: "watchdog".into(),
                to: "leader".into(),
                mail_type: Some("notify".into()),
                system: true,
                signed,
                now_ms: now_ms_val,
                system_code: Some("ALERT_HERDR_BOOT_TIMEOUT".into()),
                ..Default::default()
            };
            if enqueue_mail_record(root, &req).is_ok() {
                let _ = kick_mail_file(root, "leader");
            }
        }
    }
}

async fn wait_terminals_stable<F>(
    proc_root: &Path,
    env: &HashMap<String, String>,
    shutdown_rx: &mut watch::Receiver<bool>,
    list_arc: &Arc<F>,
    first_snaps: Vec<TerminalSnapshot>,
) -> bool
where
    F: Fn() -> Result<Vec<TerminalSnapshot>, String> + Send + Sync + 'static,
{
    let stable_interval_ms = env_u64(env, "CODINGHUB_HERDR_STABLE_INTERVAL_MS", DEFAULT_STABLE_INTERVAL_MS);
    let stable_max_ms = env_u64(env, "CODINGHUB_HERDR_STABLE_MAX_MS", DEFAULT_STABLE_MAX_MS);
    let stable_start = Instant::now();
    let mut prev = sorted_term_names(&first_snaps);
    while (stable_start.elapsed().as_millis() as u64) < stable_max_ms {
        if *shutdown_rx.borrow() { return false; }
        let age_ok = herdr_proc_age_ms(proc_root).is_none_or(|a| a >= HERDR_MIN_STABLE_AGE_MS);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(stable_interval_ms)) => {}
            _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { return false; } }
        }
        let lf = Arc::clone(list_arc);
        if let Ok(Ok(snaps)) = tokio::task::spawn_blocking(move || lf()).await {
            let cur = sorted_term_names(&snaps);
            if age_ok && cur == prev { break; }
            prev = cur;
        }
    }
    true
}

/// Active `hc ls` bootstrap with backoff, cold-start detection, and terminal stability wait.
pub async fn bootstrap_herdr_ready_with<F, P>(
    herdr_sock: &Path, proc_root: &Path, env: &HashMap<String, String>,
    mut shutdown_rx: watch::Receiver<bool>, list_fn: F, mut probe_sock: P,
) -> BootstrapOutcome
where
    F: Fn() -> Result<Vec<TerminalSnapshot>, String> + Send + Sync + 'static,
    P: FnMut(&Path) -> bool,
{
    let cold_start = !probe_sock(herdr_sock) || herdr_proc_age_ms(proc_root).is_none_or(|age| age < COLD_START_AGE_THRESHOLD_MS);
    let timeout_ms = env_u64(env, "CODINGHUB_HERDR_BOOT_TIMEOUT_MS", DEFAULT_HERDR_BOOT_TIMEOUT_MS);
    let (start, list_arc) = (Instant::now(), Arc::new(list_fn));
    let mut attempt = 0usize;
    let first_snaps = loop {
        if *shutdown_rx.borrow() { return BootstrapOutcome::Shutdown; }
        let lf = Arc::clone(&list_arc);
        let last_err = match tokio::task::spawn_blocking(move || lf()).await {
            Ok(Ok(snaps)) => break snaps,
            Ok(Err(e)) => e,
            Err(e) => e.to_string(),
        };
        let elapsed = start.elapsed().as_millis() as u64;
        if elapsed >= timeout_ms { return BootstrapOutcome::TimedOut(last_err); }
        let wait_ms = BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)].min(timeout_ms.saturating_sub(elapsed));
        attempt += 1;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
            _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { return BootstrapOutcome::Shutdown; } }
        }
    };
    if cold_start && !wait_terminals_stable(proc_root, env, &mut shutdown_rx, &list_arc, first_snaps).await {
        return BootstrapOutcome::Shutdown;
    }
    BootstrapOutcome::Ready { cold_start }
}

/// Core boot sequence: herdr bootstrap (with short-interval late-boot recovery after 60s timeout)
/// -> startup hooks -> (when cold_start or late recovery) Pass 1 -> +60s Pass 2.
pub async fn run_boot_sequence_with<F, P, R, H, T>(
    herdr_sock: &Path,
    proc_root: &Path,
    env: &HashMap<String, String>,
    mut shutdown_rx: watch::Receiver<bool>,
    list_fn: F,
    probe_sock: P,
    list_roots: R,
    run_hooks: H,
    run_pass: T,
) -> bool
where
    F: Fn() -> Result<Vec<TerminalSnapshot>, String> + Send + Sync + 'static,
    P: FnMut(&Path) -> bool,
    R: Fn() -> Vec<PathBuf>,
    H: Fn(Vec<PathBuf>) + Send + Sync + 'static,
    T: Fn(u8, Vec<PathBuf>) + Send + Sync + 'static,
{
    let list_arc = Arc::new(list_fn);
    let lf_boot = Arc::clone(&list_arc);
    let mut alerted_roots = BTreeSet::new();
    let cold_start = match bootstrap_herdr_ready_with(
        herdr_sock, proc_root, env, shutdown_rx.clone(), move || lf_boot(), probe_sock,
    ).await {
        BootstrapOutcome::Shutdown => return false,
        BootstrapOutcome::Ready { cold_start } => cold_start,
        BootstrapOutcome::TimedOut(reason) => {
            record_herdr_boot_timeout(&list_roots(), env, now_ms(), &reason, &mut alerted_roots);
            // Blocker 5: keep short-interval polling until herdr-core comes up so recovery
            // runs Pass 1 immediately instead of waiting a full 300s periodic cycle.
            let late_poll_ms = env_u64(env, "CODINGHUB_HERDR_LATE_POLL_MS", DEFAULT_LATE_RECOVERY_POLL_MS);
            let first_snaps = loop {
                if *shutdown_rx.borrow() { return false; }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(late_poll_ms)) => {}
                    _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { return false; } }
                }
                let lf = Arc::clone(&list_arc);
                if let Ok(Ok(snaps)) = tokio::task::spawn_blocking(move || lf()).await {
                    break snaps;
                }
            };
            if !wait_terminals_stable(proc_root, env, &mut shutdown_rx, &list_arc, first_snaps).await {
                return false;
            }
            true
        }
    };
    if *shutdown_rx.borrow() { return false; }
    // Blocker 4: startup hooks MUST run AFTER herdr-core is ready and BEFORE Pass 1.
    let hooks_roots = list_roots();
    let _ = tokio::task::spawn_blocking(move || run_hooks(hooks_roots)).await;
    if cold_start {
        let run_pass_arc = Arc::new(run_pass);
        for pass in [1u8, 2u8] {
            if *shutdown_rx.borrow() { return false; }
            if pass == 2 {
                let delay_ms = env_u64(env, "CODINGHUB_BOOT_PASS2_DELAY_MS", DEFAULT_BOOT_PASS2_DELAY_MS);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { return false; } }
                }
            }
            let cur_roots = list_roots();
            let rp = Arc::clone(&run_pass_arc);
            let _ = tokio::task::spawn_blocking(move || rp(pass, cur_roots)).await;
        }
    }
    true
}

/// Run Stage 232 read-only stuck-seat reminder on the existing watchdog beat.
pub fn run_stuck_reminder_for_project(
    root: &Path,
    repo_root: &Path,
    env: &HashMap<String, String>,
    now_ms_val: i64,
    seat_state_source: &dyn SeatStateSource,
    terminal_io: &dyn TerminalIo,
    mail_sender: &dyn MailSender,
) -> StuckReminderReport {
    let threshold_minutes = resolve_stuck_remind_minutes(env, Some(repo_root));
    if threshold_minutes == 0 { return StuckReminderReport { alerted: Vec::new(), skipped_disabled: true }; }
    check_stuck_seats(&StuckReminderCtx {
        project_root: root, repo_root: Some(repo_root), env, now_ms: now_ms_val, threshold_minutes,
        terminal_io, mail_sender, seat_state_source: Some(seat_state_source), proc_root: Path::new("/proc"),
    })
}

/// Spawn boot-aware watchdog loop: herdr bootstrap -> startup hooks -> (if cold_start/late) Pass 1 -> +60s Pass 2 -> 300s periodic.
pub fn spawn_boot_watchdog_loop(deps: LifecycleLoopDeps) -> JoinHandle<()> {
    let tick_ms = watchdog_tick_interval_ms(&deps.env);
    let (env_boot, repo_boot, lc_boot, shut_boot) = (deps.env.clone(), deps.repo_root.clone(), Arc::clone(&deps.lifecycle), deps.shutdown_rx.clone());
    tokio::spawn(async move {
        let herdr_sock = resolve_herdr_socket_path(&env_boot);
        let (io, probe_root) = (Arc::new(CoreTerminalIo::new(env_boot.clone())), repo_boot.clone());
        let (lc_hooks, lc_pass) = (Arc::clone(&lc_boot), Arc::clone(&lc_boot));
        let (env_roots, repo_roots) = (env_boot.clone(), repo_boot.clone());
        let ok = run_boot_sequence_with(
            &herdr_sock, Path::new("/proc"), &env_boot, shut_boot.clone(),
            move || io.list_terminals(&probe_root).map_err(|e| e.to_string()),
            |p| std::os::unix::net::UnixStream::connect(p).is_ok(),
            move || registered_roots(&env_roots, &repo_roots),
            move |roots| { for r in &roots { let _ = lc_hooks.run_startup_hooks(r); } },
            move |pass, roots| { for r in &roots { let _ = with_cold_boot_pass(Some(pass), || lc_pass.tick_watchdog(r, false)); } },
        ).await;
        if !ok { return; }

        let (env_list, repo_list, lc_tick) = (deps.env.clone(), deps.repo_root.clone(), deps.lifecycle);
        let (env_stuck, repo_stuck) = (deps.env.clone(), deps.repo_root);
        let pass2_delay_ms = env_u64(&deps.env, "CODINGHUB_BOOT_PASS2_DELAY_MS", DEFAULT_BOOT_PASS2_DELAY_MS);
        let shut_pass2 = deps.shutdown_rx.clone();
        let pending_pass2: Arc<Mutex<BTreeSet<PathBuf>>> = Arc::new(Mutex::new(BTreeSet::new()));
        let _ = spawn_project_loop(ProjectLoopConfig {
            loop_name: "watchdog", tick_ms, max_concurrent: MAX_CONCURRENT_DELIVERY_PROJECTS,
            loop_runtime: deps.loop_runtime, shutdown_rx: deps.shutdown_rx, kick: None,
            run_immediately: false, project_locks: None, startup_prepare: None, startup_tick: None,
            list_roots: move || registered_roots(&env_list, &repo_list),
            before_round: Box::new(|_roots| Box::pin(async {})),
            tick_project: Arc::new(move |root: &Path| {
                if let Err(e) = lc_tick.tick_watchdog(root, false) {
                    tracing::warn!(project = %root.display(), error = %e, "watchdog tick failed");
                }
                let _ = run_stuck_reminder_for_project(
                    root, &repo_stuck, &env_stuck, now_ms(),
                    lc_tick.seat_state_source().as_ref(),
                    &CoreTerminalIo::new(env_stuck.clone()),
                    &CoreMailSender::new(None),
                );
                // Blocker 5: if mid-run hcCoreDown true->false scheduled a +60s Pass 2, fire it on schedule.
                let due = load_ledger(&ledger_path_for(root, false))
                    .machine.get("hcRecoveryPass2DueAtMs").and_then(Value::as_i64);
                if due.is_some() && pending_pass2.lock().unwrap().insert(root.to_path_buf()) {
                    let (r2, lc2, p2, mut s2) = (root.to_path_buf(), Arc::clone(&lc_tick), Arc::clone(&pending_pass2), shut_pass2.clone());
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(pass2_delay_ms)) => {
                                let rr = r2.clone();
                                let _ = tokio::task::spawn_blocking(move || { let _ = with_cold_boot_pass(Some(2), || lc2.tick_watchdog(&rr, false)); }).await;
                            }
                            _ = s2.changed() => {}
                        }
                        p2.lock().unwrap().remove(&r2);
                    });
                }
            }),
            extra_wake_check: None,
        }).await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn boot_watchdog_timeout_writes_signed_readable_mail_and_ignores_stale_hc_core_down() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("work/status")).unwrap();
        // Pre-seed stale hcCoreDown=true from a previous crash/boot: MUST NOT swallow this boot's alert!
        let lp = ledger_path_for(&proj, false);
        let mut stale = load_ledger(&lp);
        stale.machine = json!({ "hcCoreDown": true });
        save_ledger(&stale, &lp, None).unwrap();

        let env = HashMap::from([("CODINGHUB_HERDR_BOOT_TIMEOUT_MS".into(), "40".into())]);
        let (_tx, rx) = watch::channel(false);
        let out = bootstrap_herdr_ready_with(&tmp.path().join("missing.sock"), &tmp.path().join("no-proc"), &env, rx, || Err("herdr unavailable".into()), |_| false).await;
        assert!(matches!(out, BootstrapOutcome::TimedOut(_)));
        let mut alerted = BTreeSet::new();
        record_herdr_boot_timeout(&[proj.clone()], &env, 1_700_000_000_000, "herdr unavailable", &mut alerted);
        record_herdr_boot_timeout(&[proj.clone()], &env, 1_700_000_005_000, "herdr unavailable", &mut alerted);
        let ledger = load_ledger(&lp);
        assert_eq!(ledger.machine.get("hcCoreDown"), Some(&Value::Bool(true)));
        let mails: Vec<_> = std::fs::read_dir(proj.join("work/mail/leader/queue")).unwrap().flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json")).collect();
        assert_eq!(mails.len(), 1, "must send 1 mail even with stale hcCoreDown=true, and deduplicate within same boot");
        let rec: Value = serde_json::from_str(&std::fs::read_to_string(mails[0].path()).unwrap()).unwrap();
        assert_eq!(rec.get("system").and_then(Value::as_bool), Some(true));
        assert!(rec.get("signed").and_then(Value::as_str).unwrap_or("").contains("ALERT_HERDR_BOOT_TIMEOUT"), "signed body must be readable: {rec}");
        assert!(rec.get("sha256").and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
        assert!(proj.join("work/mail/leader/.kick").is_file(), "must write .kick for courier wakeup");
    }

    #[tokio::test]
    async fn boot_sequence_runs_hooks_after_herdr_ready_and_recovers_after_late_boot_timeout() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("work/status")).unwrap();
        let env = HashMap::from([
            ("CODINGHUB_HERDR_BOOT_TIMEOUT_MS".into(), "30".into()),
            ("CODINGHUB_HERDR_LATE_POLL_MS".into(), "15".into()),
            ("CODINGHUB_HERDR_STABLE_INTERVAL_MS".into(), "10".into()),
            ("CODINGHUB_HERDR_STABLE_MAX_MS".into(), "25".into()),
            ("CODINGHUB_BOOT_PASS2_DELAY_MS".into(), "15".into()),
        ]);
        let (_tx, rx) = watch::channel(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let trace = Arc::new(Mutex::new(Vec::<String>::new()));
        let (c_list, t_list) = (Arc::clone(&calls), Arc::clone(&trace));
        let (t_hooks, t_pass) = (Arc::clone(&trace), Arc::clone(&trace));
        let p_roots = proj.clone();
        let ok = run_boot_sequence_with(
            &tmp.path().join("missing.sock"),
            &tmp.path().join("no-proc"),
            &env,
            rx,
            move || {
                // Fail during 30ms bootstrap window, succeed on late-recovery poll
                if c_list.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err("herdr still starting".into())
                } else {
                    let mut g = t_list.lock().unwrap();
                    if !g.iter().any(|s| s == "herdr_ready") { g.push("herdr_ready".into()); }
                    Ok(Vec::new())
                }
            },
            |_| false,
            move || vec![p_roots.clone()],
            move |_| { t_hooks.lock().unwrap().push("startup_hooks".into()); },
            move |pass, _| { t_pass.lock().unwrap().push(format!("pass_{pass}")); },
        ).await;
        assert!(ok);
        let got = trace.lock().unwrap().clone();
        assert_eq!(got, vec!["herdr_ready", "startup_hooks", "pass_1", "pass_2"], "hooks must run after herdr ready and late boot must run Pass 1 + Pass 2");
        let mails: Vec<_> = std::fs::read_dir(proj.join("work/mail/leader/queue")).unwrap().flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json")).collect();
        assert_eq!(mails.len(), 1, "late boot timeout must emit 1 alert before recovery");
    }

    #[test]
    fn s232_run_stuck_reminder_uses_real_seat_state_even_when_status_file_says_idle() {
        use crate::lifecycle_adapters::CoreSeatStateSource;
        use crate::seat_state::SeatStateRecord;
        use codinghub_rpc_types::CoreRpcError;
        use codinghub_lifecycle::traits::{TerminalStartOutcome, TerminalStartRequest};
        struct StubTerm;
        impl TerminalIo for StubTerm {
            fn list_terminals(&self, _: &Path) -> Result<Vec<TerminalSnapshot>, CoreRpcError> { Ok(vec![]) }
            fn get_terminal(&self, _: &str) -> Result<Option<TerminalSnapshot>, CoreRpcError> {
                Ok(Some(TerminalSnapshot { role: "worker".into(), hc_term: "wk-1".into(), live: true, fg_argv: vec!["sleep".into(), "99".into()], ..Default::default() }))
            }
            fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok("waiting...\n✳ Working… (10m)".into()) }
            fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
            fn send_keys(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
            fn start_terminal(&self, _: &TerminalStartRequest) -> Result<TerminalStartOutcome, CoreRpcError> { Err(CoreRpcError::internal("unused")) }
            fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        }
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::create_dir_all(proj.join("work/status")).unwrap();
        std::fs::write(proj.join("ledger/roster.md"), "# 名册\nmode: M\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | lead-1 | s1 | . | sp1 | local | active | |\n| worker | supervisor | claude | wk-1 | s2 | . | sp1 | local | active | |\n").unwrap();
        std::fs::write(proj.join("work/status/worker.md"), "🟢 idle\n状态：闲\n").unwrap();
        let mirror = Arc::new(std::sync::RwLock::new(HashMap::from([(
            "worker".to_string(),
            SeatStateRecord { project_root: Some(proj.to_string_lossy().into()), seat: Some("worker".into()), state: "working".into(), ..Default::default() },
        )])));
        let (src, mail, env) = (CoreSeatStateSource::new(Arc::clone(&mirror)), CoreMailSender::new(None), HashMap::from([("CODINGHUB_TEST_MODE".into(), "1".into()), ("HOME".into(), tmp.path().to_string_lossy().into())]));
        let t0 = 1_700_000_000_000i64;
        assert!(run_stuck_reminder_for_project(&proj, tmp.path(), &env, t0, &src, &StubTerm, &mail).alerted.is_empty());
        assert_eq!(run_stuck_reminder_for_project(&proj, tmp.path(), &env, t0 + 31 * 60_000, &src, &StubTerm, &mail).alerted, vec!["worker"]);
        let mails: Vec<_> = std::fs::read_dir(proj.join("work/mail/leader/queue")).unwrap().flatten().filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json")).collect();
        assert_eq!(mails.len(), 1);
        // Real state missing -> unknown: neither alerts nor clears stuckRemindHash.
        mirror.write().unwrap().clear();
        assert!(run_stuck_reminder_for_project(&proj, tmp.path(), &env, t0 + 40 * 60_000, &src, &StubTerm, &mail).alerted.is_empty());
        assert!(load_ledger(&ledger_path_for(&proj, false)).machine["members"]["worker"]["stuckRemindHash"].as_str().is_some());
    }
}
