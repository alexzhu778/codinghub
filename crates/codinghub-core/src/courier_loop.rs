//! Production background project loops inside `codinghub-core` (`C1470` / `C1471` / `C1472` / `C1474`).
//!
//! All three loops (`delivery`, `schedule`, `watchdog`) share one generic
//! [`spawn_project_loop`] dispatcher so concurrency, per-project serialization,
//! panic accounting, per-project timestamps, and shutdown drain behave
//! identically everywhere:
//! - Per-project `try_lock_owned()` ensures a project never runs overlapping ticks.
//! - Concurrency `Semaphore` permit is acquired **inside** the spawned task
//!   (NOT `try_acquire_owned()` before spawn), fixing the `C1474` starvation bug
//!   where project #5+ could starve forever behind the first 4 projects.
//! - Each loop is controlled strictly by its own `CoreLoopFlags` switch
//!   (`CODINGHUB_DISABLE_DELIVERY` / `CODINGHUB_DISABLE_SCHEDULE` /
//!   `CODINGHUB_DISABLE_WATCHDOG`). When disabled, the loop never starts, never
//!   touches any project directory, and writes 0 bytes (Erratum 27).
//! - On shutdown, drains in-flight tasks up to [`SHUTDOWN_DRAIN_MS`] (5s).

#[path = "boot_watchdog.rs"]
pub mod boot_watchdog;

use crate::gate::GateStateStore;
use crate::herdr_adapter::HerdrAdapter;
use crate::registry::{list_registered_project_dirs, parse_roster_file};
use crate::seat_state::SeatStateRecord;
use crate::{now_ms, LoopRuntimeState};
use codinghub_lifecycle::LifecycleService;
use codinghub_mail::courier::{
    build_courier_ctx, recover_in_flight, rotating_state_safe, run_courier_tick, CourierCtx,
    CourierCtxOpts,
};
use codinghub_mail::steps::identity::{CoreSeatState, TerminalBreakerStore};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::sync::{watch, Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

/// Default delivery poll interval matching legacy `server.mjs` `mailCourierTickMs()`.
pub const DEFAULT_COURIER_TICK_MS: u64 = 3_000;
/// Lower bound for delivery poll interval matching legacy `Math.max(250, ...)`.
pub const MIN_COURIER_TICK_MS: u64 = 250;
/// Default schedule poll interval matching legacy `server.mjs` `setupScheduleTicker`.
pub const DEFAULT_SCHEDULE_TICK_MS: u64 = 15_000;
/// Lower bound for schedule poll interval matching legacy `Math.max(1000, ...)`.
pub const MIN_SCHEDULE_TICK_MS: u64 = 1_000;
/// Default watchdog poll interval matching legacy `server.mjs` `WATCHDOG_INTERVAL_MS`.
pub const DEFAULT_WATCHDOG_INTERVAL_MS: u64 = 5 * 60 * 1_000;
/// Lower bound for watchdog poll interval (prevents accidental spin).
pub const MIN_WATCHDOG_INTERVAL_MS: u64 = 250;
/// Max concurrent project ticks per loop (`C1471` #5 / `C1474`).
pub const MAX_CONCURRENT_DELIVERY_PROJECTS: usize = 4;
/// Max time to wait for in-flight ticks during daemon shutdown.
pub const SHUTDOWN_DRAIN_MS: u64 = 5_000;

/// Resolve courier tick interval from env (`CODINGHUB_MAIL_COURIER_TICK_MS`).
pub fn courier_tick_interval_ms(env: &HashMap<String, String>) -> u64 {
    env.get("CODINGHUB_MAIL_COURIER_TICK_MS")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.max(MIN_COURIER_TICK_MS))
        .unwrap_or(DEFAULT_COURIER_TICK_MS)
}

/// Resolve schedule tick interval from env (`CODINGHUB_SCHEDULE_TICK_MS`).
pub fn schedule_tick_interval_ms(env: &HashMap<String, String>) -> u64 {
    env.get("CODINGHUB_SCHEDULE_TICK_MS")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.max(MIN_SCHEDULE_TICK_MS))
        .unwrap_or(DEFAULT_SCHEDULE_TICK_MS)
}

/// Resolve watchdog tick interval from env (`CODINGHUB_WATCHDOG_INTERVAL_MS` /
/// `MULTI_CLI_WATCHDOG_INTERVAL_MS`).
pub fn watchdog_tick_interval_ms(env: &HashMap<String, String>) -> u64 {
    env.get("CODINGHUB_WATCHDOG_INTERVAL_MS")
        .or_else(|| env.get("MULTI_CLI_WATCHDOG_INTERVAL_MS"))
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(|v| v.max(MIN_WATCHDOG_INTERVAL_MS))
        .unwrap_or(DEFAULT_WATCHDOG_INTERVAL_MS)
}

/// Default seat-runtime poll interval (1 minute, independent of watchdog).
pub const DEFAULT_SEAT_RUNTIME_POLL_MS: u64 = 60_000;
/// Lower bound for seat-runtime poll interval overrides.
pub const MIN_SEAT_RUNTIME_POLL_MS: u64 = 50;

/// Resolve seat-runtime poll interval from env (`CODINGHUB_SEAT_RUNTIME_POLL_MS`).
pub fn seat_runtime_poll_interval_ms(env: &HashMap<String, String>) -> u64 {
    env.get("CODINGHUB_SEAT_RUNTIME_POLL_MS").and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0).map(|v| v.max(MIN_SEAT_RUNTIME_POLL_MS)).unwrap_or(DEFAULT_SEAT_RUNTIME_POLL_MS)
}

fn seat_runtime_env_map(opts: &codinghub_lifecycle::seat_runtime::PollOptions) -> HashMap<String, String> {
    opts.env.as_ref().map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_else(codinghub_project::test_guard::process_env)
}

fn seat_runtime_resolve_default(root: &Path, engine: &str, probe: &codinghub_lifecycle::seat_runtime::SeatRuntimeProbe,
    env: &HashMap<String, String>, opts: &codinghub_lifecycle::seat_runtime::PollOptions) -> codinghub_lifecycle::seat_runtime::FreshRuntime {
    let env_btree = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let result = codinghub_engines::resolve_resume_runtime_config(engine, &codinghub_engines::ResumeRuntimeProbe {
        fg_pid: probe.fg_pid.and_then(|p| u32::try_from(p).ok()),
        term_pid: probe.term_pid.and_then(|p| u32::try_from(p).ok()),
        fg_argv: probe.fg_argv.clone(),
        fg_argv_text: if probe.fg_argv_present && probe.fg_argv.is_empty() { Some(String::new()) } else { None },
        screen_text: Some(probe.screen_text.clone()), config_dir: probe.config_dir.clone(),
        home: probe.home.as_deref().map(PathBuf::from),
        proc_root: Some(probe.proc_root.clone().or_else(|| opts.proc_root.clone()).unwrap_or_else(|| PathBuf::from("/proc"))),
        env: Some(env_btree), session_id: probe.native_id.clone(),
        cwd: probe.cwd.as_deref().map(PathBuf::from).filter(|p| p.join("work/runtime/seat-runtime.json").exists()).or_else(|| Some(root.to_path_buf())),
        jsonl_path: probe.jsonl_path.clone(), read_settings: true, ..Default::default()
    });
    codinghub_lifecycle::seat_runtime::FreshRuntime { model: result.model, effort: result.effort }
}

/// Poll one project's seat runtime and write `work/runtime/seat-runtime.json`
/// only when the member map changed (or the file is missing with members).
pub fn poll_project_seat_runtime_if_changed(project_root: &Path, opts: &codinghub_lifecycle::seat_runtime::PollOptions) -> Result<bool, String> {
    use codinghub_lifecycle::seat_runtime as sr;
    use codinghub_project::roster::{self, ParseRosterOptions};
    use codinghub_rpc_types::SeatRuntimeFile;
    let root = codinghub_project::path_util::lexical_resolve(project_root);
    let env = seat_runtime_env_map(opts);
    codinghub_project::test_guard::assert_writable_root_with_env(&root, "pollProjectSeatRuntime", &env).map_err(|e| e.message)?;
    let roster_text = std::fs::read_to_string(root.join("ledger").join("roster.md")).map_err(|e| e.to_string())?;
    let home_dir = opts.home_dir.clone().unwrap_or_else(|| codinghub_project::test_guard::home_dir_path(Some(&env)));
    let roster = roster::parse_roster_content_with_env(&roster_text, &ParseRosterOptions { include_human: true, require_engine: false, home_dir: Some(home_dir), ..Default::default() }, &env);
    let now_iso = opts.now_iso.clone().filter(|s| !s.is_empty())
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    let prev_members = sr::read_seat_runtime_members(&root);
    let mut next_members = std::collections::BTreeMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    for member in &roster.members {
        let name = sr::clean_text(Some(&member.name)).or_else(|| sr::clean_text(Some(&member.role)));
        let Some(name) = name else { continue };
        let (lower, pos_lower) = (name.to_lowercase(), member.position.trim().to_lowercase());
        if lower == "human" || lower.starts_with("subcli") || pos_lower.starts_with("subcli") || !roster::is_local_runtime(&member.runtime) || !seen.insert(name.clone()) { continue; }
        let engine = sr::clean_text(member.engine.as_deref());
        let current_native_id = sr::clean_scalar_str(member.native_id.as_deref());
        let (mut fresh, mut live_screen) = (sr::FreshRuntime::default(), None);
        if let Some(engine) = &engine {
            let probe = sr::resolve_probe_for_member(&root, member, &roster, opts);
            if probe.live {
                if engine == "agy" && !probe.screen_text.trim().is_empty() {
                    let scr = codinghub_engines::extract_screen_model_effort(engine, &probe.screen_text);
                    live_screen = sr::clean_text(scr.model.as_deref()).map(|m| (m, sr::clean_text(scr.effort.as_deref())));
                }
                let raw = match &opts.resolve_runtime { Some(resolve) => resolve(engine, &probe), None => seat_runtime_resolve_default(&root, engine, &probe, &env, opts) };
                fresh = sr::FreshRuntime { model: sr::clean_text(raw.model.as_deref()), effort: sr::clean_text(raw.effort.as_deref()) };
            }
        }
        let mut merged = sr::merge_member_runtime(prev_members.get(&name), current_native_id.as_deref(), Some(&fresh), Some(&now_iso));
        if let Some(prev) = prev_members.get(&name) {
            let mut cmp = merged.clone(); cmp.read_at = prev.read_at.clone();
            if cmp == *prev { merged = prev.clone(); }
        }
        if let Some((sm, se)) = live_screen {
            merged.extra.shift_remove("screenModel"); merged.extra.shift_remove("screenEffort");
            if !codinghub_engines::resume_runtime::is_agy_orchestrator_model(&sm) && let Some(e) = se { merged.extra.insert("screenEffort".into(), Value::String(e)); }
            merged.extra.insert("screenModel".into(), Value::String(sm));
        }
        next_members.insert(name, merged);
    }
    let changed = next_members != prev_members;
    let missing = !sr::get_seat_runtime_path(&root).exists();
    if !changed && !(missing && !next_members.is_empty()) { return Ok(false); }
    let payload = SeatRuntimeFile { members: next_members.into_iter().collect(), updated_at: Some(Some(now_iso)), extra: Default::default() };
    sr::write_seat_runtime_atomic(&root, &payload)?;
    Ok(true)
}

/// Convert an in-memory `SeatStateRecord` into `codinghub-mail`'s `CoreSeatState`.
pub fn to_core_seat_state(rec: &SeatStateRecord) -> CoreSeatState {
    CoreSeatState {
        state: rec.state.clone(),
        probe_tier: Some(rec.probe_tier.clone()),
        terminal_live: Some(rec.terminal_live),
        foreground_busy: Some(rec.foreground_busy),
        mail_deliverable: Some(rec.mail_deliverable),
        unknown_reason: rec.unknown_reason.clone(),
    }
}

/// Build a production [`CourierCtx`] wired to real core dependencies (zero no-ops).
pub fn build_core_courier_ctx(
    root: PathBuf,
    env: &HashMap<String, String>,
    gate: Arc<GateStateStore>,
    seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>,
    breaker: Arc<Mutex<TerminalBreakerStore>>,
) -> CourierCtx {
    let gate_for_typed = Arc::clone(&gate);
    let gate_for_phase = Arc::clone(&gate);
    let mirror_for_seat = Arc::clone(&seat_mirror);

    build_courier_ctx(CourierCtxOpts {
        root: Some(root),
        hc: None,
        hc_timeout_ms: None,
        hc_write_timeout_ms: None,
        log: Some(Arc::new(|msg| {
            tracing::info!(target: "codinghub_core::courier", "{msg}");
        })),
        breaker: Some(breaker),
        paste: None,
        now: None,
        sleep: None,
        mail_stuck_remind: None,
        channel_registry: None,
        mail_spec_override: None,
        get_seat_state: Arc::new(move |member| {
            let term = member.hc_term.as_deref()?.trim();
            if term.is_empty() || term == "—" {
                return None;
            }
            let guard = mirror_for_seat.read().ok()?;
            if let Some(rec) = guard.get(term) {
                return Some(to_core_seat_state(rec));
            }
            guard
                .values()
                .find(|rec| {
                    rec.terminal.as_deref() == Some(term)
                        || rec.terminal_name.as_deref() == Some(term)
                })
                .map(to_core_seat_state)
        }),
        saw_typed_input: Arc::new(move |term, since_ms| {
            gate_for_typed.saw_typed_input(term, since_ms)
        }),
        gate_set_phase: Arc::new(move |term, phase, until_ms| {
            gate_for_phase.set_phase(term, phase, until_ms);
        }),
        rotating_state_safe: Arc::new(|proj_root, role, labels| {
            rotating_state_safe(proj_root, role, labels)
        }),
        env: Some(env.clone()),
    })
}

/// Discover active initialized project roots for background loops.
pub fn registered_roots(env: &HashMap<String, String>, _fallback_root: &Path) -> Vec<PathBuf> {
    list_registered_project_dirs(env)
        .into_iter()
        .filter(|p| p.join("ledger").join("roster.md").is_file())
        .collect()
}

/// Sync terminal `name -> address` aliases and active `rotating` flags from
/// live herdr labels + on-disk `.rotate.lock` files into [`GateStateStore`]
/// (`C1471` #1 & #3).
pub async fn sync_gate_aliases_and_rotating(
    roots: &[PathBuf],
    herdr: &HerdrAdapter,
    gate: &GateStateStore,
) {
    let live_terms = herdr.list_snapshot().await;
    gate.update_aliases_from_terminals(&live_terms);

    let catalog = codinghub_engines::load_engine_capabilities(None);
    let mut active: HashSet<String> = HashSet::new();
    for root in roots {
        let Ok(roster) = parse_roster_file(root, "M") else {
            continue;
        };
        for member in roster.members {
            if member.role != "human"
                && (member.runtime.is_empty() || member.runtime == "local")
                && let Some(eng) = member.engine.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "—")
                && let Some(cap) = codinghub_engines::find_engine_capability(eng, &catalog)
                && !cap.seat
            {
                tracing::warn!(project = %root.display(), seat = %member.role, engine = %cap.id, "legacy non-seat engine in roster (D-141); seat cannot receive formal mail");
            }
            let Some(ref raw_term) = member.hc_term else {
                continue;
            };
            let tname = raw_term.trim();
            if tname.is_empty() || tname == "—" {
                continue;
            }
            let labels: Map<String, Value> = live_terms
                .iter()
                .find(|t| {
                    t.address.as_deref() == Some(tname) || t.name.as_deref() == Some(tname)
                })
                .map(|t| t.labels.clone())
                .unwrap_or_default();
            let state = rotating_state_safe(root, &member.role, &labels);
            let is_rotating = if let Some(s) = state.as_deref() {
                s == "rotating"
            } else if !labels.contains_key("codinghub.lifecycle") {
                let lock_path = root
                    .join("work")
                    .join("handoffs")
                    .join(&member.role)
                    .join(".rotate.lock");
                std::fs::read(&lock_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .is_some_and(|lock| {
                        lock.get("blocked").and_then(Value::as_bool) != Some(true)
                            && matches!(
                                lock.get("phase").and_then(Value::as_str),
                                Some("preparing" | "switching" | "awaiting_new")
                            )
                    })
            } else {
                false
            };
            if is_rotating {
                active.insert(gate.canonical_id(tname));
            }
        }
    }
    gate.sync_rotating_set(&active);
}

/// Lightweight fingerprint of `work/mail/` queue & `.kick` mtimes to detect changes
/// without extra dependencies or creating missing directories.
fn mail_dir_fingerprint(root: &Path) -> u64 {
    let mail_dir = root.join("work").join("mail");
    let Ok(roles) = std::fs::read_dir(&mail_dir) else {
        return 0;
    };
    let mut acc: u64 = 0;
    for entry in roles.flatten() {
        let role_dir = entry.path();
        for sub in [role_dir.join("queue"), role_dir.join(".kick"), role_dir] {
            if let Ok(meta) = std::fs::metadata(&sub)
                && let Ok(mtime) = meta.modified()
            {
                let nanos = mtime
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                acc = acc.wrapping_mul(1_099_511_628_211).wrapping_add(nanos);
            }
        }
    }
    acc
}

pub type ProjectLocks = Arc<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>>;

pub fn new_project_locks() -> ProjectLocks {
    Arc::new(Mutex::new(HashMap::new()))
}

/// Canonical lock key (`C1483` §4.1) so symlinks and different path spellings
/// share the exact same per-project mutex.
pub fn canonical_lock_key(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

pub fn lock_for_project(locks: &ProjectLocks, dir: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let key = canonical_lock_key(dir);
    let mut guard = locks.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        guard
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// Drop guard removing a project key from the queued/active set on exit.
struct ActiveKeyGuard {
    set: Arc<Mutex<HashSet<PathBuf>>>,
    key: PathBuf,
}

impl Drop for ActiveKeyGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.set.lock() {
            g.remove(&self.key);
        }
    }
}

/// Drop guard clearing an in-flight tick marker inside `spawn_blocking` so it
/// accurately tracks the real blocking execution even if the outer loop crashes.
struct InFlightMarkerGuard {
    rt: Arc<LoopRuntimeState>,
    loop_name: &'static str,
    root_key: PathBuf,
}

impl Drop for InFlightMarkerGuard {
    fn drop(&mut self) {
        self.rt.mark_project_finished(self.loop_name, &self.root_key);
    }
}

/// Slow-tick warning thresholds (`C1479` §3.1): delivery 2m, watchdog 10m.
fn slow_threshold_ms(loop_name: &str) -> u64 {
    match loop_name {
        "delivery" => 120_000,
        "watchdog" => 600_000,
        "schedule" => 120_000,
        _ => 120_000,
    }
}

/// Compute exponential crash-restart backoff (`C1483` §4.6), capped at 60s.
pub fn crash_restart_backoff_secs(consecutive_crashes: u32) -> u64 {
    let exp = consecutive_crashes.min(6);
    (1u64 << exp).min(60)
}

/// Shared non-starving project dispatcher (`C1474` / `C1483` §4.2–§4.4).
///
/// Key invariants:
/// 1. Acquire the shared `Semaphore` permit **first**, and ONLY THEN try to
///    lock the canonicalized per-project mutex. Queued ticks never hold the
///    project lock, so portal `systemNow` / `manualSend` never block behind
///    semaphore queuing.
/// 2. Move the `OwnedMutexGuard` **inside** `spawn_blocking` so that if the
///    outer async loop crashes and restarts, the lock stays held until the
///    blocking work truly finishes.
/// 3. Record `in_flight` start/finish inside `LoopRuntimeState` and warn at
///    most once per slow round.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_projects_non_starving<F>(
    loop_name: &'static str,
    roots: Vec<PathBuf>,
    project_locks: &ProjectLocks,
    semaphore: &Arc<Semaphore>,
    in_flight: &mut JoinSet<()>,
    loop_runtime: &Arc<LoopRuntimeState>,
    shutdown_rx: &watch::Receiver<bool>,
    tick_fn: Arc<F>,
) where
    F: Fn(&Path) + Send + Sync + 'static + ?Sized,
{
    let queued = Arc::new(Mutex::new(HashSet::new()));
    dispatch_projects_non_starving_with_dedup(
        loop_name,
        roots,
        project_locks,
        &queued,
        semaphore,
        in_flight,
        loop_runtime,
        shutdown_rx,
        tick_fn,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn dispatch_projects_non_starving_with_dedup<F>(
    loop_name: &'static str,
    roots: Vec<PathBuf>,
    project_locks: &ProjectLocks,
    queued_keys: &Arc<Mutex<HashSet<PathBuf>>>,
    semaphore: &Arc<Semaphore>,
    in_flight: &mut JoinSet<()>,
    loop_runtime: &Arc<LoopRuntimeState>,
    shutdown_rx: &watch::Receiver<bool>,
    tick_fn: Arc<F>,
) where
    F: Fn(&Path) + Send + Sync + 'static + ?Sized,
{
    for root in roots {
        if *shutdown_rx.borrow() {
            break;
        }
        let root_key = canonical_lock_key(&root);
        let inserted = {
            let mut g = queued_keys.lock().unwrap_or_else(|e| e.into_inner());
            g.insert(root_key.clone())
        };
        if !inserted {
            continue;
        }
        let active_guard = ActiveKeyGuard {
            set: Arc::clone(queued_keys),
            key: root_key.clone(),
        };
        let plock = lock_for_project(project_locks, &root_key);
        let sem = Arc::clone(semaphore);
        let rt_cloned = Arc::clone(loop_runtime);
        let tick_cloned = Arc::clone(&tick_fn);
        in_flight.spawn(async move {
            let _active_guard = active_guard;
            // C1483 §4.2: Semaphore permit FIRST, then per-project lock so
            // queued ticks never hold the project lock against portal sends.
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            let Ok(project_guard) = plock.try_lock_owned() else {
                return;
            };
            let root_for_job = root.clone();
            let root_key_for_job = root_key.clone();
            let rt_for_job = Arc::clone(&rt_cloned);
            let started_at = std::time::Instant::now();
            rt_cloned.mark_project_started(loop_name, &root_key, now_ms());
            // C1483 §4.3: Move `project_guard` and in-flight marker INSIDE the
            // blocking closure so crash-restart keeps the lock held until done.
            match tokio::task::spawn_blocking(move || {
                let _project_guard = project_guard;
                let _marker = InFlightMarkerGuard {
                    rt: rt_for_job,
                    loop_name,
                    root_key: root_key_for_job,
                };
                tick_cloned(&root_for_job);
            })
            .await
            {
                Ok(()) => {
                    let elapsed_ms = started_at.elapsed().as_millis() as u64;
                    if elapsed_ms >= slow_threshold_ms(loop_name)
                        && rt_cloned.mark_slow_warned_once(loop_name, &root_key)
                    {
                        tracing::warn!(
                            loop_name = loop_name,
                            project = %root.display(),
                            elapsed_ms = elapsed_ms,
                            "background loop tick exceeded slow threshold"
                        );
                        rt_cloned.record_slow(loop_name);
                    }
                    rt_cloned.record_project_run_ms(loop_name, &root, now_ms());
                }
                Err(e) => {
                    tracing::error!(
                        loop_name = loop_name,
                        project = %root.display(),
                        error = %e,
                        "background loop tick panicked"
                    );
                    rt_cloned.record_panic(loop_name);
                }
            }
        });
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
type StartupPrepareHook = Box<dyn FnOnce(&[PathBuf]) -> BoxFuture<'static, ()> + Send>;
type StartupTickFn = Arc<dyn Fn(&Path) + Send + Sync>;
type BeforeRoundHook = Box<dyn Fn(&[PathBuf]) -> BoxFuture<'static, ()> + Send + Sync>;
type ExtraWakeCheckFn = Arc<dyn Fn(&[PathBuf]) -> bool + Send + Sync>;

/// Generic configuration for one background project loop (`delivery` / `schedule` / `watchdog`).
pub struct ProjectLoopConfig<ListFn, TickFn> {
    pub loop_name: &'static str,
    pub tick_ms: u64,
    pub max_concurrent: usize,
    pub loop_runtime: Arc<LoopRuntimeState>,
    pub shutdown_rx: watch::Receiver<bool>,
    pub kick: Option<Arc<Notify>>,
    pub run_immediately: bool,
    pub project_locks: Option<ProjectLocks>,
    pub startup_prepare: Option<StartupPrepareHook>,
    pub startup_tick: Option<StartupTickFn>,
    pub list_roots: ListFn,
    pub before_round: BeforeRoundHook,
    pub tick_project: Arc<TickFn>,
    pub extra_wake_check: Option<ExtraWakeCheckFn>,
}

fn check_and_warn_active_slow(loop_name: &'static str, rt: &LoopRuntimeState) {
    let threshold = slow_threshold_ms(loop_name) as i64;
    let snap = rt.in_flight_json();
    let Some(map) = snap.get(loop_name).and_then(Value::as_object) else {
        return;
    };
    for (proj, info) in map {
        let elapsed = info.get("elapsedMs").and_then(Value::as_i64).unwrap_or(0);
        if elapsed >= threshold && rt.mark_slow_warned_once(loop_name, Path::new(proj)) {
            tracing::warn!(
                loop_name = loop_name,
                project = %proj,
                elapsed_ms = elapsed,
                "background loop tick still in flight past slow threshold"
            );
            rt.record_slow(loop_name);
        }
    }
}

/// Spawn one background project loop sharing the exact same lifecycle,
/// non-starving dispatch (`C1474`), slow-tick detection + exponential crash-restart
/// backoff (`C1483` §4.4–§4.6), panic accounting, per-project timestamps, and 5s
/// shutdown drain across `delivery`, `schedule`, and `watchdog`.
pub fn spawn_project_loop<ListFn, TickFn>(
    cfg: ProjectLoopConfig<ListFn, TickFn>,
) -> JoinHandle<()>
where
    ListFn: Fn() -> Vec<PathBuf> + Send + Sync + 'static,
    TickFn: Fn(&Path) + Send + Sync + 'static,
{
    let project_locks: ProjectLocks = cfg
        .project_locks
        .unwrap_or_else(|| Arc::new(Mutex::new(HashMap::new())));
    let queued_keys: Arc<Mutex<HashSet<PathBuf>>> = Arc::new(Mutex::new(HashSet::new()));
    let semaphore = Arc::new(Semaphore::new(cfg.max_concurrent.max(1)));
    let loop_name = cfg.loop_name;
    let tick_ms = cfg.tick_ms;
    let loop_runtime = Arc::clone(&cfg.loop_runtime);
    let mut shutdown_rx = cfg.shutdown_rx;
    let kick = cfg.kick;
    let run_immediately = cfg.run_immediately;
    let list_roots = Arc::new(cfg.list_roots);
    let before_round = Arc::new(cfg.before_round);
    let tick_project = cfg.tick_project;
    let extra_wake_check = cfg.extra_wake_check;
    let mut startup_prepare_opt = cfg.startup_prepare;
    let mut startup_tick_opt = cfg.startup_tick;

    tokio::spawn(async move {
        let mut consecutive_crashes: u32 = 0;
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let rt_inner = Arc::clone(&loop_runtime);
            let mut shut_inner = shutdown_rx.clone();
            let locks_inner = Arc::clone(&project_locks);
            let queued_inner = Arc::clone(&queued_keys);
            let sem_inner = Arc::clone(&semaphore);
            let kick_inner = kick.clone();
            let list_inner = Arc::clone(&list_roots);
            let before_inner = Arc::clone(&before_round);
            let tick_inner = Arc::clone(&tick_project);
            let wake_inner = extra_wake_check.clone();
            let startup_prepare_inner = startup_prepare_opt.take();
            let startup_tick_inner = startup_tick_opt.take();
            let attempt_started = std::time::Instant::now();

            let inner_handle = tokio::spawn(async move {
                rt_inner.set_running(loop_name, true);
                let mut in_flight: JoinSet<()> = JoinSet::new();
                // C1483 §4.5: Run startup recovery through the same non-starving
                // dispatcher so one stuck project cannot block other projects.
                let had_startup_tick = startup_tick_inner.is_some();
                if startup_prepare_inner.is_some() || had_startup_tick {
                    let init_roots = list_inner();
                    if let Some(prep) = startup_prepare_inner {
                        prep(&init_roots).await;
                    }
                    if let Some(stick) = startup_tick_inner {
                        dispatch_projects_non_starving_with_dedup(
                            loop_name,
                            init_roots,
                            &locks_inner,
                            &queued_inner,
                            &sem_inner,
                            &mut in_flight,
                            &rt_inner,
                            &shut_inner,
                            stick,
                        );
                        // I-602: Drain startup tick before entering periodic loop so
                        // `queued_inner` keys are released; stay responsive to shutdown.
                        while !in_flight.is_empty() {
                            if *shut_inner.borrow() {
                                break;
                            }
                            tokio::select! {
                                _ = in_flight.join_next() => {}
                                changed = shut_inner.changed() => {
                                    if changed.is_err() || *shut_inner.borrow() {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                rt_inner.record_run_ms(loop_name, now_ms());

                // I-602: Use Option<Instant> so uptime < tick_ms never underflows
                // Instant::checked_sub and stalls the first tick by 5 minutes.
                let mut last_tick_at: Option<std::time::Instant> =
                    if run_immediately && !had_startup_tick {
                        None
                    } else {
                        Some(std::time::Instant::now())
                    };
                let poll_interval = Duration::from_millis(250.min(tick_ms).max(50));
                let mut watch_timer = tokio::time::interval(poll_interval);
                watch_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                loop {
                    while in_flight.try_join_next().is_some() {}
                    check_and_warn_active_slow(loop_name, &rt_inner);

                    if *shut_inner.borrow() {
                        break;
                    }

                    let mut should_run = last_tick_at
                        .map(|t| t.elapsed() >= Duration::from_millis(tick_ms))
                        .unwrap_or(true);
                    if !should_run {
                        tokio::select! {
                            changed = shut_inner.changed() => {
                                if changed.is_err() || *shut_inner.borrow() {
                                    break;
                                }
                            }
                            _ = async {
                                if let Some(ref k) = kick_inner {
                                    k.notified().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {
                                should_run = true;
                            }
                            _ = watch_timer.tick() => {
                                check_and_warn_active_slow(loop_name, &rt_inner);
                                if last_tick_at
                                    .map(|t| t.elapsed() >= Duration::from_millis(tick_ms))
                                    .unwrap_or(true)
                                {
                                    should_run = true;
                                } else if let Some(ref check) = wake_inner {
                                    let roots = list_inner();
                                    if check(&roots) {
                                        should_run = true;
                                    }
                                }
                            }
                        }
                    }

                    if !should_run || *shut_inner.borrow() {
                        continue;
                    }

                    last_tick_at = Some(std::time::Instant::now());
                    let roots = list_inner();
                    before_inner(&roots).await;

                    dispatch_projects_non_starving_with_dedup(
                        loop_name,
                        roots,
                        &locks_inner,
                        &queued_inner,
                        &sem_inner,
                        &mut in_flight,
                        &rt_inner,
                        &shut_inner,
                        Arc::clone(&tick_inner),
                    );
                }

                let _ = tokio::time::timeout(Duration::from_millis(SHUTDOWN_DRAIN_MS), async {
                    while in_flight.join_next().await.is_some() {}
                })
                .await;
                rt_inner.set_running(loop_name, false);
            });

            match inner_handle.await {
                Ok(()) => break,
                Err(e) => {
                    if attempt_started.elapsed() >= Duration::from_secs(60) {
                        consecutive_crashes = 0;
                    }
                    let backoff_secs = crash_restart_backoff_secs(consecutive_crashes);
                    consecutive_crashes = consecutive_crashes.saturating_add(1);
                    loop_runtime.set_running(loop_name, false);
                    loop_runtime.record_panic(loop_name);
                    loop_runtime.record_restart(loop_name);
                    tracing::error!(
                        loop_name = loop_name,
                        backoff_secs = backoff_secs,
                        consecutive_crashes = consecutive_crashes,
                        error = %e,
                        "background loop crashed; restarting with exponential backoff"
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Background delivery loop dependencies.
pub struct DeliveryLoopDeps {
    pub env: HashMap<String, String>,
    pub repo_root: PathBuf,
    pub herdr: Arc<HerdrAdapter>,
    pub gate: Arc<GateStateStore>,
    pub seat_mirror: Arc<RwLock<HashMap<String, SeatStateRecord>>>,
    pub breaker: Arc<Mutex<TerminalBreakerStore>>,
    pub kick: Arc<Notify>,
    pub project_locks: ProjectLocks,
    pub loop_runtime: Arc<LoopRuntimeState>,
    pub shutdown_rx: watch::Receiver<bool>,
}

/// Spawn the background delivery loop using the shared dispatcher.
pub fn spawn_delivery_loop(deps: DeliveryLoopDeps) -> JoinHandle<()> {
    let tick_ms = courier_tick_interval_ms(&deps.env);
    let env_list = deps.env.clone();
    let repo_list = deps.repo_root.clone();
    let env_start = deps.env.clone();
    let herdr_start = Arc::clone(&deps.herdr);
    let gate_start = Arc::clone(&deps.gate);
    let mirror_start = Arc::clone(&deps.seat_mirror);
    let breaker_start = Arc::clone(&deps.breaker);
    let herdr_round = Arc::clone(&deps.herdr);
    let gate_round = Arc::clone(&deps.gate);
    let fp_state: Arc<Mutex<HashMap<PathBuf, u64>>> = Arc::new(Mutex::new(HashMap::new()));
    let fp_tick = Arc::clone(&fp_state);

    let tick_fn = {
        let env_t = deps.env;
        let gate_t = deps.gate;
        let mirror_t = deps.seat_mirror;
        let breaker_t = deps.breaker;
        Arc::new(move |root: &Path| {
            if let Ok(mut g) = fp_tick.lock() {
                g.insert(root.to_path_buf(), mail_dir_fingerprint(root));
            }
            let ctx = build_core_courier_ctx(
                root.to_path_buf(),
                &env_t,
                Arc::clone(&gate_t),
                Arc::clone(&mirror_t),
                Arc::clone(&breaker_t),
            );
            run_courier_tick(&ctx);
        })
    };

    let fp_check = Arc::clone(&fp_state);
    let extra_wake_check: ExtraWakeCheckFn =
        Arc::new(move |roots: &[PathBuf]| {
            let mut changed_any = false;
            if let Ok(mut map) = fp_check.lock() {
                for r in roots {
                    let fp = mail_dir_fingerprint(r);
                    let prev = map.insert(r.clone(), fp);
                    if prev.is_some_and(|p| p != fp) {
                        changed_any = true;
                    }
                }
            }
            changed_any
        });

    let gate_start_tick = Arc::clone(&gate_start);
    let startup_tick: Arc<dyn Fn(&Path) + Send + Sync> = Arc::new(move |root: &Path| {
        let ctx = build_core_courier_ctx(
            root.to_path_buf(),
            &env_start,
            Arc::clone(&gate_start_tick),
            Arc::clone(&mirror_start),
            Arc::clone(&breaker_start),
        );
        recover_in_flight(&ctx);
    });

    spawn_project_loop(ProjectLoopConfig {
        loop_name: "delivery",
        tick_ms,
        max_concurrent: MAX_CONCURRENT_DELIVERY_PROJECTS,
        loop_runtime: deps.loop_runtime,
        shutdown_rx: deps.shutdown_rx,
        kick: Some(deps.kick),
        run_immediately: true,
        project_locks: Some(deps.project_locks),
        startup_prepare: Some(Box::new(move |init_roots: &[PathBuf]| {
            let init_roots = init_roots.to_vec();
            let herdr = Arc::clone(&herdr_start);
            let gate = Arc::clone(&gate_start);
            Box::pin(async move {
                sync_gate_aliases_and_rotating(&init_roots, &herdr, &gate).await;
            })
        })),
        startup_tick: Some(startup_tick),
        list_roots: move || registered_roots(&env_list, &repo_list),
        before_round: Box::new(move |roots: &[PathBuf]| {
            let roots = roots.to_vec();
            let herdr = Arc::clone(&herdr_round);
            let gate = Arc::clone(&gate_round);
            Box::pin(async move {
                sync_gate_aliases_and_rotating(&roots, &herdr, &gate).await;
            })
        }),
        tick_project: tick_fn,
        extra_wake_check: Some(extra_wake_check),
    })
}

/// Shared dependencies for `schedule` and `watchdog` loops.
pub struct LifecycleLoopDeps {
    pub env: HashMap<String, String>,
    pub repo_root: PathBuf,
    pub lifecycle: Arc<LifecycleService>,
    pub loop_runtime: Arc<LoopRuntimeState>,
    pub shutdown_rx: watch::Receiver<bool>,
}

/// Spawn the background schedule loop using the shared dispatcher.
pub fn spawn_schedule_loop(deps: LifecycleLoopDeps, run_startup_hooks: bool) -> JoinHandle<()> {
    let tick_ms = schedule_tick_interval_ms(&deps.env);
    let env_list = deps.env;
    let repo_list = deps.repo_root;
    let lc_start = Arc::clone(&deps.lifecycle);
    let lc_tick = deps.lifecycle;

    let startup_tick = run_startup_hooks.then(|| -> Arc<dyn Fn(&Path) + Send + Sync> {
        Arc::new(move |root: &Path| {
            let _ = lc_start.run_startup_hooks(root);
        })
    });

    spawn_project_loop(ProjectLoopConfig {
        loop_name: "schedule",
        tick_ms,
        max_concurrent: MAX_CONCURRENT_DELIVERY_PROJECTS,
        loop_runtime: deps.loop_runtime,
        shutdown_rx: deps.shutdown_rx,
        kick: None,
        run_immediately: false,
        project_locks: None,
        startup_prepare: None,
        startup_tick,
        list_roots: move || registered_roots(&env_list, &repo_list),
        before_round: Box::new(|_roots| Box::pin(async {})),
        tick_project: Arc::new(move |root: &Path| {
            if let Err(e) = lc_tick.tick_schedules(root, false) {
                tracing::warn!(project = %root.display(), error = %e, "schedule tick failed");
            }
        }),
        extra_wake_check: None,
    })
}

/// Spawn the background watchdog loop using the shared dispatcher.
pub fn spawn_watchdog_loop(deps: LifecycleLoopDeps) -> JoinHandle<()> {
    let seat_poll_ms = seat_runtime_poll_interval_ms(&deps.env);
    let (seat_env, seat_repo, seat_shutdown) = (deps.env.clone(), deps.repo_root.clone(), deps.shutdown_rx.clone());
    let watchdog_disabled = deps.env.get("CODINGHUB_DISABLE_WATCHDOG")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if !watchdog_disabled {
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_millis(seat_poll_ms));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut shut = seat_shutdown;
            let io: Arc<dyn codinghub_lifecycle::traits::TerminalIo> = Arc::new(crate::lifecycle_adapters::CoreTerminalIo::new(seat_env.clone()));
            loop {
                if *shut.borrow() { break; }
                tokio::select! {
                    _ = timer.tick() => {
                        if *shut.borrow() { break; }
                        let roots = registered_roots(&seat_env, &seat_repo);
                        let env_btree: std::collections::BTreeMap<String, String> = seat_env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                        let io = Arc::clone(&io);
                        let _ = tokio::task::spawn_blocking(move || for root in roots {
                            let opts = codinghub_lifecycle::seat_runtime::PollOptions { env: Some(env_btree.clone()), terminal_io: Some(Arc::clone(&io)), ..Default::default() };
                            if let Err(e) = poll_project_seat_runtime_if_changed(&root, &opts) {
                                tracing::debug!(project = %root.display(), error = %e, "seat runtime poll skipped");
                            }
                        }).await;
                    }
                    changed = shut.changed() => { if changed.is_err() || *shut.borrow() { break; } }
                }
            }
        });
    }
    boot_watchdog::spawn_boot_watchdog_loop(deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn registered_roots_empty_registry_never_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("projects.json");
        std::fs::write(&registry, r#"{"version":2,"projects":[]}"#).unwrap();
        let fallback = dir.path().join("proj");
        std::fs::create_dir_all(fallback.join("ledger")).unwrap();
        std::fs::write(fallback.join("ledger/roster.md"), "mode: M\n").unwrap();
        let mut env = HashMap::new();
        env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            registry.to_string_lossy().to_string(),
        );
        assert!(registered_roots(&env, &fallback).is_empty());
    }

    /// C1474: With max concurrency 4, all 6 projects must complete in one round
    /// (previously `try_acquire_owned` starved projects #5 and #6 forever).
    #[tokio::test]
    async fn six_projects_all_dispatch_without_starvation() {
        let roots: Vec<PathBuf> = (1..=6)
            .map(|i| PathBuf::from(format!("/tmp/ch185-c1474-p{i}")))
            .collect();
        let seen = Arc::new(Mutex::new(HashSet::new()));
        let locks: ProjectLocks = Arc::new(Mutex::new(HashMap::new()));
        let sem = Arc::new(Semaphore::new(4));
        let rt = Arc::new(LoopRuntimeState::new());
        let (_tx, rx) = watch::channel(false);
        let mut in_flight = JoinSet::new();

        let seen_c = Arc::clone(&seen);
        let tick = Arc::new(move |root: &Path| {
            std::thread::sleep(Duration::from_millis(60));
            seen_c.lock().unwrap().insert(root.to_path_buf());
        });

        dispatch_projects_non_starving("delivery", roots.clone(), &locks, &sem, &mut in_flight, &rt, &rx, tick);
        while in_flight.join_next().await.is_some() {}

        let done = seen.lock().unwrap();
        assert_eq!(done.len(), 6, "all 6 projects must be delivered, got: {:?}", *done);
        let by_proj = rt.last_run_by_project_json();
        assert_eq!(by_proj["delivery"].as_object().unwrap().len(), 6);
    }

    /// C1474: When 1 project stalls, the other 5 still complete promptly.
    #[tokio::test]
    async fn one_stalled_project_does_not_block_other_five() {
        let roots: Vec<PathBuf> = (1..=6)
            .map(|i| PathBuf::from(format!("/tmp/ch185-stall-p{i}")))
            .collect();
        let stalled_root = roots[0].clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let completed = Arc::new(Mutex::new(HashSet::new()));
        let completed_count = Arc::new(AtomicUsize::new(0));
        let locks: ProjectLocks = Arc::new(Mutex::new(HashMap::new()));
        let sem = Arc::new(Semaphore::new(4));
        let rt = Arc::new(LoopRuntimeState::new());
        let (_tx, rx) = watch::channel(false);
        let mut in_flight = JoinSet::new();

        let comp_c = Arc::clone(&completed);
        let cnt_c = Arc::clone(&completed_count);
        let stalled_c = stalled_root.clone();
        let rx_c = Arc::clone(&release_rx);
        let tick = Arc::new(move |root: &Path| {
            if root == stalled_c.as_path() {
                let _ = rx_c.lock().unwrap().recv_timeout(Duration::from_secs(5));
                return;
            }
            comp_c.lock().unwrap().insert(root.to_path_buf());
            cnt_c.fetch_add(1, Ordering::SeqCst);
        });

        dispatch_projects_non_starving("delivery", roots.clone(), &locks, &sem, &mut in_flight, &rt, &rx, tick);

        // Wait until the 5 healthy projects finish while project #1 is still stalled.
        tokio::time::timeout(Duration::from_secs(3), async {
            while completed_count.load(Ordering::SeqCst) < 5 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("other 5 projects must complete while 1 is stalled");

        let done = completed.lock().unwrap().clone();
        assert_eq!(done.len(), 5);
        assert!(!done.contains(&stalled_root));

        let _ = release_tx.send(());
        while in_flight.join_next().await.is_some() {}
    }

    #[test]
    fn interval_helpers_match_legacy_defaults_and_floors() {
        let empty = HashMap::new();
        assert_eq!(courier_tick_interval_ms(&empty), 3_000);
        assert_eq!(schedule_tick_interval_ms(&empty), 15_000);
        assert_eq!(watchdog_tick_interval_ms(&empty), 300_000);

        let mut env = HashMap::new();
        env.insert("CODINGHUB_MAIL_COURIER_TICK_MS".to_string(), "10".to_string());
        env.insert("CODINGHUB_SCHEDULE_TICK_MS".to_string(), "10".to_string());
        env.insert("CODINGHUB_WATCHDOG_INTERVAL_MS".to_string(), "10".to_string());
        assert_eq!(courier_tick_interval_ms(&env), 250);
        assert_eq!(schedule_tick_interval_ms(&env), 1_000);
        assert_eq!(watchdog_tick_interval_ms(&env), 250);
    }

    #[test]
    fn canonical_lock_key_deduplicates_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-proj");
        std::fs::create_dir_all(&real).unwrap();
        let link = tmp.path().join("link-proj");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let locks = new_project_locks();
        let a = lock_for_project(&locks, &real);
        let b = lock_for_project(&locks, &link);
        assert!(Arc::ptr_eq(&a, &b), "symlink and real path must share one mutex");
    }

    #[test]
    fn crash_restart_backoff_exponential_capped_at_60s() {
        assert_eq!(crash_restart_backoff_secs(0), 1);
        assert_eq!(crash_restart_backoff_secs(1), 2);
        assert_eq!(crash_restart_backoff_secs(2), 4);
        assert_eq!(crash_restart_backoff_secs(3), 8);
        assert_eq!(crash_restart_backoff_secs(4), 16);
        assert_eq!(crash_restart_backoff_secs(5), 32);
        assert_eq!(crash_restart_backoff_secs(6), 60);
        assert_eq!(crash_restart_backoff_secs(20), 60);
    }

    #[tokio::test]
    async fn blocking_work_retains_project_lock_after_outer_abort() {
        let locks = new_project_locks();
        let root = PathBuf::from("/tmp/ch185-c1483-lock-retain");
        let sem = Arc::new(Semaphore::new(4));
        let rt = Arc::new(LoopRuntimeState::new());
        let (_tx, rx) = watch::channel(false);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let release_rx = Arc::new(Mutex::new(release_rx));

        let mut in_flight = JoinSet::new();
        let tick = Arc::new(move |_p: &Path| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
        });
        dispatch_projects_non_starving(
            "delivery",
            vec![root.clone()],
            &locks,
            &sem,
            &mut in_flight,
            &rt,
            &rx,
            tick,
        );
        started_rx.await.unwrap();
        // Simulate outer loop crash / task abort while blocking work is still running.
        in_flight.abort_all();
        while in_flight.join_next().await.is_some() {}

        let plock = lock_for_project(&locks, &root);
        assert!(
            plock.try_lock().is_err(),
            "lock must remain held inside spawn_blocking after outer abort"
        );
        let _ = release_tx.send(());
        tokio::time::timeout(Duration::from_secs(3), async {
            while plock.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("lock must release once blocking work completes");
    }

    #[tokio::test]
    async fn startup_recovery_non_starving_when_one_project_stalls() {
        let roots: Vec<PathBuf> = (1..=6)
            .map(|i| PathBuf::from(format!("/tmp/ch185-c1483-start-p{i}")))
            .collect();
        let stalled = roots[0].clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let done = Arc::new(Mutex::new(HashSet::new()));
        let rt = Arc::new(LoopRuntimeState::new());
        let (shut_tx, shut_rx) = watch::channel(false);

        let done_c = Arc::clone(&done);
        let stalled_c = stalled.clone();
        let rx_c = Arc::clone(&release_rx);
        let startup_tick: StartupTickFn = Arc::new(move |root: &Path| {
            if root == stalled_c.as_path() {
                let _ = rx_c.lock().unwrap().recv_timeout(Duration::from_secs(5));
                return;
            }
            done_c.lock().unwrap().insert(root.to_path_buf());
        });

        let roots_list = roots.clone();
        let handle = spawn_project_loop(ProjectLoopConfig {
            loop_name: "delivery",
            tick_ms: 60_000,
            max_concurrent: 4,
            loop_runtime: rt,
            shutdown_rx: shut_rx,
            kick: None,
            run_immediately: false,
            project_locks: None,
            startup_prepare: None,
            startup_tick: Some(startup_tick),
            list_roots: move || roots_list.clone(),
            before_round: Box::new(|_| Box::pin(async {})),
            tick_project: Arc::new(|_p: &Path| {}),
            extra_wake_check: None,
        });

        tokio::time::timeout(Duration::from_secs(3), async {
            while done.lock().unwrap().len() < 5 {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("5 healthy projects must recover even when 1 startup project stalls");
        assert!(!done.lock().unwrap().contains(&stalled));

        let _ = release_tx.send(());
        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }

    #[test]
    fn in_flight_slow_visibility_warns_once_per_round() {
        let rt = LoopRuntimeState::new();
        let proj = PathBuf::from("/tmp/ch185-c1483-slow");
        rt.mark_project_started("delivery", &proj, now_ms() - 130_000);
        let errs = rt.errors_json();
        assert_eq!(errs["deliverySlow"], serde_json::json!(1));
        assert!(rt.in_flight_json()["delivery"][proj.to_string_lossy().as_ref()]["elapsedMs"].as_i64().unwrap() >= 130_000);
        check_and_warn_active_slow("delivery", &rt);
        // C1486 §4: Once recorded into `delivery_slow`, the still-active round must NOT be double-counted.
        assert_eq!(rt.errors_json()["deliverySlow"], serde_json::json!(1));
        assert!(
            !rt.mark_slow_warned_once("delivery", &proj),
            "second warn check in same round must return false"
        );
        rt.mark_project_finished("delivery", &proj);
        assert_eq!(rt.errors_json()["deliverySlow"], serde_json::json!(1));
        assert_eq!(rt.in_flight_json()["delivery"].as_object().unwrap().len(), 0);
    }

    #[test]
    fn to_core_seat_state_preserves_duplicate_live_fields() {
        let rec: SeatStateRecord = serde_json::from_value(serde_json::json!({
            "terminalLive": true,
            "state": "unknown",
            "reasons": [],
            "foregroundBusy": false,
            "mailDeliverable": false,
            "unknownReason": "duplicate_live_terminals:t1,t2",
            "herdrRecordIds": [],
            "watchArmed": false,
            "runningSubclis": 0,
            "runningNativeSubagents": 0,
            "runningBgCommands": 0,
            "unattributedPids": [],
            "stateSinceMs": 0,
            "updatedAtMs": 0,
            "probeTier": "primary",
            "needsDecision": false
        }))
        .expect("SeatStateRecord json");
        let cs = to_core_seat_state(&rec);
        assert_eq!(cs.mail_deliverable, Some(false));
        assert_eq!(cs.unknown_reason.as_deref(), Some("duplicate_live_terminals:t1,t2"));
        assert!(codinghub_mail::steps::identity::is_duplicate_live_terminals_state(Some(&cs)));
    }

    fn s4_write_roster(root: &Path, sup_native: &str) {
        let roster = format!("mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sess-leader | — | — | local | 在岗 | |\n| sup | supervisor | agy | t-sup | {sup_native} | — | — | local | 在岗 | |\n| remote | remote | claude | t-remote | sess-remote | — | — | external | 在岗 | |\n| subcli-helper | subcli | claude | t-sub | sess-sub | — | — | local | 在岗 | |\n");
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::write(root.join("ledger/roster.md"), roster).unwrap();
    }

    fn s4_opts(home: &Path, live: bool, now: &str) -> codinghub_lifecycle::seat_runtime::PollOptions {
        let mut env = std::collections::BTreeMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("HOME".to_string(), home.to_string_lossy().to_string());
        codinghub_lifecycle::seat_runtime::PollOptions {
            env: Some(env), home_dir: Some(home.to_path_buf()), now_iso: Some(now.to_string()),
            get_terminal: Some(Arc::new(move |_| Some(codinghub_lifecycle::watchdog::TerminalObservation {
                error: false, state: Some(if live { "live" } else { "dead" }.to_string()), ..Default::default()
            }))),
            read_screen: Some(Arc::new(|_| "auto · Orchestrator · Gemini Neon · medium · 1 task(s) · /tasks".to_string())),
            resolve_runtime: Some(Arc::new(|engine, _| codinghub_lifecycle::seat_runtime::FreshRuntime {
                model: Some(if engine == "agy" { "gemini-pro-orchestrator-neon" } else { "claude-opus-4-5" }.to_string()),
                effort: if engine == "agy" { None } else { Some("high".to_string()) },
            })),
            ..Default::default()
        }
    }

    #[test]
    fn s4_seat_runtime_poll_no_write_when_unchanged_preserve_and_invalidate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        s4_write_roster(&root, "sid-sup-1");
        assert!(poll_project_seat_runtime_if_changed(&root, &s4_opts(&home, true, "t1")).unwrap());
        let path = codinghub_lifecycle::seat_runtime::get_seat_runtime_path(&root);
        let content1 = std::fs::read_to_string(&path).unwrap();
        let mtime1 = std::fs::metadata(&path).unwrap().modified().unwrap();
        let members1 = codinghub_lifecycle::seat_runtime::read_seat_runtime_members(&root);
        assert!(members1.contains_key("leader") && members1.contains_key("sup"));
        assert!(!members1.contains_key("human") && !members1.contains_key("remote") && !members1.contains_key("subcli-helper"));
        assert_eq!(members1["sup"].extra.get("screenModel").and_then(Value::as_str), Some("gemini-pro-orchestrator-neon"));
        // unchanged (new now_iso but same model/native/screen) -> no file write
        std::thread::sleep(Duration::from_millis(30));
        assert!(!poll_project_seat_runtime_if_changed(&root, &s4_opts(&home, true, "t2")).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content1);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), mtime1);
        // dead terminal keeps old values and does not rewrite
        assert!(!poll_project_seat_runtime_if_changed(&root, &s4_opts(&home, false, "t3")).unwrap());
        let members3 = codinghub_lifecycle::seat_runtime::read_seat_runtime_members(&root);
        assert_eq!(members3["leader"].model.as_ref().and_then(|v| v.as_deref()), Some("claude-opus-4-5"));
        assert_eq!(members3["sup"].extra.get("screenModel").and_then(Value::as_str), Some("gemini-pro-orchestrator-neon"));
        // changed nativeId voids stale model/effort/screenModel
        s4_write_roster(&root, "sid-sup-2");
        assert!(poll_project_seat_runtime_if_changed(&root, &s4_opts(&home, false, "t4")).unwrap());
        let members4 = codinghub_lifecycle::seat_runtime::read_seat_runtime_members(&root);
        assert_eq!(members4["sup"].native_id.as_ref().and_then(|v| v.as_deref()), Some("sid-sup-2"));
        assert!(members4["sup"].model.as_ref().and_then(|v| v.as_deref()).is_none());
        assert!(members4["sup"].effort.as_ref().and_then(|v| v.as_deref()).is_none());
        assert!(!members4["sup"].extra.contains_key("screenModel"));
    }

    #[test]
    fn s4_seat_runtime_poll_interval_default_and_override() {
        assert_eq!(seat_runtime_poll_interval_ms(&HashMap::new()), 60_000);
        let mut env = HashMap::new();
        env.insert("CODINGHUB_SEAT_RUNTIME_POLL_MS".to_string(), "1234".to_string());
        assert_eq!(seat_runtime_poll_interval_ms(&env), 1234);
    }

    #[tokio::test]
    async fn i602_run_immediately_ticks_under_100ms_and_shuts_down_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let rt = Arc::new(LoopRuntimeState::new());
        let (shut_tx, shut_rx) = watch::channel(false);
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ticks_c = Arc::clone(&ticks);
        let root_c = root.clone();
        let started = std::time::Instant::now();
        let handle = spawn_project_loop(ProjectLoopConfig {
            loop_name: "watchdog",
            tick_ms: 300_000,
            max_concurrent: 1,
            loop_runtime: Arc::clone(&rt),
            shutdown_rx: shut_rx,
            kick: None,
            run_immediately: true,
            project_locks: None,
            startup_prepare: None,
            startup_tick: None,
            list_roots: move || vec![root_c.clone()],
            before_round: Box::new(|_: &[PathBuf]| Box::pin(async {})),
            tick_project: Arc::new(move |_: &Path| {
                ticks_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }),
            extra_wake_check: None,
        });
        while ticks.load(std::sync::atomic::Ordering::SeqCst) == 0
            && started.elapsed() < Duration::from_millis(100)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            ticks.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "first tick must run immediately (<100ms) even with tick_ms=300_000"
        );
        let _ = shut_tx.send(true);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("loop must shut down without hanging")
            .expect("join ok");
    }

}
