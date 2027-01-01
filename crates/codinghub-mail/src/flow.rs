//! `m1e`: 1:1 port of `scripts/mail/flow.mjs` — courier context assembly,
//! `run_courier_tick`, `deliver_system_now`, `recover_in_flight`, and `manual_send`.
//!
//! JS exports mirrored:
//! - `buildCourierCtx` → [`build_courier_ctx`] / [`CourierCtx`]
//! - `resolveEngineRetryMs` → [`resolve_engine_retry_ms`]
//! - `probeRecipientIdle` → [`probe_recipient_idle`]
//! - `HOUSEKEEPING_INTERVAL_MS` → [`HOUSEKEEPING_INTERVAL_MS`]
//! - `resetHousekeepingThrottle` → [`reset_housekeeping_throttle`]
//! - `runCourierTick` → [`run_courier_tick`]
//! - `deliverSystemNow` → [`deliver_system_now`]
//! - `recoverInFlight` → [`recover_in_flight`]
//! - `manualSend` → [`manual_send`]

use crate::channel::{ChannelContext, HcHook, PayloadKind};
use crate::channels::pty::{GateSetPhaseFn, M1bPaneLockBackend, MailRuntimeHooks, PaneLockSession};
use crate::config::{load_engine_mail_config, EngineMailConfig};
use crate::constants::{
    agent_absent_notify_ms, append_hold_log_once, letter_marker, mark_letters_notified,
    mark_letters_notified_with_ladder, next_notification_id,
    notification_marker, now_epoch_ms, pane_term, record_notify_trail,
    record_notify_trail_with_attempts, sanitize_reason_code, stuck_timings, transition_queued,
    MarkNotifiedOpts, MAIL_STUCK_OSC_ID, RETRY_INTERVAL_ENV, RETRY_INTERVAL_MS, STUCK_SENDING_MS,
};
use crate::hc::HcResult;
use crate::input::lib::{action_copy, get_input_spec, is_placeholder};
use crate::input_row::matches_fold_markers;
use crate::mail::{
    append_mail_log, apply_hold, enqueue_mail, expire_and_notify, list_mail_roles, list_queue,
    read_mail, sweep_delivered, EnqueueMailRequest, LogFields,
};
use crate::pty_lock::{HcRunner, PasteOpts, PasteOutcome};
use crate::steps::confirm::{
    advance_stuck_letters_with_osc, attempt_due, compose_notify_text_with_env,
    default_mail_stuck_reminder, finalize_mail_stuck_osc_write, is_urgent_letter,
    notification_window, notification_window_needs_idle, notify_agent_absent_holds, AdvanceStuckOutcome, NotificationLane,
    NotificationWindowOpts, NotificationWindowResult, OscWriteRequest, OscWriteResult,
    ReminderOutcome, ReminderRequest,
};
use crate::steps::dispatch::{
    default_channel_registry, engine_requires_gate_screen, resolve_engine_mail_channels,
    run_unified_delivery_rounds, settle_queued_dead, AttemptOutcome, RegisteredChannel,
    UnifiedLockHooks, UnifiedRoundsOpts,
};
use crate::steps::identity::{
    check_formal_seat_engine, check_gate, detect_live_pane_engine, is_confirmed_idle_status, is_rotate_system_letter,
    is_terminal_circuit_open, make_circuit_open_fn, prune_expired_breakers, run_hc_async,
    safe_get_async, CheckGateOpts, GateOutcome, GetSeatStateFn, HcExecFn, IdentityCtx, LogFn,
    NowFn, RotatingStateLookupFn, TerminalBreakerStore,
};
use crate::steps::lock::{
    clear_ttl_label, deliver_lock_owner_alive, read_deliver_lock, release_pty_lock_labels,
    set_mail_phase_labels,
};
use crate::steps::unread_ladder::{
    is_letter_remind_due, is_letter_remind_saturated, is_letter_unread_escalated, ladder_timings,
    pre_remind_guard, NotifyMarkMode,
};
use crate::steps::screen::{
    clear_input, history_marker_outside_screen, make_input_deps, paste_draft_verified,
    read_history, read_plain_text, read_screen_pair, stable_text, ScreenTransport,
};
use crate::steps::slash_probe::{
    probe_slash_empty_box, RealSlashDeps, SlashMember, SlashProbeOpts,
};
use crate::steps::stash::{
    delete_stash_files, emergency_restore, letter_belongs_to_pane, list_stashes, read_stash,
    resolve_pane_address, restore_manual_clear_stash, stash_draft, stash_engine, stash_pane_term,
    sweep_stashes, update_stash_meta, MailLogSink, RealStashDeps, RosterTermEngineFn,
    RotatingStateFn, SawTypedInputFn, StashLogFields, SweepResult,
};
use codinghub_engines::load_raw_engines_json;
use codinghub_project::roster::{
    find_project_root, is_member_paused, parse_roster, FindProjectRootOptions, RosterMember,
};
use codinghub_project::rotate_overlimit::{
    clear_rotate_overlimit_seat, is_rotate_passable_letter, is_seat_hold_active_for_rotate_with_env,
    read_rotate_overlimit_state,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/flow.mjs";

/// I-337: per-project housekeeping throttle interval (60s) for `expire_and_notify`
/// and `sweep_delivered`.
pub const HOUSEKEEPING_INTERVAL_MS: i64 = 60_000;

static LAST_HOUSEKEEPING_BY_ROOT: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();

fn housekeeping_map() -> &'static Mutex<HashMap<String, i64>> {
    LAST_HOUSEKEEPING_BY_ROOT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Resets the per-project housekeeping throttle (`None` clears all roots).
pub fn reset_housekeeping_throttle(root: Option<&Path>) {
    let mut g = housekeeping_map().lock().unwrap_or_else(|e| e.into_inner());
    match root {
        None => g.clear(),
        Some(r) => {
            g.remove(&r.to_string_lossy().into_owned());
        }
    }
}

/// Injectable sleep callback (ms).
pub type SleepFn = Arc<dyn Fn(u64) + Send + Sync>;
/// Injectable stuck-letter reminder callback.
pub type MailStuckRemindFn = Arc<dyn Fn(&ReminderRequest) -> ReminderOutcome + Send + Sync>;
/// Injectable per-engine mail config override.
pub type MailSpecOverrideFn = Arc<dyn Fn(&str) -> Option<EngineMailConfig> + Send + Sync>;
/// Injectable paste-no-enter primitive (`(term, text) -> PasteOutcome`).
pub type PasteFn = Arc<dyn Fn(&str, &str) -> PasteOutcome + Send + Sync>;

/// Courier execution context (mirrors `buildCourierCtx` in `scripts/mail/flow.mjs`).
///
/// Intentionally implements NO `Default`: core-supplied runtime hooks
/// (`get_seat_state`, `saw_typed_input`, `gate_set_phase`, `rotating_state_safe`)
/// are required fields so foreground-busy gating, typing detection, gate phases,
/// and rotation guards can never silently degrade to constant-false no-ops
/// (`C1451` §二.1, contract erratum 24).
#[derive(Clone)]
pub struct CourierCtx {
    pub root: Option<PathBuf>,
    pub project_root: Option<PathBuf>,
    pub hc: Option<HcExecFn>,
    pub hc_timeout_ms: Option<u64>,
    pub hc_write_timeout_ms: Option<u64>,
    pub log: Option<LogFn>,
    pub breaker: Option<Arc<Mutex<TerminalBreakerStore>>>,
    pub paste: Option<PasteFn>,
    pub now: Option<NowFn>,
    pub sleep: Option<SleepFn>,
    pub mail_stuck_remind: Option<MailStuckRemindFn>,
    pub channel_registry: Option<Arc<BTreeMap<String, RegisteredChannel>>>,
    pub mail_spec_override: Option<MailSpecOverrideFn>,
    /// Required core seat-state hook (`foregroundBusy` / `offline` / `blocked`).
    pub get_seat_state: GetSeatStateFn,
    /// Required human-typing hook used by stash/PTY delivery.
    pub saw_typed_input: SawTypedInputFn,
    /// Required gate-phase hook (`preview` / `locked` / `manual_clear` / `""`).
    pub gate_set_phase: GateSetPhaseFn,
    /// Required rotating-state lookup (`codinghub.lifecycle` + `.rotate.lock`).
    pub rotating_state_safe: RotatingStateLookupFn,
    pub env: HashMap<String, String>,
}

/// Options for [`build_courier_ctx`]. Intentionally implements NO `Default`
/// so callers must explicitly wire required runtime hooks (`C1451` §二.1).
#[derive(Clone)]
pub struct CourierCtxOpts {
    pub root: Option<PathBuf>,
    pub hc: Option<HcExecFn>,
    pub hc_timeout_ms: Option<u64>,
    pub hc_write_timeout_ms: Option<u64>,
    pub log: Option<LogFn>,
    pub breaker: Option<Arc<Mutex<TerminalBreakerStore>>>,
    pub paste: Option<PasteFn>,
    pub now: Option<NowFn>,
    pub sleep: Option<SleepFn>,
    pub mail_stuck_remind: Option<MailStuckRemindFn>,
    pub channel_registry: Option<Arc<BTreeMap<String, RegisteredChannel>>>,
    pub mail_spec_override: Option<MailSpecOverrideFn>,
    pub get_seat_state: GetSeatStateFn,
    pub saw_typed_input: SawTypedInputFn,
    pub gate_set_phase: GateSetPhaseFn,
    pub rotating_state_safe: RotatingStateLookupFn,
    pub env: Option<HashMap<String, String>>,
}

/// Assembles a [`CourierCtx`] with explicit required runtime hooks (no process-global `GateDeps`).
pub fn build_courier_ctx(opts: CourierCtxOpts) -> CourierCtx {
    let resolved_root = opts
        .root
        .or_else(|| find_project_root(None, &FindProjectRootOptions::default()));
    let env = opts
        .env
        .unwrap_or_else(|| std::env::vars().collect::<HashMap<String, String>>());
    CourierCtx {
        root: resolved_root.clone(),
        project_root: resolved_root,
        hc: opts.hc,
        hc_timeout_ms: opts.hc_timeout_ms,
        hc_write_timeout_ms: opts.hc_write_timeout_ms,
        log: opts.log,
        breaker: opts.breaker,
        paste: opts.paste,
        now: opts.now,
        sleep: opts.sleep,
        mail_stuck_remind: opts.mail_stuck_remind,
        channel_registry: opts.channel_registry,
        mail_spec_override: opts.mail_spec_override,
        get_seat_state: opts.get_seat_state,
        saw_typed_input: opts.saw_typed_input,
        gate_set_phase: opts.gate_set_phase,
        rotating_state_safe: opts.rotating_state_safe,
        env,
    }
}

/// Adapter bridging `CourierCtx` / `IdentityCtx` to `m1b`'s `ScreenTransport` and `HcRunner`.
struct CourierScreenTransport {
    id_ctx: IdentityCtx,
    paste: Option<PasteFn>,
    sleep: Option<SleepFn>,
}

impl ScreenTransport for CourierScreenTransport {
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        run_hc_async(&self.id_ctx, args, timeout_ms).result
    }
    fn is_circuit_open(&self, term: &str) -> bool {
        is_terminal_circuit_open(&self.id_ctx, term)
    }
    fn sleep_ms(&self, ms: u64) {
        if let Some(ref f) = self.sleep {
            f(ms);
        } else if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }
    fn now_ms(&self) -> i64 {
        self.id_ctx.now_ms()
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        if let Some(ref f) = self.paste {
            f(term, text)
        } else {
            crate::pty_lock::paste_text_no_enter_sync(term, text, &PasteOpts::default())
        }
    }
}

impl HcRunner for CourierScreenTransport {
    fn hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        if args.first().map(String::as_str) == Some("paste-no-enter")
            && args.len() >= 3
            && (self.paste.is_some() || self.id_ctx.hc.is_none())
        {
            let out = self.paste_no_enter(&args[1], &args[2]);
            return if out.ok {
                HcResult {
                    status: 0,
                    out: String::new(),
                    err: String::new(),
                    error: None,
                }
            } else {
                let detail = out
                    .error
                    .or(out.reason)
                    .unwrap_or_else(|| "paste_failed".to_string());
                HcResult {
                    status: 1,
                    out: String::new(),
                    err: detail.clone(),
                    error: Some(detail),
                }
            };
        }
        run_hc_async(&self.id_ctx, args, timeout_ms).result
    }
}

impl CourierCtx {
    pub fn now_ms(&self) -> i64 {
        self.now
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(now_epoch_ms)
    }

    pub fn sleep_ms(&self, ms: u64) {
        if let Some(ref f) = self.sleep {
            f(ms);
        } else if ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(ms));
        }
    }

    pub fn env_btree(&self) -> BTreeMap<String, String> {
        self.env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn identity_ctx(&self) -> IdentityCtx {
        let paste = self.paste.clone();
        let sleep = self.sleep.clone();
        IdentityCtx {
            root: self.root.clone(),
            hc: self.hc.clone(),
            hc_timeout_ms: self.hc_timeout_ms,
            hc_write_timeout_ms: self.hc_write_timeout_ms,
            breaker: self.breaker.clone(),
            now: self.now.clone(),
            log: self.log.clone(),
            get_seat_state: Arc::clone(&self.get_seat_state),
            rotating_state_safe: Arc::clone(&self.rotating_state_safe),
            is_member_paused: Arc::new(|root, member| is_member_paused(Some(root), member)),
            read_screen_pair: Arc::new(move |id_ctx, term, engine| {
                let transport = CourierScreenTransport {
                    id_ctx: id_ctx.clone(),
                    paste: paste.clone(),
                    sleep: sleep.clone(),
                };
                read_screen_pair(&transport, term, engine)
            }),
            env: self.env.clone(),
        }
    }

    fn screen_transport(&self) -> Arc<CourierScreenTransport> {
        Arc::new(CourierScreenTransport {
            id_ctx: self.identity_ctx(),
            paste: self.paste.clone(),
            sleep: self.sleep.clone(),
        })
    }

    /// Wires `m1d`'s [`MailRuntimeHooks`] using real `m1a` + `m1e` callbacks
    /// and the caller-supplied required hooks (no constant-false fallbacks).
    pub fn runtime_hooks(&self) -> MailRuntimeHooks {
        let id_ctx = self.identity_ctx();
        let circuit_open = make_circuit_open_fn(&id_ctx);
        let rotating_state: RotatingStateFn = Arc::clone(&self.rotating_state_safe);
        let saw_typed_input: SawTypedInputFn = Arc::clone(&self.saw_typed_input);
        let roster_term_engine: RosterTermEngineFn = Arc::new(|root: &Path, role: &str| {
            let roster = parse_roster(root).ok()?;
            let m = roster.members.into_iter().find(|m| m.role == role)?;
            let term = m.hc_term.filter(|t| !t.trim().is_empty() && t != "—");
            Some((term, m.engine.unwrap_or_default()))
        });
        let log_sink: MailLogSink =
            Arc::new(|root: &Path, role: &str, event: &str, f: &StashLogFields| {
                let _ = append_mail_log(
                    root,
                    role,
                    event,
                    LogFields {
                        from: &f.from,
                        to: &f.to,
                        id: &f.id,
                        reason: &f.reason,
                        now: None,
                        extra: "",
                    },
                    None,
                );
            });
        let gate_set_phase: GateSetPhaseFn = Arc::clone(&self.gate_set_phase);
        MailRuntimeHooks::new(
            circuit_open,
            rotating_state,
            saw_typed_input,
            roster_term_engine,
            log_sink,
            gate_set_phase,
        )
    }

    fn stash_deps(&self) -> RealStashDeps {
        let screen: Arc<dyn ScreenTransport> = self.screen_transport();
        self.runtime_hooks().stash_deps(screen)
    }

    fn registry(&self) -> Arc<BTreeMap<String, RegisteredChannel>> {
        if let Some(ref reg) = self.channel_registry {
            return Arc::clone(reg);
        }
        Arc::new(default_channel_registry(self.runtime_hooks()))
    }

    fn mail_spec_for(&self, engine: &str) -> EngineMailConfig {
        if let Some(ref f) = self.mail_spec_override
            && let Some(spec) = f(engine)
        {
            return spec;
        }
        load_engine_mail_config(engine, None).unwrap_or_default()
    }
}

/// Production tick retry interval:
/// 1) `MAIL_RETRY_INTERVAL_MS` env override if positive;
/// 2) `ctx.mail_spec_override` or `load_engine_mail_config(engine).retry_wait_ms`;
/// 3) `RETRY_INTERVAL_MS` (30s).
pub fn resolve_engine_retry_ms(ctx: &CourierCtx, engine: &str) -> u64 {
    if let Some(raw) = ctx.env.get(RETRY_INTERVAL_ENV)
        && let Ok(n) = raw.trim().parse::<f64>()
        && n.is_finite()
        && n > 0.0
    {
        return n as u64;
    }
    let spec = ctx.mail_spec_for(engine);
    if spec.retry_wait_ms > 0 {
        return spec.retry_wait_ms;
    }
    RETRY_INTERVAL_MS
}

/// Result of [`probe_recipient_idle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IdleProbeResult {
    pub idle: Option<bool>,
    pub source: String,
    pub channel: Option<String>,
    pub engine: String,
}

/// Default total idle probe timeout across all channels (3s, `C1469` §二.3).
pub const DEFAULT_IDLE_PROBE_TIMEOUT_MS: u64 = 3_000;

fn engine_idle_probe_timeout_ms(engine: &str) -> Option<u64> {
    if engine.trim().is_empty() {
        return None;
    }
    let Ok((raw, _)) = load_raw_engines_json(None, None, None) else {
        return None;
    };
    raw.get("engines")
        .and_then(|e| e.get(engine))
        .and_then(|e| e.get("mail"))
        .and_then(|m| m.get("idleProbeTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
}

fn idle_probe_timeout_ms(env: &HashMap<String, String>, engine: &str) -> u64 {
    if let Some(raw) = env.get("MAIL_IDLE_PROBE_TIMEOUT_MS")
        && let Ok(n) = raw.trim().parse::<u64>()
        && n > 0
    {
        return n;
    }
    if let Some(spec_ms) = engine_idle_probe_timeout_ms(engine) {
        return spec_ms;
    }
    DEFAULT_IDLE_PROBE_TIMEOUT_MS
}

fn read_last_agent_ev_from_jsonl(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ev = v
            .get("ev")
            .and_then(Value::as_str)
            .or_else(|| v.get("event").and_then(Value::as_str));
        if matches!(ev, Some("agent_start") | Some("agent_end")) {
            return ev.map(str::to_string);
        }
    }
    None
}

/// Returns `true` ONLY when a channel that returned `Some(false)` from `idle()`
/// is genuinely "not loaded" or has "no self-report" (`C1469` §二.3).
/// Invalid params, unknown state, and stale heartbeat (`watch_heartbeat_stale`)
/// MUST return `false` so they are treated as **busy** (never skipped to next channel).
fn channel_should_continue_idle_probe(name: &str, ch_ctx: &ChannelContext, now_ms: i64) -> bool {
    match name {
        "ext-inbox" => {
            if crate::channels::ext_inbox::ExtInboxParams::from_params(&ch_ctx.params).is_err() {
                return false;
            }
            let Ok(st) = crate::channels::ext_inbox::resolve_state(ch_ctx, &ch_ctx.params) else {
                return false;
            };
            let state_val = fs::read_to_string(&st.paths.state_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            let pid = state_val
                .as_ref()
                .and_then(|v| v.get("pid").and_then(Value::as_i64))
                .filter(|&p| p > 0);
            let loaded = pid.is_some_and(crate::channels::watch::pid_alive_default);
            // Only continue when ext-inbox is not loaded; if loaded and returned
            // false (busy or unknown state), treat as busy.
            !loaded
        }
        "watch" => {
            let Ok(p) = crate::channels::watch::WatchParams::from_params(&ch_ctx.params) else {
                return false;
            };
            let Ok(st) = crate::channels::watch::resolve_state(ch_ctx, &ch_ctx.params) else {
                return false;
            };
            let state_val = fs::read_to_string(&st.paths.state_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
            let pid = state_val
                .as_ref()
                .and_then(|v| v.get("pid").and_then(Value::as_i64))
                .filter(|&p| p > 0);
            let loaded = pid.is_some_and(crate::channels::watch::pid_alive_default);
            if !loaded {
                return true; // watch not loaded -> continue to next channel
            }
            // Loaded: check heartbeat staleness (`watch_heartbeat_stale` -> busy!).
            // Recognizes numeric epoch ms and ISO-8601 strings across `heartbeatAt`,
            // `heartbeat`, and `updatedAt` (matching `watch.rs` and `watch-once.mjs:228`).
            let hb = state_val
                .as_ref()
                .and_then(|v| {
                    v.get("heartbeatAt")
                        .or_else(|| v.get("heartbeat"))
                        .or_else(|| v.get("updatedAt"))
                })
                .and_then(crate::channels::watch::to_epoch_ms);
            match hb {
                None => return false,
                Some(ts) if now_ms - ts > p.heartbeat_stale_ms as i64 => return false,
                Some(_) => {}
            }
            // If idle.json exists or ext_log has any agent event, treat as busy/unknown (not no-report).
            if st.paths.idle_path.exists() {
                return false;
            }
            if read_last_agent_ev_from_jsonl(&st.paths.ext_log_path).is_some() {
                return false;
            }
            true
        }
        _ => false,
    }
}

/// C1029/C1032 recipient idle probe (`C1451` §二.6 + `C1469` §二.3):
/// 1) Queries resolved configured channels' `idle(&ctx)` in priority order, sharing a
///    SINGLE total timeout across all channels (env `MAIL_IDLE_PROBE_TIMEOUT_MS` >
///    `mailSpec.idleProbeTimeoutMs` > 3000ms);
/// 2) Continues to the next channel ONLY on "not loaded" or "no self-report" (invalid
///    params, unknown state, and stale heartbeat are treated as busy);
/// 3) On total timeout, returns `idle: None` immediately without falling back to `hc_status`;
/// 4) Otherwise falls back to `hc get` status (`is_confirmed_idle_status`) when channels
///    do not report a definitive boolean.
pub fn probe_recipient_idle(
    ctx: &CourierCtx,
    member: &RosterMember,
    engine_override: Option<&str>,
    term_override: Option<&str>,
) -> IdleProbeResult {
    let engine = engine_override
        .filter(|s| !s.is_empty())
        .or(member.engine.as_deref())
        .unwrap_or("")
        .to_string();
    let spec = ctx.mail_spec_for(&engine);
    if spec.channels.is_empty() {
        return IdleProbeResult {
            idle: None,
            source: "unconfigured".to_string(),
            channel: None,
            engine,
        };
    }
    let term = term_override
        .filter(|s| !s.is_empty())
        .or(member.hc_term.as_deref())
        .unwrap_or("");
    let reg = ctx.registry();
    let resolved = resolve_engine_mail_channels(&spec, &reg);
    let total_timeout = Duration::from_millis(idle_probe_timeout_ms(&ctx.env, &engine));
    let deadline = Instant::now() + total_timeout;
    let now_ms = ctx.now_ms();
    let mut base_ctx = ChannelContext::new(engine.clone(), PayloadKind::MailNotify, "");
    base_ctx.project_root = ctx.project_root.clone().or_else(|| ctx.root.clone());
    base_ctx.cwd = base_ctx.project_root.clone();
    base_ctx.home_dir = ctx
        .env
        .get("HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from));
    base_ctx.role = Some(member.role.clone());
    base_ctx.seat = Some(member.role.clone());
    base_ctx.terminal = if term.is_empty() || term == "—" {
        None
    } else {
        Some(term.to_string())
    };
    base_ctx.native_id = member.native_id.clone();
    base_ctx.env = ctx.env_btree();
    base_ctx.hc_runner = Some(HcHook(ctx.screen_transport()));

    for entry in resolved {
        let Some(plugin) = entry.channel else {
            continue;
        };
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return IdleProbeResult {
                idle: None,
                source: "timeout".to_string(),
                channel: None,
                engine,
            };
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut ch_ctx = base_ctx.clone();
        ch_ctx.params = entry.params;
        ch_ctx.cancel = Some(Arc::clone(&cancel));
        ch_ctx.deadline = Some(deadline);
        let plugin_for_thread = Arc::clone(&plugin);
        let ctx_for_thread = ch_ctx.clone();
        let (tx, rx) = mpsc::channel();
        let _ = std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                plugin_for_thread.idle(&ctx_for_thread)
            }))
            .ok()
            .flatten();
            let _ = tx.send(res);
        });
        match rx.recv_timeout(rem) {
            Ok(Some(idle)) => {
                if !idle && channel_should_continue_idle_probe(&entry.name, &ch_ctx, now_ms) {
                    continue;
                }
                return IdleProbeResult {
                    idle: Some(idle),
                    source: "channel".to_string(),
                    channel: Some(entry.name),
                    engine,
                };
            }
            Ok(None) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                cancel.store(true, Ordering::SeqCst);
                return IdleProbeResult {
                    idle: None,
                    source: "timeout".to_string(),
                    channel: None,
                    engine,
                };
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => continue,
        }
    }
    if Instant::now() >= deadline {
        return IdleProbeResult {
            idle: None,
            source: "timeout".to_string(),
            channel: None,
            engine,
        };
    }
    if !term.is_empty() && term != "—" {
        let id_ctx = ctx.identity_ctx();
        if let Some(g) = safe_get_async(&id_ctx, term).as_ok()
            && g.terminal.state.as_deref() == Some("live")
        {
            if is_confirmed_idle_status(Some(g)) {
                return IdleProbeResult {
                    idle: Some(true),
                    source: "hc_status".to_string(),
                    channel: None,
                    engine,
                };
            }
            let st = g
                .terminal
                .status
                .as_ref()
                .and_then(|s| s.get("state"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !st.is_empty() && !matches!(st, "idle" | "done") {
                return IdleProbeResult {
                    idle: Some(false),
                    source: "hc_status".to_string(),
                    channel: None,
                    engine,
                };
            }
        }
    }
    IdleProbeResult {
        idle: None,
        source: "unknown".to_string(),
        channel: None,
        engine,
    }
}

fn note_transient_hold(
    root: &Path,
    role: &str,
    id: &str,
    reason: &str,
    from: &str,
    env: &HashMap<String, String>,
) {
    let Some(rec) = read_mail(root, role, id) else {
        return;
    };
    if rec.get("holdReason").and_then(Value::as_str) == Some("awaiting_rotate")
        && reason != "awaiting_rotate"
    {
        let cur_native = parse_roster(root)
            .ok()
            .and_then(|r| r.members.into_iter().find(|m| m.role == role))
            .and_then(|m| m.native_id);
        if is_seat_hold_active_for_rotate_with_env(
            root,
            role,
            cur_native.as_deref(),
            env,
            true,
        ) {
            return;
        }
    }
    if rec.get("holdReason").and_then(Value::as_str) == Some(reason)
        && rec.get("state").and_then(Value::as_str) == Some("queued")
    {
        return;
    }
    let mut patch = Map::new();
    patch.insert("state".into(), Value::String("queued".into()));
    patch.insert("holdReason".into(), Value::String(reason.into()));
    if transition_queued(root, role, id, patch, None).is_some() {
        append_hold_log_once(root, role, id, reason, from);
    }
}

/// Per-role outcome item in [`CourierTickOutcome`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleTickResult {
    pub role: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(default)]
    pub notified: Vec<String>,
    #[serde(default)]
    pub count: usize,
    #[serde(default)]
    pub held_rotating: usize,
    #[serde(default)]
    pub left_queued: usize,
}

/// Output of [`recover_in_flight`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub notified: Vec<String>,
    pub requeued: Vec<String>,
    pub restored: Vec<String>,
    pub carded: Vec<String>,
    pub placeholder_dropped: Vec<String>,
    pub labels_cleared: usize,
}

/// Output of [`run_courier_tick`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CourierTickOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    pub roles: Vec<RoleTickResult>,
    pub recovery: RecoveryOutcome,
    pub swept_deleted: usize,
    pub expired: Option<(usize, usize, usize)>,
    pub stuck: Option<AdvanceStuckOutcome>,
}

fn is_deliverable_queued_letter(l: &Value, allow_manual_clear: bool) -> bool {
    if is_letter_unread_escalated(l) { return false; }
    let st = l.get("state").and_then(Value::as_str).unwrap_or("");
    if matches!(
        st,
        "claimed" | "sending" | "escalated" | "delivered" | "dead"
    ) {
        return false;
    }
    if l.get("readAt").and_then(Value::as_i64).unwrap_or(0) > 0 {
        return false;
    }
    if l.get("claimedAt").and_then(Value::as_i64).unwrap_or(0) > 0 {
        return false;
    }
    let hr = l.get("holdReason").and_then(Value::as_str).unwrap_or("");
    if allow_manual_clear {
        !matches!(hr, "system_notify_manual" | "system_notify_failed")
    } else {
        !matches!(
            hr,
            "manual_clear" | "system_notify_manual" | "system_notify_failed"
        )
    }
}

#[derive(Default)]
struct DeliverViaOpts<'a> {
    allow_manual_clear: bool,
    gate_status: Option<&'a Value>,
    already_locked: bool,
    /// Timestamp this caller itself wrote to `lastNotifyAttemptAt` before
    /// entering `deliver_via_channels_with_opts` (e.g. via `AttemptInFlightGuard`),
    /// so lock-recheck distinguishes our own stamp from another concurrent path.
    own_attempt_at: Option<i64>,
    notify_mode: NotifyMarkMode,
}

fn is_uncertain_hold_reason(reason: &str) -> bool {
    reason == "submit_uncertain"
        || reason.starts_with("cancel_scrub_")
        || reason.starts_with("paste_scrub_")
        || reason.starts_with("submit_scrub_")
}

/// Snapshot of notification timestamps captured when a letter was picked, used
/// by [`recheck_letter_under_lock`] (`C1509` #1) so quiet-period re-reminders
/// still proceed while concurrent deliveries that raced ahead are skipped.
#[derive(Debug, Clone, Copy, Default)]
struct PickedLetterSnapshot {
    notified_at: i64,
    last_notify_attempt_at: i64,
}

fn letter_notify_snapshot(l: &Value) -> PickedLetterSnapshot {
    PickedLetterSnapshot {
        notified_at: l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0),
        last_notify_attempt_at: l
            .get("lastNotifyAttemptAt")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    }
}

/// Classification of a queued letter when re-read under the delivery lock (`C1502` #3 + `C1509` #1).
enum LetterLockRecheck {
    Deliverable,
    AlreadyNotified { via: Option<String> },
    AlreadyUncertain { reason: String },
    NotDeliverable,
}

fn recheck_letter_under_lock(
    l: &Value,
    picked: PickedLetterSnapshot,
    own_attempt_at: Option<i64>,
    now_ms: i64,
    retry_ms: u64,
    allow_manual_clear: bool,
) -> LetterLockRecheck {
    let st = l.get("state").and_then(Value::as_str).unwrap_or("");
    if matches!(st, "dead" | "escalated" | "claimed" | "sending") {
        return LetterLockRecheck::NotDeliverable;
    }
    let live_notified = l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0);
    if st == "delivered"
        || l.get("readAt").and_then(Value::as_i64).unwrap_or(0) > 0
        || (live_notified > 0
            && (live_notified != picked.notified_at
                || now_ms - live_notified < retry_ms as i64))
    {
        let via = l
            .get("notifyVia")
            .and_then(Value::as_str)
            .map(str::to_string);
        return LetterLockRecheck::AlreadyNotified { via };
    }
    if l.get("claimedAt").and_then(Value::as_i64).unwrap_or(0) > 0 {
        return LetterLockRecheck::NotDeliverable;
    }
    let hr = l.get("holdReason").and_then(Value::as_str).unwrap_or("");
    let live_last_attempt = l
        .get("lastNotifyAttemptAt")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if is_uncertain_hold_reason(hr) {
        let last = if live_last_attempt > 0 {
            live_last_attempt
        } else {
            l.get("holdSince").and_then(Value::as_i64).unwrap_or(0)
        };
        if last > 0 && now_ms - last < retry_ms as i64 {
            return LetterLockRecheck::AlreadyUncertain {
                reason: hr.to_string(),
            };
        }
    }
    if live_last_attempt > 0
        && live_last_attempt != picked.last_notify_attempt_at
        && Some(live_last_attempt) != own_attempt_at
        && now_ms - live_last_attempt < retry_ms as i64
    {
        let reason = if !hr.is_empty() {
            hr.to_string()
        } else {
            "retry_wait".to_string()
        };
        return LetterLockRecheck::AlreadyUncertain { reason };
    }
    if is_deliverable_queued_letter(l, allow_manual_clear) {
        LetterLockRecheck::Deliverable
    } else {
        LetterLockRecheck::NotDeliverable
    }
}

fn deliver_via_channels_with_opts(
    ctx: &CourierCtx,
    root: &Path,
    member: &RosterMember,
    letters: &[Value],
    deliver_opts: DeliverViaOpts<'_>,
) -> RoleTickResult {
    let role = &member.role;
    let engine = member.engine.as_deref().unwrap_or("");
    let term = member.hc_term.as_deref().unwrap_or("");

    let mut picked_snapshots: HashMap<String, PickedLetterSnapshot> = HashMap::new();
    for l in letters {
        if let Some(id) = l.get("id").and_then(Value::as_str) {
            picked_snapshots.insert(id.to_string(), letter_notify_snapshot(l));
        }
    }
    let requested_ids: HashSet<String> = picked_snapshots.keys().cloned().collect();
    if requested_ids.is_empty() {
        return RoleTickResult {
            role: role.clone(),
            outcome: "empty".to_string(),
            ..Default::default()
        };
    }

    let transport = ctx.screen_transport();
    let id_ctx = ctx.identity_ctx();
    let system_only = letters
        .iter()
        .all(|l| l.get("system").and_then(Value::as_bool) == Some(true));

    // C1502 #3: Acquire the delivery + PTY lock BEFORE re-reading the letters so
    // any concurrent courier/system/manual delivery that completed (notified or
    // uncertain) while we waited is observed cleanly under the lock and never
    // triggers a duplicate Enter.
    let already_locked = deliver_opts.already_locked;
    let lock_backend = M1bPaneLockBackend::new(ctx.runtime_hooks());
    let lock_session: RefCell<Option<PaneLockSession<'_, M1bPaneLockBackend>>> =
        RefCell::new(None);
    let lock_reason = format!("mail:{role}");
    let mut lock_ctx = ChannelContext::new(engine, PayloadKind::MailNotify, "");
    lock_ctx.project_root = ctx.project_root.clone().or_else(|| ctx.root.clone());
    lock_ctx.cwd = lock_ctx.project_root.clone();
    lock_ctx.home_dir = ctx
        .env
        .get("HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from));
    lock_ctx.role = Some(role.clone());
    lock_ctx.seat = Some(role.clone());
    lock_ctx.terminal = if term.is_empty() || term == "—" {
        None
    } else {
        Some(term.to_string())
    };
    lock_ctx.env = ctx.env_btree();
    lock_ctx.hc_runner = Some(HcHook(transport.clone()));

    if !already_locked {
        if term.is_empty() || term == "—" {
            return RoleTickResult {
                role: role.clone(),
                outcome: "held".to_string(),
                hold: Some("no_term".to_string()),
                reason: Some("no_term".to_string()),
                count: letters.len(),
                ..Default::default()
            };
        }
        let mut sess = PaneLockSession::new(
            &lock_backend,
            role,
            term,
            &lock_reason,
            "信件投递中",
            system_only,
        );
        if let Err(err) = sess
            .claim(&lock_ctx)
            .and_then(|()| sess.observe(&lock_ctx, true).map(|_| ()))
            .and_then(|()| sess.lock_pty(&lock_ctx).map(|_| ()))
        {
            let _ = sess.try_unlock(&lock_ctx, false);
            let reason = sanitize_reason_code(&err);
            let now_ms = ctx.now_ms();
            // C1498 #2: `lock_busy` only records holdReason without incrementing
            // `attempts` or escalating the letter.
            for id in &requested_ids {
                let _ = apply_hold(root, role, id, &reason, Some(now_ms), Map::new());
            }
            return RoleTickResult {
                role: role.clone(),
                outcome: "held".to_string(),
                hold: Some(reason.clone()),
                reason: Some(reason),
                count: letters.len(),
                ..Default::default()
            };
        }
        *lock_session.borrow_mut() = Some(sess);
    }

    let unlock_now = || {
        if already_locked {
            return;
        }
        let mut slot = lock_session.borrow_mut();
        if let Some(mut sess) = slot.take()
            && sess.try_unlock(&lock_ctx, false).is_err()
        {
            let _ = sess.try_unlock(&lock_ctx, false);
        }
    };

    // Re-read queue UNDER THE LOCK (C1451 §一.5 + C1469 §一.3 + C1502 #3).
    let now_ms = ctx.now_ms();
    let retry_ms = resolve_engine_retry_ms(ctx, engine);
    let live_queue = list_queue(root, role);
    let mut live_letters: Vec<Value> = Vec::new();
    let mut already_notified_ids: Vec<String> = Vec::new();
    let mut already_notified_via: Option<String> = None;
    let mut already_uncertain_reason: Option<String> = None;
    for id in &requested_ids {
        let Some(rec) = live_queue
            .iter()
            .find(|l| l.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .cloned()
            .or_else(|| read_mail(root, role, id))
        else {
            continue;
        };
        let picked = picked_snapshots.get(id).copied().unwrap_or_default();
        match recheck_letter_under_lock(
            &rec,
            picked,
            deliver_opts.own_attempt_at,
            now_ms,
            retry_ms,
            deliver_opts.allow_manual_clear,
        ) {
            LetterLockRecheck::Deliverable => live_letters.push(rec),
            LetterLockRecheck::AlreadyNotified { via } => {
                already_notified_ids.push(id.clone());
                if already_notified_via.is_none() {
                    already_notified_via = via;
                }
            }
            LetterLockRecheck::AlreadyUncertain { reason } => {
                if already_uncertain_reason.is_none() {
                    already_uncertain_reason = Some(reason);
                }
            }
            LetterLockRecheck::NotDeliverable => {}
        }
    }
    if live_letters.is_empty() {
        unlock_now();
        if !already_notified_ids.is_empty() {
            return RoleTickResult {
                role: role.clone(),
                outcome: "notified".to_string(),
                via: already_notified_via,
                notified: already_notified_ids,
                count: requested_ids.len(),
                ..Default::default()
            };
        }
        if let Some(reason) = already_uncertain_reason {
            return RoleTickResult {
                role: role.clone(),
                outcome: "held".to_string(),
                hold: Some(reason.clone()),
                reason: Some(reason),
                count: requested_ids.len(),
                ..Default::default()
            };
        }
        return RoleTickResult {
            role: role.clone(),
            outcome: "empty".to_string(),
            ..Default::default()
        };
    }

    let unread_count = live_queue
        .iter()
        .filter(|l| is_deliverable_queued_letter(l, deliver_opts.allow_manual_clear))
        .count()
        .max(live_letters.len());
    let nid = next_notification_id(Some(now_ms));
    let Some(notify_text) =
        compose_notify_text_with_env(unread_count, &nid, None, Some(root), Some(&ctx.env))
    else {
        unlock_now();
        return RoleTickResult {
            role: role.clone(),
            outcome: "empty".to_string(),
            ..Default::default()
        };
    };

    // C1451 §一.7: when `channels` is empty (unconfigured or config read failed),
    // fall back to the typing (`pty`) channel instead of spinning 3 empty rounds.
    let mut spec = ctx.mail_spec_for(engine);
    if spec.channels.is_empty() {
        spec.channels = vec!["pty".to_string()];
    }

    let reg = ctx.registry();
    let mail_ids: Vec<String> = live_letters
        .iter()
        .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();

    // C1469 §一.1 (verbatim mirror of `scripts/mail/steps/dispatch.mjs:170-184`):
    // match ONLY `type === "rotate_first_sentence"` and read `freshPreCapturedId`
    // ONLY from that rotate letter (never `boundNativeId` or unrelated letters).
    let rotate_letter = live_letters
        .iter()
        .find(|l| l.get("type").and_then(Value::as_str) == Some("rotate_first_sentence"));
    let is_rotate_first_sentence = rotate_letter.is_some();
    let fresh_pre_captured_id = rotate_letter.and_then(|l| {
        l.get("freshPreCapturedId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "?" && *s != "—")
            .map(str::to_string)
    });

    let mut base_ctx = ChannelContext::new(engine, PayloadKind::MailNotify, notify_text);
    base_ctx.project_root = ctx.project_root.clone().or_else(|| ctx.root.clone());
    base_ctx.cwd = base_ctx.project_root.clone();
    base_ctx.home_dir = ctx
        .env
        .get("HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from));
    base_ctx.role = Some(role.clone());
    base_ctx.seat = Some(role.clone());
    base_ctx.terminal = if term.is_empty() || term == "—" {
        None
    } else {
        Some(term.to_string())
    };
    // C1469 §二.2: populate `status_hint` (for editor busy detection) and `fg_argv`
    // from gate status or live terminal metadata when available.
    let mut status_hint = deliver_opts
        .gate_status
        .and_then(|s| s.get("state").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if !term.is_empty() && term != "—"
        && !is_terminal_circuit_open(&id_ctx, term)
        && let Some(g) = safe_get_async(&id_ctx, term).as_ok()
    {
        if status_hint.is_none() {
            status_hint = g
                .terminal
                .status
                .as_ref()
                .and_then(|s| s.get("state").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        let fg = g.terminal.fg_argv.trim();
        if !fg.is_empty() {
            base_ctx.fg_argv = Some(fg.split_whitespace().map(str::to_string).collect());
        }
    }
    base_ctx.status_hint = status_hint;
    base_ctx.native_id = member.native_id.clone();
    base_ctx.letter_id = mail_ids.first().cloned();
    base_ctx.notification_id = Some(nid.clone());
    base_ctx.mail_ids = mail_ids.clone();
    base_ctx.is_rotate_first_sentence = is_rotate_first_sentence;
    base_ctx.fresh_pre_captured_id = fresh_pre_captured_id;
    base_ctx.is_urgent = live_letters.iter().any(is_urgent_letter);
    base_ctx.env = ctx.env_btree();
    // C1451 §一.9: wire circuit-breaker-aware & timeout-capped `HcRunner`.
    base_ctx.hc_runner = Some(HcHook(transport.clone()));

    // Lock is already held in `lock_session` (or by caller when `already_locked`).
    // `unlock_fn` releases `lock_session` on normal exit or panic (retried once),
    // unless `dispatch.rs` withholds unlock due to `thread_stuck`.
    let base_ctx_for_unlock = base_ctx.clone();
    let mut lock_fn = || -> Result<(), String> { Ok(()) };
    let mut unlock_fn = || -> Result<(), String> {
        if already_locked {
            return Ok(());
        }
        let mut slot = lock_session.borrow_mut();
        if let Some(sess) = slot.as_mut() {
            let res = sess.try_unlock(&base_ctx_for_unlock, false);
            if res.is_ok() {
                *slot = None;
            }
            return res;
        }
        Ok(())
    };
    let transport_for_screen = transport.clone();
    let mut read_screen_fn =
        move |t: &str, eng: &str| read_screen_pair(&*transport_for_screen, t, eng);
    let id_ctx_for_cb = id_ctx.clone();
    let mut circuit_open_fn = move |t: &str| is_terminal_circuit_open(&id_ctx_for_cb, t);
    let transport_for_slash = transport.clone();
    let mut slash_probe_fn = move |ch_ctx: &ChannelContext, mail_spec: &EngineMailConfig| {
        let deps = RealSlashDeps {
            screen: transport_for_slash.clone(),
        };
        let sm = SlashMember {
            engine: ch_ctx.engine.clone(),
            hc_term: ch_ctx.terminal.clone(),
            term: ch_ctx.terminal.clone(),
        };
        let input_spec = get_input_spec(&ch_ctx.engine);
        probe_slash_empty_box(
            &deps,
            &sm,
            &input_spec,
            &SlashProbeOpts {
                mail_spec: Some(mail_spec.clone()),
                ..Default::default()
            },
        )
    };
    let mut hooks = UnifiedLockHooks {
        lock: &mut lock_fn,
        unlock: &mut unlock_fn,
        read_screen: Some(&mut read_screen_fn),
        is_circuit_open: Some(&mut circuit_open_fn),
        slash_probe: Some(&mut slash_probe_fn),
        wait_receipt: None,
        sleep_fn: None,
    };
    let opts = UnifiedRoundsOpts {
        root: Some(root),
        role,
        raw_command_channels: &[],
        single_round: true,
        now_ms: Some(now_ms),
    };
    let mut effective_spec = spec.clone();
    if is_rotate_first_sentence {
        // I-579: keep rotate_first_sentence retrying within the rotate wait window
        // instead of escalating after 2-3 transient failures.
        effective_spec.max_fail_rounds = u32::MAX;
    }
    let res = run_unified_delivery_rounds(&base_ctx, &effective_spec, &reg, &opts, &mut hooks);
    if res
        .reason
        .as_deref()
        .is_some_and(|r| r.contains("thread_stuck"))
        && let Some(sess) = lock_session.borrow_mut().as_mut()
    {
        sess.abandon();
    }
    if res.outcome == "queued" {
        let via = res.channel.clone().unwrap_or_else(|| "pty".to_string());
        let log_reason = format!("{via}:{nid}");
        mark_letters_notified_with_ladder(
            root,
            role,
            &live_letters,
            &MarkNotifiedOpts {
                notification_id: &nid,
                now_ms,
                via: &via,
                term,
                engine,
                queued: false,
                log_reason: Some(&log_reason),
            },
            deliver_opts.notify_mode,
        );
        let prior_failures: Vec<(&str, &str)> = res
            .attempts
            .iter()
            .filter(|a| a.outcome != AttemptOutcome::Queued)
            .map(|a| {
                (
                    a.channel.as_str(),
                    a.reason.as_deref().unwrap_or("failed"),
                )
            })
            .collect();
        record_notify_trail_with_attempts(root, role, &live_letters, &via, &prior_failures);
        RoleTickResult {
            role: role.clone(),
            outcome: "notified".to_string(),
            hold: None,
            reason: None,
            via: Some(via),
            notified: mail_ids,
            count: live_letters.len(),
            held_rotating: 0,
            left_queued: 0,
        }
    } else if res.escalated {
        RoleTickResult {
            role: role.clone(),
            outcome: "escalated".to_string(),
            hold: Some("escalated".to_string()),
            reason: res.reason.or_else(|| Some("escalated".to_string())),
            via: None,
            notified: Vec::new(),
            count: live_letters.len(),
            held_rotating: 0,
            left_queued: 0,
        }
    } else {
        RoleTickResult {
            role: role.clone(),
            outcome: "held".to_string(),
            hold: res
                .reason
                .clone()
                .or_else(|| Some("delivery_failed".to_string())),
            reason: res.reason,
            via: None,
            notified: Vec::new(),
            count: live_letters.len(),
            held_rotating: 0,
            left_queued: 0,
        }
    }
}

struct FilterGateResult {
    ok: bool,
    hold: Option<String>,
    count: usize,
    gate: GateOutcome,
    deliverable: Vec<Value>,
    held_rotating: usize,
}

fn filter_gate_batch(
    ctx: &CourierCtx,
    root: &Path,
    role: &str,
    batch: &[Value],
    gate: GateOutcome,
    gate_member: &RosterMember,
    require_screen: bool,
) -> FilterGateResult {
    let id_ctx = ctx.identity_ctx();
    let mark_hold = |list: &[Value], reason: &str| {
        for l in list {
            if let Some(id) = l.get("id").and_then(Value::as_str) {
                let _ = apply_hold(root, role, id, reason, Some(ctx.now_ms()), Map::new());
            }
        }
    };
    let is_watchdog_knock = |l: &Value| {
        l.get("from").and_then(Value::as_str) == Some("watchdog")
            && l.get("type").and_then(Value::as_str) == Some("watchdog_inquiry")
    };
    let mut gate_now = gate;
    let mut deliverable: Vec<Value> = batch.to_vec();
    let mut gate_held_count;
    let fatal_hold = gate_now
        .hold
        .as_deref()
        .filter(|h| *h != "rotating")
        .map(str::to_string);

    if fatal_hold.as_deref() == Some("awaiting_rotate") {
        let passable: Vec<Value> = batch
            .iter()
            .filter(|l| is_rotate_passable_letter(l))
            .cloned()
            .collect();
        let others: Vec<Value> = batch
            .iter()
            .filter(|l| !is_rotate_passable_letter(l))
            .cloned()
            .collect();
        mark_hold(&others, "awaiting_rotate");
        gate_held_count = others.len();
        if passable.is_empty() {
            return FilterGateResult {
                ok: false,
                hold: Some("awaiting_rotate".to_string()),
                count: others.len(),
                gate: gate_now,
                deliverable: Vec::new(),
                held_rotating: 0,
            };
        }
        let sub_gate = check_gate(
            &id_ctx,
            Some(gate_member),
            &CheckGateOpts {
                system_only: true,
                letters: Some(&passable),
                require_screen,
            },
        );
        if let Some(h) = sub_gate.hold.clone() {
            mark_hold(&passable, &h);
            return FilterGateResult {
                ok: false,
                hold: Some(h),
                count: gate_held_count + passable.len(),
                gate: sub_gate,
                deliverable: Vec::new(),
                held_rotating: 0,
            };
        }
        gate_now = sub_gate;
        deliverable = passable;
    } else if let Some(ref fh) = fatal_hold {
        let can_split_rotate = fh == "paused" || fh.starts_with("watchdog_");
        let knock: Vec<Value> = if fh.starts_with("watchdog_") {
            batch
                .iter()
                .filter(|l| is_watchdog_knock(l))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let rot_sys: Vec<Value> = if can_split_rotate && gate_now.rotating {
            batch
                .iter()
                .filter(|l| is_rotate_system_letter(l))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        let pass_ids: HashSet<String> = knock
            .iter()
            .chain(rot_sys.iter())
            .filter_map(|l| l.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let others: Vec<Value> = batch
            .iter()
            .filter(|l| {
                !l.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| pass_ids.contains(id))
            })
            .cloned()
            .collect();
        mark_hold(&others, fh);
        gate_held_count = others.len();
        if knock.is_empty() && rot_sys.is_empty() {
            return FilterGateResult {
                ok: false,
                hold: Some(fh.clone()),
                count: others.len(),
                gate: gate_now,
                deliverable: Vec::new(),
                held_rotating: 0,
            };
        }
        let mut deliverable_subset = Vec::new();
        let mut last_hold = fh.clone();
        for subset in [&knock, &rot_sys] {
            if subset.is_empty() {
                continue;
            }
            let sub_gate = check_gate(
                &id_ctx,
                Some(gate_member),
                &CheckGateOpts {
                    system_only: true,
                    letters: Some(subset),
                    require_screen,
                },
            );
            if let Some(h) = sub_gate.hold {
                mark_hold(subset, &h);
                gate_held_count += subset.len();
                last_hold = h;
                continue;
            }
            gate_now = sub_gate;
            deliverable_subset.extend(subset.iter().cloned());
        }
        if deliverable_subset.is_empty() {
            return FilterGateResult {
                ok: false,
                hold: Some(last_hold),
                count: gate_held_count,
                gate: gate_now,
                deliverable: Vec::new(),
                held_rotating: 0,
            };
        }
        deliverable = deliverable_subset;
    }

    let mut held_rotating = 0usize;
    if gate_now.rotating {
        let non_sys: Vec<Value> = deliverable
            .iter()
            .filter(|l| l.get("system").and_then(Value::as_bool) != Some(true))
            .cloned()
            .collect();
        deliverable.retain(|l| l.get("system").and_then(Value::as_bool) == Some(true));
        mark_hold(&non_sys, "rotating");
        held_rotating = non_sys.len();
        if deliverable.is_empty() {
            return FilterGateResult {
                ok: false,
                hold: Some("rotating".to_string()),
                count: held_rotating,
                gate: gate_now,
                deliverable: Vec::new(),
                held_rotating,
            };
        }
    }

    FilterGateResult {
        ok: true,
        hold: None,
        count: deliverable.len(),
        gate: gate_now,
        deliverable,
        held_rotating,
    }
}

/// RAII guard that stamps `lastNotifyAttemptAt` + `attemptInFlight` on creation
/// and unconditionally clears `attemptInFlight` on drop — including panics or
/// early returns (`C1451` §二.7).
struct AttemptInFlightGuard<'a> {
    root: &'a Path,
    role: String,
    ids: Vec<String>,
}

impl<'a> AttemptInFlightGuard<'a> {
    fn stamp(root: &'a Path, role: &str, list: &[Value], now_ms: i64) -> Self {
        let pid = std::process::id();
        let mut ids = Vec::with_capacity(list.len());
        for l in list {
            if let Some(id) = l.get("id").and_then(Value::as_str) {
                let mut patch = Map::new();
                patch.insert("lastNotifyAttemptAt".into(), Value::from(now_ms));
                patch.insert(
                    "attemptInFlight".into(),
                    json!({ "pid": pid, "at": now_ms }),
                );
                let _ = transition_queued(root, role, id, patch, None);
                ids.push(id.to_string());
            }
        }
        Self {
            root,
            role: role.to_string(),
            ids,
        }
    }
}

impl Drop for AttemptInFlightGuard<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            let mut patch = Map::new();
            patch.insert("attemptInFlight".into(), Value::Null);
            let _ = transition_queued(self.root, &self.role, id, patch, None);
        }
    }
}

/// Sends an OSC 7501 child alert to `term` via `safe_get_async` + `finalize_mail_stuck_osc_write`.
fn send_mail_stuck_osc(id_ctx: &IdentityCtx, term: &str, msg: &str) -> OscWriteResult {
    let g_res = safe_get_async(id_ctx, term);
    let (state, fg_pid, has_error) = match g_res.as_ok() {
        Some(g) => (
            g.terminal.state.as_deref(),
            g.terminal.fg_pid.and_then(|p| u32::try_from(p).ok()),
            false,
        ),
        None => (None, None, true),
    };
    let proc_root = id_ctx
        .env
        .get("CODINGHUB_PROC_ROOT")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/proc"));
    let req = OscWriteRequest {
        state,
        fg_pid,
        has_error,
        id: MAIL_STUCK_OSC_ID,
        msg,
        kind: "question",
        proc_root: &proc_root,
    };
    type OscWriteFn = fn(u32, &str) -> Result<(), String>;
    let no_override: Option<OscWriteFn> = None;
    finalize_mail_stuck_osc_write(&req, no_override)
}

/// C1451 §二.3 + C1469 §三.4: groups urgent unnotified letters by `(targetTerm, targetEngine)`
/// and gates/delivers each group independently when the notification window is closed,
/// while still recording `note_transient_hold` for remaining (`rest`) non-urgent letters.
/// Returns `true` if any urgent candidates were present and handled.
#[allow(clippy::too_many_arguments)]
fn deliver_urgent_bypass(
    ctx: &CourierCtx,
    root: &Path,
    member: &RosterMember,
    id_ctx: &IdentityCtx,
    reg: &BTreeMap<String, RegisteredChannel>,
    candidates: &[Value],
    hold_reason: &str,
    roles_out: &mut Vec<RoleTickResult>,
) -> bool {
    let role = &member.role;
    let mut urgent_candidates: Vec<Value> = Vec::new();
    let mut rest_letters: Vec<Value> = Vec::new();
    for l in candidates {
        let is_urg = is_urgent_letter(l)
            && l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0
            && !matches!(
                l.get("state").and_then(Value::as_str).unwrap_or(""),
                "delivered" | "dead" | "escalated" | "sending"
            );
        if is_urg {
            urgent_candidates.push(l.clone());
        } else {
            rest_letters.push(l.clone());
        }
    }
    if urgent_candidates.is_empty() {
        return false;
    }
    // C1469 §三.4: non-urgent letters in the same batch still get their
    // transient holdReason + hold log recorded while urgent letters bypass.
    for l in &rest_letters {
        if let Some(id) = l.get("id").and_then(Value::as_str) {
            let from = l.get("from").and_then(Value::as_str).unwrap_or("");
            note_transient_hold(root, role, id, hold_reason, from, &ctx.env);
        }
    }
    let urgent_due: Vec<Value> = urgent_candidates
        .into_iter()
        .filter(|l| {
            let eng = l
                .get("targetEngine")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(member.engine.as_deref())
                .unwrap_or("");
            attempt_due(l, ctx.now_ms(), resolve_engine_retry_ms(ctx, eng))
        })
        .collect();
    if urgent_due.is_empty() {
        roles_out.push(RoleTickResult {
            role: role.clone(),
            outcome: "held".to_string(),
            hold: Some("retry_wait".to_string()),
            count: candidates.len(),
            ..Default::default()
        });
        return true;
    }
    let mut groups: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();
    for l in urgent_due {
        let tt = l
            .get("targetTerm")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let te = l
            .get("targetEngine")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        groups.entry((tt, te)).or_default().push(l);
    }
    for ((t_term, t_engine), group_letters) in groups {
        let mut pane_member = member.clone();
        if !t_term.is_empty() {
            pane_member.hc_term = Some(t_term.clone());
        }
        if !t_engine.is_empty() {
            pane_member.engine = Some(t_engine.clone());
        }
        let group_term = pane_member.hc_term.as_deref().unwrap_or("");
        if !group_term.is_empty()
            && group_term != "—"
            && is_terminal_circuit_open(id_ctx, group_term)
        {
            for l in &group_letters {
                if let Some(id) = l.get("id").and_then(Value::as_str) {
                    let _ = apply_hold(
                        root,
                        role,
                        id,
                        "circuit_open",
                        Some(ctx.now_ms()),
                        Map::new(),
                    );
                }
            }
            roles_out.push(RoleTickResult {
                role: role.clone(),
                outcome: "held".to_string(),
                hold: Some("circuit_open".to_string()),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        let attempt_ts = ctx.now_ms();
        let _guard = AttemptInFlightGuard::stamp(root, role, &group_letters, attempt_ts);
        let eng = pane_member.engine.as_deref().unwrap_or("");
        let req_scr = engine_requires_gate_screen(&ctx.mail_spec_for(eng), reg);
        let gate = check_gate(
            id_ctx,
            Some(&pane_member),
            &CheckGateOpts {
                system_only: false,
                letters: Some(&group_letters),
                require_screen: req_scr,
            },
        );
        if let Some(ref dead_reason) = gate.dead {
            settle_dead_with_reason(root, role, &group_letters, dead_reason, ctx.now_ms());
            roles_out.push(RoleTickResult {
                role: role.clone(),
                outcome: "dead".to_string(),
                reason: Some(dead_reason.clone()),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        let filtered =
            filter_gate_batch(ctx, root, role, &group_letters, gate, &pane_member, req_scr);
        if !filtered.ok {
            roles_out.push(RoleTickResult {
                role: role.clone(),
                outcome: "held".to_string(),
                hold: filtered.hold,
                count: filtered.count,
                ..Default::default()
            });
            continue;
        }
        if let Some(t) = filtered.gate.term.clone() {
            pane_member.hc_term = Some(t);
        }
        let mut res = deliver_via_channels_with_opts(ctx, root, &pane_member, &filtered.deliverable, DeliverViaOpts { allow_manual_clear: false, gate_status: filtered.gate.status.as_ref(), already_locked: false, own_attempt_at: Some(attempt_ts), notify_mode: NotifyMarkMode::NewOnly });
        res.held_rotating = filtered.held_rotating;
        roles_out.push(res);
    }
    true
}

fn settle_dead_with_reason(root: &Path, role: &str, list: &[Value], reason: &str, now_ms: i64) {
    for l in list {
        let Some(id) = l.get("id").and_then(Value::as_str) else {
            continue;
        };
        let from = l.get("from").and_then(Value::as_str).unwrap_or("");
        let mut patch = Map::new();
        patch.insert("state".into(), Value::String("dead".into()));
        patch.insert("deadReason".into(), Value::String(reason.into()));
        if settle_queued_dead(root, role, id, patch).is_some() {
            let _ = append_mail_log(
                root,
                role,
                "dead",
                LogFields {
                    from,
                    to: role,
                    id,
                    reason,
                    now: Some(now_ms),
                    extra: "",
                },
                None,
            );
        }
    }
}

/// Runs one full courier delivery tick across all roles in `ctx.root`.
///
/// **Blocking execution note (`C1451` §二.7)**: this function performs synchronous
/// filesystem I/O, subprocess/IPC probes, channel delivery waits, and sleeps.
/// Async callers (e.g. Tokio daemon loops) **must** invoke it inside
/// `tokio::task::spawn_blocking` so it never blocks an async worker thread.
/// Each seat runs inside `std::panic::catch_unwind` so a fault or panic on one
/// seat never blocks subsequent seats or end-of-tick breaker pruning.
pub fn run_courier_tick(ctx: &CourierCtx) -> CourierTickOutcome {
    let Some(root) = ctx.root.as_deref() else {
        return CourierTickOutcome {
            skipped: Some("no_root".to_string()),
            ..Default::default()
        };
    };
    let id_ctx = ctx.identity_ctx();
    let env_bt = ctx.env_btree();
    let now_ms = ctx.now_ms();
    let timings = stuck_timings(&env_bt);
    let id_ctx_for_osc = id_ctx.clone();
    let mut osc_sender = move |term: &str, msg: &str| send_mail_stuck_osc(&id_ctx_for_osc, term, msg);
    let stuck = advance_stuck_letters_with_osc(
        root,
        now_ms,
        timings,
        &env_bt,
        |req| {
            if let Some(ref f) = ctx.mail_stuck_remind {
                f(req)
            } else {
                default_mail_stuck_reminder(root, req, Some(&ctx.env), |term, msg| {
                    send_mail_stuck_osc(&id_ctx, term, msg)
                })
            }
        },
        Some(&mut osc_sender),
    );
    let _ = notify_agent_absent_holds(root, now_ms, agent_absent_notify_ms(&env_bt));

    let root_key = root.to_string_lossy().into_owned();
    let run_housekeeping = {
        let mut g = housekeeping_map().lock().unwrap_or_else(|e| e.into_inner());
        let prev = g.get(&root_key).copied();
        let due = prev.is_none_or(|p| now_ms < p || now_ms - p >= HOUSEKEEPING_INTERVAL_MS);
        if due {
            g.insert(root_key, now_ms);
        }
        due
    };
    let expired = if run_housekeeping {
        let exp = expire_and_notify(root, Some(now_ms)).ok();
        let _ = sweep_delivered(root, Some(now_ms));
        exp
    } else {
        None
    };

    let recovery = recover_in_flight(ctx);
    let swept: SweepResult = sweep_stashes(&ctx.stash_deps(), root);

    let roster = match parse_roster(root) {
        Ok(r) => r,
        Err(_) => {
            prune_expired_breakers(&id_ctx, true);
            return CourierTickOutcome {
                skipped: Some("roster_unreadable".to_string()),
                roles: Vec::new(),
                recovery,
                swept_deleted: swept.deleted.len(),
                expired,
                stuck: Some(stuck),
            };
        }
    };

    let _ = crate::steps::unread_ladder::escalate_overdue_unread_mail(
        root,
        now_ms,
        &env_bt,
        |req| match ctx.mail_stuck_remind { Some(ref f) => f(req), None => default_mail_stuck_reminder(root, req, Some(&ctx.env), |t, m| send_mail_stuck_osc(&id_ctx, t, m)) },
        |t, m| send_mail_stuck_osc(&id_ctx, t, m),
    );
    let reg = ctx.registry();
    let mut roles_out = Vec::new();
    let mut idle_cache: HashMap<(String, String), IdleProbeResult> = HashMap::new();

    for role in list_mail_roles(root) {
        let role_for_catch = role.clone();
        let seat_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_single_role_tick(
                ctx,
                root,
                &role,
                &roster.members,
                &id_ctx,
                &env_bt,
                &reg,
                &mut idle_cache,
            )
        }));
        match seat_res {
            Ok(results) => roles_out.extend(results),
            Err(_) => {
                roles_out.push(RoleTickResult {
                    role: role_for_catch,
                    outcome: "error".to_string(),
                    reason: Some("seat_panic".to_string()),
                    ..Default::default()
                });
            }
        }
    }

    prune_expired_breakers(&id_ctx, true);
    CourierTickOutcome {
        skipped: None,
        roles: roles_out,
        recovery,
        swept_deleted: swept.deleted.len(),
        expired,
        stuck: Some(stuck),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_single_role_tick(
    ctx: &CourierCtx,
    root: &Path,
    role: &str,
    roster_members: &[RosterMember],
    id_ctx: &IdentityCtx,
    env_bt: &BTreeMap<String, String>,
    reg: &BTreeMap<String, RegisteredChannel>,
    idle_cache: &mut HashMap<(String, String), IdleProbeResult>,
) -> Vec<RoleTickResult> {
    let mut roles_out = Vec::new();
    let timings = ladder_timings(env_bt);
    let all_letters = list_queue(root, role);
    if all_letters.is_empty() {
        return roles_out;
    }
    let Some(member) = roster_members.iter().find(|m| m.role == role) else {
        let drainable: Vec<Value> = all_letters
            .iter()
            .filter(|l| l.get("state").and_then(Value::as_str) != Some("sending"))
            .cloned()
            .collect();
        if !drainable.is_empty() {
            settle_dead_with_reason(root, role, &drainable, "no_route", ctx.now_ms());
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "dead".to_string(),
                reason: Some("no_route".to_string()),
                count: drainable.len(),
                ..Default::default()
            });
        } else {
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "held".to_string(),
                hold: Some("sending".to_string()),
                count: all_letters.len(),
                ..Default::default()
            });
        }
        return roles_out;
    };

    // Release stale awaiting_rotate holds when rotate hold is no longer active.
    let awaiting_rotate_active = is_seat_hold_active_for_rotate_with_env(
        root,
        role,
        member.native_id.as_deref(),
        &ctx.env,
        true,
    );
    let mut all_letters = all_letters;
    if !awaiting_rotate_active {
        let mut released_any = false;
        for l in &mut all_letters {
            if l.get("holdReason").and_then(Value::as_str) == Some("awaiting_rotate")
                && l.get("state").and_then(Value::as_str) == Some("queued")
                && let Some(id) = l.get("id").and_then(Value::as_str).map(str::to_string)
            {
                let mut patch = Map::new();
                patch.insert("holdReason".into(), Value::Null);
                patch.insert("holdSince".into(), Value::Null);
                patch.insert("lastNotifyAttemptAt".into(), Value::Null);
                let _ = transition_queued(root, role, &id, patch, None);
                if let Some(obj) = l.as_object_mut() {
                    obj.insert("holdReason".into(), Value::Null);
                    obj.insert("holdSince".into(), Value::Null);
                    obj.insert("lastNotifyAttemptAt".into(), Value::Null);
                }
                released_any = true;
            }
        }
        if released_any
            || read_rotate_overlimit_state(root)
                .seats
                .get(role)
                .is_some_and(|e| e.hold_active)
        {
            let _ = clear_rotate_overlimit_seat(root, role);
        }
    }

    let held_manual = all_letters
        .iter()
        .any(|l| l.get("holdReason").and_then(Value::as_str) == Some("manual_clear"));
    let system_held_reason = all_letters.iter().find_map(|l| {
        let hr = l.get("holdReason").and_then(Value::as_str)?;
        if hr == "system_notify_manual" || hr == "system_notify_failed" {
            Some(hr.to_string())
        } else {
            None
        }
    });
    let has_escalated = all_letters
        .iter()
        .any(|l| l.get("state").and_then(Value::as_str) == Some("escalated"));

    let mut letters: Vec<Value> = all_letters
        .iter()
        .filter(|l| {
            let hr = l.get("holdReason").and_then(Value::as_str).unwrap_or("");
            let st = l.get("state").and_then(Value::as_str).unwrap_or("");
            hr != "manual_clear"
                && hr != "system_notify_manual"
                && hr != "system_notify_failed"
                && st != "sending"
                && st != "escalated"
                && !is_letter_unread_escalated(l)
        })
        .cloned()
        .collect();

    if letters.is_empty() {
        let hold = if held_manual {
            "manual_clear".to_string()
        } else if let Some(r) = system_held_reason {
            r
        } else if all_letters.iter().all(is_letter_unread_escalated) {
            "unread_escalated".to_string()
        } else if has_escalated {
            "escalated".to_string()
        } else {
            "sending".to_string()
        };
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some(hold),
            count: all_letters.len(),
            ..Default::default()
        });
        return roles_out;
    }

    if let Some(reason) = system_held_reason {
        for l in &letters {
            if l.get("system").and_then(Value::as_bool) == Some(true)
                && l.get("state").and_then(Value::as_str) == Some("queued")
                && let Some(id) = l.get("id").and_then(Value::as_str)
            {
                let _ = apply_hold(root, role, id, &reason, Some(ctx.now_ms()), Map::new());
            }
        }
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some(reason),
            count: all_letters.len(),
            ..Default::default()
        });
        return roles_out;
    }

    let mut eval_window = |lane: Option<&NotificationLane>| -> NotificationWindowResult {
        let engine = match lane {
            Some(NotificationLane::Targeted { engine, .. }) if !engine.is_empty() => engine.as_str(),
            _ => member.engine.as_deref().unwrap_or(""),
        };
        let mut opts = NotificationWindowOpts { idle: None, ..Default::default() };
        let base = notification_window(root, role, ctx.now_ms(), env_bt, lane, &opts);
        if !notification_window_needs_idle(root, role, ctx.now_ms(), env_bt, lane, &opts) { return base; }
        let lane_term = match lane {
            Some(NotificationLane::Targeted { term, .. }) if !term.is_empty() => Some(term.as_str()),
            _ => None,
        };
        let key = (role.to_string(), format!("{}|{}", lane_term.unwrap_or(""), engine));
        let idle_res = idle_cache.entry(key).or_insert_with(|| probe_recipient_idle(ctx, member, Some(engine), lane_term)).clone();
        if let Some(idle_b) = idle_res.idle { opts.idle = Some(idle_b); return notification_window(root, role, ctx.now_ms(), env_bt, lane, &opts); }
        base
    };
    let pre_remind_block = |t: &str, e: &str| -> Option<String> {
        let blocked = (ctx.get_seat_state)(member).is_some_and(|s| s.state == "blocked");
        pre_remind_guard(root, role, t, e, blocked, &|t, e| (id_ctx.read_screen_pair)(id_ctx, t, e), &|t| {
            let transport = CourierScreenTransport { id_ctx: id_ctx.clone(), paste: ctx.paste.clone(), sleep: ctx.sleep.clone() };
            let out = read_plain_text(&transport, t);
            if out.error.is_some() { None } else { Some(out.text) }
        })
    };

    let initial_untargeted = letters.iter().any(|l| {
        l.get("targetTerm")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            && l.get("targetEngine")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
    });
    let initial_lane = if initial_untargeted {
        None
    } else {
        letters.iter().find_map(|l| {
            let t = l.get("targetTerm").and_then(Value::as_str).unwrap_or("");
            let e = l.get("targetEngine").and_then(Value::as_str).unwrap_or("");
            if !t.is_empty() || !e.is_empty() {
                Some(NotificationLane::Targeted {
                    term: t.to_string(),
                    engine: e.to_string(),
                })
            } else {
                None
            }
        })
    };

    // Bypass point 1: initial window closed.
    let win = eval_window(initial_lane.as_ref());
    if !win.open {
        let win_reason = win
            .reason
            .clone()
            .unwrap_or_else(|| "notified_unread".to_string());
        if matches!(
            win_reason.as_str(),
            "notified_unread" | "notified_recent"
        ) && deliver_urgent_bypass(
            ctx,
            root,
            member,
            id_ctx,
            reg,
            &letters,
            &win_reason,
            &mut roles_out,
        ) {
            return roles_out;
        }
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some(win_reason),
            count: all_letters.len(),
            ..Default::default()
        });
        return roles_out;
    }

    let now_tick = ctx.now_ms();
    letters.retain(|l| {
        let eng = l
            .get("targetEngine")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(member.engine.as_deref())
            .unwrap_or("");
        attempt_due(l, now_tick, resolve_engine_retry_ms(ctx, eng))
    });
    if letters.is_empty() {
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some("retry_wait".to_string()),
            count: all_letters.len(),
            ..Default::default()
        });
        return roles_out;
    }

    // Split targeted vs untargeted letters.
    let mut targeted_map: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();
    let mut untargeted: Vec<Value> = Vec::new();
    for l in letters {
        let tt = l
            .get("targetTerm")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let te = l
            .get("targetEngine")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if tt.is_empty() && te.is_empty() {
            untargeted.push(l);
        } else {
            targeted_map.entry((tt, te)).or_default().push(l);
        }
    }
    let mut targeted_groups: Vec<((String, String), Vec<Value>)> =
        targeted_map.into_iter().collect();
    targeted_groups.sort_by(|(_, a), (_, b)| {
        let key_of = |list: &[Value]| {
            let has_unnotified = list
                .iter()
                .any(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0);
            let oldest = if has_unnotified {
                0
            } else {
                list.iter()
                    .map(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0))
                    .min()
                    .unwrap_or(0)
            };
            let first_id = list
                .first()
                .and_then(|l| l.get("id").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (!has_unnotified, oldest, first_id)
        };
        key_of(a).cmp(&key_of(b))
    });

    let mut notified_this_tick = false;
    for ((t_term, t_engine), mut group_letters) in targeted_groups {
        // Bypass point 2: targeted group after another group already notified this tick.
        if notified_this_tick {
            if deliver_urgent_bypass(
                ctx,
                root,
                member,
                id_ctx,
                reg,
                &group_letters,
                "notified_unread",
                &mut roles_out,
            ) {
                continue;
            }
            for l in &group_letters {
                if let Some(id) = l.get("id").and_then(Value::as_str) {
                    let from = l.get("from").and_then(Value::as_str).unwrap_or("");
                    note_transient_hold(root, role, id, "notified_unread", from, &ctx.env);
                }
            }
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "held".to_string(),
                hold: Some("notified_unread".to_string()),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        // Bypass point 3: targeted group window closed.
        let lane = NotificationLane::Targeted {
            term: t_term.clone(),
            engine: t_engine.clone(),
        };
        let w = eval_window(Some(&lane));
        if !w.open {
            let reason = w.reason.unwrap_or_else(|| "notified_unread".to_string());
            if matches!(reason.as_str(), "notified_unread" | "notified_recent")
                && deliver_urgent_bypass(
                    ctx,
                    root,
                    member,
                    id_ctx,
                    reg,
                    &group_letters,
                    &reason,
                    &mut roles_out,
                )
            {
                continue;
            }
            for l in &group_letters {
                if let Some(id) = l.get("id").and_then(Value::as_str) {
                    let from = l.get("from").and_then(Value::as_str).unwrap_or("");
                    note_transient_hold(root, role, id, &reason, from, &ctx.env);
                }
            }
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "held".to_string(),
                hold: Some(reason),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        let group_term = if !t_term.is_empty() {
            t_term.as_str()
        } else {
            member.hc_term.as_deref().unwrap_or("")
        };
        let g_engine = if t_engine.is_empty() { member.engine.as_deref().unwrap_or("") } else { t_engine.as_str() };
        let has_new = group_letters.iter().any(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0);
        if has_new {
            group_letters.retain(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0 || !is_letter_remind_saturated(l, now_tick, timings));
        } else {
            group_letters.retain(|l| is_letter_remind_due(l, now_tick, timings));
        }
        let notify_mode = if has_new { NotifyMarkMode::NewOnly } else { NotifyMarkMode::LadderRemind(timings) };
        if group_letters.is_empty() { roles_out.push(RoleTickResult { role: role.to_string(), outcome: "held".to_string(), hold: Some("notified_unread".to_string()), count: 0, ..Default::default() }); continue; }
        if !has_new && let Some(block) = pre_remind_block(group_term, g_engine) { roles_out.push(RoleTickResult { role: role.to_string(), outcome: "held".to_string(), hold: Some(block), count: group_letters.len(), ..Default::default() }); continue; }
        if !group_term.is_empty() && is_terminal_circuit_open(id_ctx, group_term) {
            for l in &group_letters {
                if let Some(id) = l.get("id").and_then(Value::as_str) {
                    let _ = apply_hold(
                        root,
                        role,
                        id,
                        "circuit_open",
                        Some(ctx.now_ms()),
                        Map::new(),
                    );
                }
            }
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "held".to_string(),
                hold: Some("circuit_open".to_string()),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        let mut pane_member = member.clone();
        if !t_term.is_empty() {
            pane_member.hc_term = Some(t_term.clone());
        }
        if !t_engine.is_empty() {
            pane_member.engine = Some(t_engine.clone());
        }
        let attempt_ts = ctx.now_ms();
        let _guard = AttemptInFlightGuard::stamp(root, role, &group_letters, attempt_ts);
        let eng = pane_member.engine.as_deref().unwrap_or("");
        let req_scr = engine_requires_gate_screen(&ctx.mail_spec_for(eng), reg);
        let gate = check_gate(
            id_ctx,
            Some(&pane_member),
            &CheckGateOpts {
                system_only: false,
                letters: Some(&group_letters),
                require_screen: req_scr,
            },
        );
        if let Some(ref dead_reason) = gate.dead {
            settle_dead_with_reason(root, role, &group_letters, dead_reason, ctx.now_ms());
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "dead".to_string(),
                reason: Some(dead_reason.clone()),
                count: group_letters.len(),
                ..Default::default()
            });
            continue;
        }
        let filtered =
            filter_gate_batch(ctx, root, role, &group_letters, gate, &pane_member, req_scr);
        if !filtered.ok {
            roles_out.push(RoleTickResult {
                role: role.to_string(),
                outcome: "held".to_string(),
                hold: filtered.hold,
                count: filtered.count,
                ..Default::default()
            });
            continue;
        }
        if let Some(t) = filtered.gate.term.clone() {
            pane_member.hc_term = Some(t);
        }
        let mut res = deliver_via_channels_with_opts(ctx, root, &pane_member, &filtered.deliverable, DeliverViaOpts { allow_manual_clear: false, gate_status: filtered.gate.status.as_ref(), already_locked: false, own_attempt_at: Some(attempt_ts), notify_mode });
        res.held_rotating = filtered.held_rotating;
        if !matches!(
            res.outcome.as_str(),
            "held" | "dead" | "empty" | "escalated"
        ) {
            notified_this_tick = true;
        }
        roles_out.push(res);
    }

    if untargeted.is_empty() {
        return roles_out;
    }
    // Bypass point 4a: legacy untargeted after targeted notified this tick.
    if notified_this_tick {
        if deliver_urgent_bypass(
            ctx,
            root,
            member,
            id_ctx,
            reg,
            &untargeted,
            "notified_unread",
            &mut roles_out,
        ) {
            return roles_out;
        }
        for l in &untargeted {
            if let Some(id) = l.get("id").and_then(Value::as_str) {
                let from = l.get("from").and_then(Value::as_str).unwrap_or("");
                note_transient_hold(root, role, id, "notified_unread", from, &ctx.env);
            }
        }
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some("notified_unread".to_string()),
            count: untargeted.len(),
            ..Default::default()
        });
        return roles_out;
    }
    // Bypass point 4b: legacy untargeted window closed.
    let after_targets = eval_window(None);
    if !after_targets.open {
        let reason = after_targets
            .reason
            .unwrap_or_else(|| "notified_unread".to_string());
        if matches!(reason.as_str(), "notified_unread" | "notified_recent")
            && deliver_urgent_bypass(
                ctx,
                root,
                member,
                id_ctx,
                reg,
                &untargeted,
                &reason,
                &mut roles_out,
            )
        {
            return roles_out;
        }
        for l in &untargeted {
            if let Some(id) = l.get("id").and_then(Value::as_str) {
                let from = l.get("from").and_then(Value::as_str).unwrap_or("");
                note_transient_hold(root, role, id, &reason, from, &ctx.env);
            }
        }
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some(reason),
            count: untargeted.len(),
            ..Default::default()
        });
        return roles_out;
    }
    let has_new = untargeted.iter().any(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0);
    if has_new {
        untargeted.retain(|l| l.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) <= 0 || !is_letter_remind_saturated(l, now_tick, timings));
    } else {
        untargeted.retain(|l| is_letter_remind_due(l, now_tick, timings));
    }
    let notify_mode = if has_new { NotifyMarkMode::NewOnly } else { NotifyMarkMode::LadderRemind(timings) };
    if untargeted.is_empty() { roles_out.push(RoleTickResult { role: role.to_string(), outcome: "held".to_string(), hold: Some("notified_unread".to_string()), count: 0, ..Default::default() }); return roles_out; }
    let u_term = member.hc_term.as_deref().unwrap_or("");
    if !has_new && let Some(block) = pre_remind_block(u_term, member.engine.as_deref().unwrap_or("")) { roles_out.push(RoleTickResult { role: role.to_string(), outcome: "held".to_string(), hold: Some(block), count: untargeted.len(), ..Default::default() }); return roles_out; }
    if let Some(t) = member.hc_term.as_deref()
        && !t.is_empty()
        && t != "—"
        && is_terminal_circuit_open(id_ctx, t)
    {
        for l in &untargeted {
            if let Some(id) = l.get("id").and_then(Value::as_str) {
                let _ = apply_hold(
                    root,
                    role,
                    id,
                    "circuit_open",
                    Some(ctx.now_ms()),
                    Map::new(),
                );
            }
        }
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: Some("circuit_open".to_string()),
            count: untargeted.len(),
            ..Default::default()
        });
        return roles_out;
    }

    let attempt_ts = ctx.now_ms();
    let _guard = AttemptInFlightGuard::stamp(root, role, &untargeted, attempt_ts);
    let eng = member.engine.as_deref().unwrap_or("");
    let req_scr = engine_requires_gate_screen(&ctx.mail_spec_for(eng), reg);
    let gate = check_gate(
        id_ctx,
        Some(member),
        &CheckGateOpts {
            system_only: false,
            letters: Some(&untargeted),
            require_screen: req_scr,
        },
    );
    if let Some(ref dead_reason) = gate.dead {
        settle_dead_with_reason(root, role, &untargeted, dead_reason, ctx.now_ms());
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "dead".to_string(),
            reason: Some(dead_reason.clone()),
            count: untargeted.len(),
            ..Default::default()
        });
        return roles_out;
    }
    let filtered = filter_gate_batch(ctx, root, role, &untargeted, gate, member, req_scr);
    if !filtered.ok {
        roles_out.push(RoleTickResult {
            role: role.to_string(),
            outcome: "held".to_string(),
            hold: filtered.hold,
            count: filtered.count,
            ..Default::default()
        });
        return roles_out;
    }
    let mut pane_member = member.clone();
    if let Some(t) = filtered.gate.term.clone() {
        pane_member.hc_term = Some(t);
    }
    let mut res = deliver_via_channels_with_opts(ctx, root, &pane_member, &filtered.deliverable, DeliverViaOpts { allow_manual_clear: false, gate_status: filtered.gate.status.as_ref(), already_locked: false, own_attempt_at: Some(attempt_ts), notify_mode });
    res.held_rotating = filtered.held_rotating;
    roles_out.push(res);
    roles_out
}

// ---------- deliver_system_now ----------

/// Options for [`deliver_system_now`].
#[derive(Debug, Clone)]
pub struct DeliverSystemNowOpts {
    pub await_ms: u64,
    pub from: String,
    pub msg_type: Option<String>,
    pub engine: Option<String>,
    pub term: Option<String>,
    pub enqueued_id: Option<String>,
    pub session_scoped: bool,
    pub bound_native_id: Option<String>,
    pub urgent: bool,
    pub fresh_pre_captured_id: Option<String>,
}

impl Default for DeliverSystemNowOpts {
    fn default() -> Self {
        Self {
            await_ms: 60_000,
            from: "watchdog".to_string(),
            msg_type: None,
            engine: None,
            term: None,
            enqueued_id: None,
            session_scoped: false,
            bound_native_id: None,
            urgent: false,
            fresh_pre_captured_id: None,
        }
    }
}

/// Output of [`deliver_system_now`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliverSystemNowResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub notified: bool,
    #[serde(default)]
    pub read: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dead: Option<String>,
    #[serde(default)]
    pub timeout: bool,
}

fn is_settled_for_notify(rec: &Value) -> bool {
    rec.get("state").and_then(Value::as_str) == Some("delivered")
        || rec.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) > 0
}

fn build_notified_result(
    id: &str,
    rec: &Value,
    want_term: Option<&str>,
    want_engine: Option<&str>,
) -> DeliverSystemNowResult {
    let got_term = rec
        .get("notifiedTerm")
        .and_then(Value::as_str)
        .or_else(|| rec.get("deliveredTerm").and_then(Value::as_str));
    let got_engine = rec
        .get("notifiedEngine")
        .and_then(Value::as_str)
        .or_else(|| rec.get("deliveredEngine").and_then(Value::as_str));
    let read = rec.get("state").and_then(Value::as_str) == Some("delivered");
    let via = rec
        .get("notifiedVia")
        .and_then(Value::as_str)
        .or_else(|| rec.get("via").and_then(Value::as_str))
        .map(str::to_string);
    if let Some(wt) = want_term {
        match got_term {
            None => {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    notified: true,
                    read,
                    via,
                    code: Some("notified_target_unknown".to_string()),
                    ..Default::default()
                };
            }
            Some(gt) if gt != wt => {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    notified: true,
                    read,
                    via,
                    code: Some("notified_target_mismatch".to_string()),
                    ..Default::default()
                };
            }
            _ => {}
        }
    }
    if let Some(we) = want_engine {
        match got_engine {
            None => {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    notified: true,
                    read,
                    via,
                    code: Some("notified_target_unknown".to_string()),
                    ..Default::default()
                };
            }
            Some(ge) if ge != we => {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    notified: true,
                    read,
                    via,
                    code: Some("notified_target_mismatch".to_string()),
                    ..Default::default()
                };
            }
            _ => {}
        }
    }
    DeliverSystemNowResult {
        ok: true,
        id: Some(id.to_string()),
        notified: true,
        read,
        via,
        ..Default::default()
    }
}

/// Polling step (ms) inside [`deliver_system_now`] wait loops.
const SYSTEM_NOW_POLL_MS: u64 = 200;
/// Freshness window (ms) for another courier's `attemptInFlight` stamp.
const ATTEMPT_IN_FLIGHT_FRESH_MS: i64 = 10_000;

fn is_attempt_active(root: &Path, role: &str, rec: &Value, now_ms: i64) -> bool {
    if rec.get("state").and_then(Value::as_str) == Some("sending") {
        return true;
    }
    if read_deliver_lock(root, role)
        .is_some_and(|lock| deliver_lock_owner_alive(&lock, now_ms))
    {
        return true;
    }
    if let Some(in_flight) = rec.get("attemptInFlight").and_then(Value::as_object) {
        let at = in_flight.get("at").and_then(Value::as_i64).unwrap_or(0);
        let pid = in_flight.get("pid").and_then(Value::as_i64).unwrap_or(0);
        let pid_alive = pid > 0 && Path::new("/proc").join(pid.to_string()).exists();
        if pid_alive && at > 0 && now_ms - at <= ATTEMPT_IN_FLIGHT_FRESH_MS {
            return true;
        }
    }
    false
}

/// Polls `read_mail` in `SYSTEM_NOW_POLL_MS` steps until `id` reaches a terminal
/// state (`dead`, `escalated`, `delivered`/`notified`, or manual hold) or `deadline`.
#[allow(clippy::too_many_arguments)]
fn wait_for_system_letter_settlement(
    ctx: &CourierCtx,
    root: &Path,
    role: &str,
    id: &str,
    want_term: Option<&str>,
    want_engine: Option<&str>,
    deadline_ms: i64,
    fallback_hold: Option<String>,
) -> DeliverSystemNowResult {
    let mut last_hold = fallback_hold;
    loop {
        if let Some(rec) = read_mail(root, role, id) {
            let st = rec.get("state").and_then(Value::as_str).unwrap_or("");
            if st == "dead" {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    dead: rec
                        .get("deadReason")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    ..Default::default()
                };
            }
            if st == "escalated" {
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id.to_string()),
                    hold: Some("escalated".to_string()),
                    ..Default::default()
                };
            }
            if is_settled_for_notify(&rec) {
                return build_notified_result(id, &rec, want_term, want_engine);
            }
            if let Some(hr) = rec.get("holdReason").and_then(Value::as_str) {
                if matches!(
                    hr,
                    "system_notify_manual" | "system_notify_failed" | "manual_clear"
                ) {
                    return DeliverSystemNowResult {
                        ok: false,
                        id: Some(id.to_string()),
                        hold: Some(hr.to_string()),
                        ..Default::default()
                    };
                }
                last_hold = Some(hr.to_string());
            }
        }
        let now = ctx.now_ms();
        if now >= deadline_ms {
            break;
        }
        let step = ((deadline_ms - now) as u64).min(SYSTEM_NOW_POLL_MS);
        ctx.sleep_ms(step.max(1));
    }
    DeliverSystemNowResult {
        ok: false,
        id: Some(id.to_string()),
        hold: last_hold,
        timeout: true,
        ..Default::default()
    }
}

/// Synchronous system-letter delivery (used by rotate / watchdog).
///
/// Implements all legacy guards (`C1451` §二.2 + `C1469` §三.1/§三.3):
/// - panics are caught and converted into a structured failure result;
/// - `dead`/`escalated` take precedence over `notifiedAt > 0`;
/// - `claimed`/`sending` wait-only loop up to `await_ms`;
/// - `rotating` guard returns `hold` without writing to disk (`apply_hold`);
/// - sibling `system_notify_manual`/`system_notify_failed` hold merge;
/// - `!active && !due` returns `retry_wait` immediately; `active` waits up to `await_ms`;
/// - stamps `lastNotifyAttemptAt` + `attemptInFlight` (RAII Drop) before `check_gate`;
/// - gate `hold` applies hold and returns immediately (no 60s wait);
/// - polls up to `await_ms` after delivery until settled/dead/timeout.
pub fn deliver_system_now(
    ctx: &CourierCtx,
    role: &str,
    signed_text: &str,
    opts: &DeliverSystemNowOpts,
) -> DeliverSystemNowResult {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        deliver_system_now_inner(ctx, role, signed_text, opts)
    })) {
        Ok(res) => res,
        Err(_) => DeliverSystemNowResult {
            ok: false,
            error: Some("internal_panic".to_string()),
            ..Default::default()
        },
    }
}

fn deliver_system_now_inner(
    ctx: &CourierCtx,
    role: &str,
    signed_text: &str,
    opts: &DeliverSystemNowOpts,
) -> DeliverSystemNowResult {
    let Some(root) = ctx.root.as_deref() else {
        return DeliverSystemNowResult {
            ok: false,
            error: Some("no_root".to_string()),
            ..Default::default()
        };
    };
    if role.trim().is_empty() {
        return DeliverSystemNowResult {
            ok: false,
            error: Some("bad_args".to_string()),
            ..Default::default()
        };
    }
    let id_ctx = ctx.identity_ctx();
    let start_ms = ctx.now_ms();
    let deadline_ms = start_ms.saturating_add(opts.await_ms as i64);
    let mut want_term = opts.term.clone();
    let mut want_engine = opts.engine.clone();

    let id = if let Some(ref existing_id) = opts.enqueued_id {
        let Some(existing) = read_mail(root, role, existing_id) else {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                code: Some("unknown_id".to_string()),
                ..Default::default()
            };
        };
        let letter_term = existing
            .get("targetTerm")
            .and_then(Value::as_str)
            .map(str::to_string);
        let letter_engine = existing
            .get("targetEngine")
            .and_then(Value::as_str)
            .map(str::to_string);
        if (letter_term.is_some() && want_term.is_some() && letter_term != want_term)
            || (letter_engine.is_some() && want_engine.is_some() && letter_engine != want_engine)
        {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                code: Some("target_mismatch".to_string()),
                ..Default::default()
            };
        }
        want_term = letter_term.or(want_term);
        want_engine = letter_engine.or(want_engine);
        let st = existing.get("state").and_then(Value::as_str).unwrap_or("");
        // C1469 §三.1: `dead` / `escalated` take precedence over `notifiedAt > 0`.
        if st == "dead" {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                dead: existing
                    .get("deadReason")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                ..Default::default()
            };
        }
        if st == "escalated" {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                hold: Some("escalated".to_string()),
                ..Default::default()
            };
        }
        if st == "delivered" || existing.get("notifiedAt").and_then(Value::as_i64).unwrap_or(0) > 0
        {
            return build_notified_result(
                existing_id,
                &existing,
                want_term.as_deref(),
                want_engine.as_deref(),
            );
        }
        // C1451 §二.2(a): another courier already claimed/is sending this letter -> wait only, never double-send.
        if st == "claimed" || st == "sending" {
            let res = wait_for_system_letter_settlement(
                ctx,
                root,
                role,
                existing_id,
                want_term.as_deref(),
                want_engine.as_deref(),
                deadline_ms,
                Some(st.to_string()),
            );
            prune_expired_breakers(&id_ctx, false);
            return res;
        }
        let hr = existing
            .get("holdReason")
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(
            hr,
            "system_notify_manual" | "system_notify_failed" | "manual_clear"
        ) {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                hold: Some(hr.to_string()),
                ..Default::default()
            };
        }
        // W4-B B#7 + C1451 §二.2(b): non-passable letters cannot bypass awaiting_rotate or rotating via enqueued_id.
        let roster_member = parse_roster(root)
            .ok()
            .and_then(|r| r.members.into_iter().find(|m| m.role == role));
        let cur_native = roster_member.as_ref().and_then(|m| m.native_id.clone());
        let passable = existing.get("from").and_then(Value::as_str) == Some("human")
            || (existing.get("system").and_then(Value::as_bool) == Some(true)
                && is_rotate_passable_letter(&existing));
        let awaiting_now = is_seat_hold_active_for_rotate_with_env(
            root,
            role,
            cur_native.as_deref(),
            &ctx.env,
            true,
        );
        if awaiting_now && !passable {
            return DeliverSystemNowResult {
                ok: false,
                id: Some(existing_id.clone()),
                hold: Some("awaiting_rotate".to_string()),
                ..Default::default()
            };
        }
        if !passable {
            let check_term = want_term
                .as_deref()
                .or_else(|| roster_member.as_ref().and_then(|m| m.hc_term.as_deref()))
                .unwrap_or("");
            let labels = if !check_term.is_empty() && check_term != "—" {
                safe_get_async(&id_ctx, check_term)
                    .as_ok()
                    .map(|g| g.terminal.labels.clone())
                    .unwrap_or_default()
            } else {
                Map::new()
            };
            if let Some(rot) = (ctx.rotating_state_safe)(root, role, &labels) {
                // C1469 §三.1: rotating returns `hold` without mutating disk (`apply_hold`).
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(existing_id.clone()),
                    hold: Some(rot),
                    ..Default::default()
                };
            }
        }
        existing_id.clone()
    } else {
        if signed_text.trim().is_empty() {
            return DeliverSystemNowResult {
                ok: false,
                error: Some("bad_args".to_string()),
                ..Default::default()
            };
        }
        if let Some(ref wt) = want_term.clone()
            && !is_terminal_circuit_open(&id_ctx, wt)
        {
            let g_res = safe_get_async(&id_ctx, wt);
            if !g_res.is_circuit_open() {
                match g_res.as_ok() {
                    Some(g) if g.terminal.state.as_deref() == Some("live") => {
                        want_term = Some(pane_term(
                            g.terminal.address.as_deref(),
                            g.terminal.name.as_deref(),
                            wt,
                        ));
                    }
                    _ => {
                        return DeliverSystemNowResult {
                            ok: false,
                            error: Some("target_unresolved".to_string()),
                            ..Default::default()
                        };
                    }
                }
            }
        }
        // C1492 §三.1 (mirrors legacy `flow.mjs:944-951, 1094`): ALWAYS enqueue
        // new system mail first so a rotating/awaiting_rotate seat never drops
        // the letter; rotating hold is applied right after enqueueing.
        let eq = EnqueueMailRequest {
            from: opts.from.clone(),
            to: role.to_string(),
            msg_type: opts.msg_type.clone(),
            system: true,
            signed: signed_text.to_string(),
            now: Some(ctx.now_ms()),
            target_term: want_term.clone(),
            target_engine: want_engine.clone(),
            session_scoped: opts.session_scoped,
            bound_native_id: opts.bound_native_id.clone(),
            urgent: opts.urgent,
            fresh_pre_captured_id: opts.fresh_pre_captured_id.clone(),
            ..Default::default()
        };
        match enqueue_mail(root, &eq) {
            Ok(res) => res.id,
            Err(e) => {
                return DeliverSystemNowResult {
                    ok: false,
                    error: Some(e.to_string()),
                    ..Default::default()
                };
            }
        }
    };

    let member = parse_roster(root)
        .ok()
        .and_then(|r| r.members.into_iter().find(|m| m.role == role));
    let Some(mut effective_member) = member else {
        let letter =
            read_mail(root, role, &id).unwrap_or_else(|| json!({"id": id, "from": opts.from}));
        settle_dead_with_reason(root, role, &[letter], "no_route", ctx.now_ms());
        prune_expired_breakers(&id_ctx, false);
        return DeliverSystemNowResult {
            ok: false,
            id: Some(id),
            dead: Some("no_route".to_string()),
            ..Default::default()
        };
    };
    if let Some(ref we) = want_engine {
        effective_member.engine = Some(we.clone());
    }
    if let Some(ref wt) = want_term {
        effective_member.hc_term = Some(wt.clone());
    }

    // C1492 §三.1: for newly enqueued non-passable system mail encountering
    // awaiting_rotate / rotating, apply hold on the enqueued letter and return
    // immediately with `timeout: true` so later courier ticks deliver it.
    if opts.enqueued_id.is_none() {
        let synthetic = json!({
            "from": opts.from,
            "system": true,
            "type": opts.msg_type,
        });
        let passable = opts.from == "human" || is_rotate_passable_letter(&synthetic);
        if !passable {
            if is_seat_hold_active_for_rotate_with_env(
                root,
                role,
                effective_member.native_id.as_deref(),
                &ctx.env,
                true,
            ) {
                let _ = apply_hold(
                    root,
                    role,
                    &id,
                    "awaiting_rotate",
                    Some(ctx.now_ms()),
                    Map::new(),
                );
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    hold: Some("awaiting_rotate".to_string()),
                    timeout: true,
                    ..Default::default()
                };
            }
            let check_term = effective_member.hc_term.as_deref().unwrap_or("");
            let labels = if !check_term.is_empty() && check_term != "—" {
                safe_get_async(&id_ctx, check_term)
                    .as_ok()
                    .map(|g| g.terminal.labels.clone())
                    .unwrap_or_default()
            } else {
                Map::new()
            };
            if let Some(rot) = (ctx.rotating_state_safe)(root, role, &labels) {
                let _ = apply_hold(root, role, &id, &rot, Some(ctx.now_ms()), Map::new());
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    hold: Some(rot),
                    timeout: true,
                    ..Default::default()
                };
            }
        }
    }

    // C1451 §二.2(c): sibling `system_notify_manual` / `system_notify_failed` hold merge.
    let sibling_sys_hold = list_queue(root, role).into_iter().find_map(|l| {
        if l.get("id").and_then(Value::as_str) == Some(id.as_str()) {
            return None;
        }
        let hr = l.get("holdReason").and_then(Value::as_str)?;
        if hr == "system_notify_manual" || hr == "system_notify_failed" {
            Some(hr.to_string())
        } else {
            None
        }
    });
    if let Some(reason) = sibling_sys_hold {
        let _ = apply_hold(root, role, &id, &reason, Some(ctx.now_ms()), Map::new());
        prune_expired_breakers(&id_ctx, false);
        return DeliverSystemNowResult {
            ok: false,
            id: Some(id),
            hold: Some(reason),
            ..Default::default()
        };
    }

    // C1451 §二.2(d) + C1469 §三.1: wait for an active attempt up to `deadline_ms`,
    // but return `retry_wait` IMMEDIATELY when `!active && !due`.
    let eng = effective_member.engine.as_deref().unwrap_or("").to_string();
    let retry_ms = resolve_engine_retry_ms(ctx, &eng);
    let letter = loop {
        let cur = read_mail(root, role, &id);
        if let Some(ref l) = cur {
            let st = l.get("state").and_then(Value::as_str).unwrap_or("");
            if st == "dead" {
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    dead: l
                        .get("deadReason")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    ..Default::default()
                };
            }
            if st == "escalated" {
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    hold: Some("escalated".to_string()),
                    ..Default::default()
                };
            }
            if is_settled_for_notify(l) {
                prune_expired_breakers(&id_ctx, false);
                return build_notified_result(&id, l, want_term.as_deref(), want_engine.as_deref());
            }
            let now = ctx.now_ms();
            let active = is_attempt_active(root, role, l, now);
            let due = attempt_due(l, now, retry_ms);
            if !active && due {
                break cur;
            }
            if !active && !due {
                let hold_reason = l
                    .get("holdReason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("retry_wait")
                    .to_string();
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    hold: Some(hold_reason),
                    timeout: true,
                    ..Default::default()
                };
            }
            if now >= deadline_ms {
                prune_expired_breakers(&id_ctx, false);
                return DeliverSystemNowResult {
                    ok: false,
                    id: Some(id),
                    hold: Some("attempt_active".to_string()),
                    timeout: true,
                    ..Default::default()
                };
            }
            let step = ((deadline_ms - now) as u64).min(SYSTEM_NOW_POLL_MS);
            ctx.sleep_ms(step.max(1));
        } else {
            break cur;
        }
    };

    let reg = ctx.registry();
    let req_scr = engine_requires_gate_screen(&ctx.mail_spec_for(&eng), &reg);
    let batch_slice: Vec<Value> = letter.into_iter().collect();

    // C1451 §二.2(e): stamp `lastNotifyAttemptAt` + `attemptInFlight` (RAII Drop) BEFORE gate.
    let attempt_ts = ctx.now_ms();
    let _attempt_guard = AttemptInFlightGuard::stamp(root, role, &batch_slice, attempt_ts);

    let gate = check_gate(
        &id_ctx,
        Some(&effective_member),
        &CheckGateOpts {
            system_only: true,
            letters: Some(&batch_slice),
            require_screen: req_scr,
        },
    );
    if let Some(ref dead_reason) = gate.dead {
        settle_dead_with_reason(root, role, &batch_slice, dead_reason, ctx.now_ms());
        prune_expired_breakers(&id_ctx, false);
        return DeliverSystemNowResult {
            ok: false,
            id: Some(id),
            dead: Some(dead_reason.clone()),
            ..Default::default()
        };
    }
    if let Some(h) = gate.hold {
        // C1469 §三.1 + C1492 §三.2: apply hold and return immediately with `timeout: true`.
        let _ = apply_hold(root, role, &id, &h, Some(ctx.now_ms()), Map::new());
        drop(_attempt_guard);
        prune_expired_breakers(&id_ctx, false);
        return DeliverSystemNowResult {
            ok: false,
            id: Some(id),
            hold: Some(h),
            timeout: true,
            ..Default::default()
        };
    }
    if let Some(t) = gate.term {
        effective_member.hc_term = Some(t);
    }

    let batch_res = deliver_via_channels_with_opts(
        ctx,
        root,
        &effective_member,
        &batch_slice,
        DeliverViaOpts { allow_manual_clear: false, gate_status: gate.status.as_ref(), already_locked: false, own_attempt_at: Some(attempt_ts), notify_mode: NotifyMarkMode::Default },
    );
    drop(_attempt_guard);
    // C1451 §二.2(f): poll until settled / dead / escalated / `await_ms` deadline.
    let res = wait_for_system_letter_settlement(
        ctx,
        root,
        role,
        &id,
        want_term.as_deref(),
        want_engine.as_deref(),
        deadline_ms,
        batch_res.hold,
    );
    prune_expired_breakers(&id_ctx, false);
    res
}

// ---------- recover_in_flight ----------

fn clear_orphan_mail_labels(ctx: &CourierCtx, out: &mut RecoveryOutcome) -> HashMap<String, String> {
    let mut addresses = HashMap::new();
    let Some(root) = ctx.root.as_deref() else {
        return addresses;
    };
    let Ok(roster) = parse_roster(root) else {
        return addresses;
    };
    let id_ctx = ctx.identity_ctx();
    let transport = ctx.screen_transport();
    for m in &roster.members {
        let Some(hc_term) = m
            .hc_term
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty() && *t != "—")
        else {
            continue;
        };
        if is_terminal_circuit_open(&id_ctx, hc_term) {
            continue;
        }
        let Some(g) = safe_get_async(&id_ctx, hc_term).as_ok().cloned() else {
            continue;
        };
        let term = pane_term(
            g.terminal.address.as_deref(),
            g.terminal.name.as_deref(),
            hc_term,
        );
        addresses.insert(m.role.clone(), term.clone());
        if is_terminal_circuit_open(&id_ctx, &term) {
            continue;
        }
        let reason = g
            .terminal
            .labels
            .get(crate::pty_lock::PTY_LOCK_LABEL)
            .and_then(Value::as_str)
            .unwrap_or("");
        let mail_phase = g
            .terminal
            .labels
            .get(crate::constants::MAIL_PHASE_LABEL)
            .and_then(Value::as_str)
            .unwrap_or("");
        if !reason.starts_with("mail:") && mail_phase.is_empty() {
            continue;
        }
        if read_deliver_lock(root, &m.role)
            .is_some_and(|rec| deliver_lock_owner_alive(&rec, ctx.now_ms()))
        {
            continue;
        }
        let _ = release_pty_lock_labels(&*transport, &term);
        clear_ttl_label(&*transport, &term);
        set_mail_phase_labels(&*transport, &term, "", 0);
        out.labels_cleared += 1;
    }
    addresses
}

/// Crash recovery: clears orphan `mail:` labels, reconciles stale `sending`
/// letters past `STUCK_SENDING_MS`, and recovers/cards unowned stashes.
pub fn recover_in_flight(ctx: &CourierCtx) -> RecoveryOutcome {
    let Some(root) = ctx.root.as_deref() else {
        return RecoveryOutcome {
            skipped: Some("no_root".to_string()),
            ..Default::default()
        };
    };
    let mut out = RecoveryOutcome::default();
    let addresses = clear_orphan_mail_labels(ctx, &mut out);
    let roster = parse_roster(root).ok();
    let id_ctx = ctx.identity_ctx();
    let transport = ctx.screen_transport();
    let stash_deps = ctx.stash_deps();

    for role in list_mail_roles(root) {
        let member = roster
            .as_ref()
            .and_then(|r| r.members.iter().find(|m| m.role == role));
        let term = addresses.get(&role).cloned().or_else(|| {
            member
                .and_then(|m| m.hc_term.as_deref())
                .filter(|t| !t.is_empty() && *t != "—")
                .map(str::to_string)
        });
        let engine = member
            .and_then(|m| m.engine.as_deref())
            .unwrap_or("")
            .to_string();

        for letter in list_queue(root, &role) {
            if letter.get("state").and_then(Value::as_str) != Some("sending") {
                continue;
            }
            let Some(id) = letter.get("id").and_then(Value::as_str) else {
                continue;
            };
            let qpath = root
                .join("work")
                .join("mail")
                .join(&role)
                .join("queue")
                .join(format!("{id}.json"));
            // C1451 §二.5: skip when file mtime cannot be read (never default to 0).
            let Ok(orig_mtime) = fs::metadata(&qpath).and_then(|m| m.modified()) else {
                continue;
            };
            let Ok(dur) = orig_mtime.duration_since(UNIX_EPOCH) else {
                continue;
            };
            let mtime_ms = dur.as_millis() as i64;
            if ctx.now_ms() - mtime_ms <= STUCK_SENDING_MS as i64 {
                continue;
            }
            // C1451 §二.5: resolve `targetTerm` via `safe_get_async` to pane address
            // before checking the circuit breaker.
            let raw_target_term = letter
                .get("targetTerm")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let letter_term = match raw_target_term {
                Some(tt) => {
                    if let Some(g) = safe_get_async(&id_ctx, tt).as_ok() {
                        Some(pane_term(
                            g.terminal.address.as_deref(),
                            g.terminal.name.as_deref(),
                            tt,
                        ))
                    } else {
                        Some(tt.to_string())
                    }
                }
                None => term.clone(),
            };
            let letter_engine = letter
                .get("targetEngine")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&engine);
            let nid = letter.get("notificationId").and_then(Value::as_str);
            let marker = nid
                .map(notification_marker)
                .unwrap_or_else(|| letter_marker(id));
            let circuit_open = letter_term
                .as_deref()
                .is_some_and(|t| is_terminal_circuit_open(&id_ctx, t));
            let history = if !circuit_open {
                letter_term
                    .as_deref()
                    .and_then(|t| read_history(&*transport, t))
            } else {
                None
            };
            let current_screen = if !circuit_open
                && history.as_deref().is_some_and(|h| h.contains(&marker))
            {
                letter_term.as_deref().and_then(|t| {
                    let scr = read_plain_text(&*transport, t);
                    if scr.error.is_none() && scr.complete {
                        Some(scr.text)
                    } else {
                        None
                    }
                })
            } else {
                None
            };
            let found = !circuit_open
                && history.as_deref().is_some()
                && current_screen.as_deref().is_some()
                && history_marker_outside_screen(
                    history.as_deref().unwrap_or(""),
                    current_screen.as_deref(),
                    letter_engine,
                    &marker,
                );
            if found {
                let via = letter.get("via").and_then(Value::as_str).unwrap_or("pty");
                let nid_owned = nid
                    .map(str::to_string)
                    .unwrap_or_else(|| next_notification_id(Some(ctx.now_ms())));
                mark_letters_notified(
                    root,
                    &role,
                    std::slice::from_ref(&letter),
                    &MarkNotifiedOpts {
                        notification_id: &nid_owned,
                        now_ms: ctx.now_ms(),
                        via,
                        term: letter_term.as_deref().unwrap_or(""),
                        engine: letter_engine,
                        queued: false,
                        log_reason: None,
                    },
                );
                record_notify_trail(root, &role, std::slice::from_ref(&letter), via);
                out.notified.push(id.to_string());
            } else if matches!(
                letter.get("holdReason").and_then(Value::as_str),
                Some("send_uncertain") | Some("send_attempting")
            ) {
                let existing_hs = letter
                    .get("holdSince")
                    .and_then(Value::as_i64)
                    .filter(|&n| n > 0);
                let hold_since = existing_hs.unwrap_or_else(|| ctx.now_ms());
                if letter.get("holdReason").and_then(Value::as_str) == Some("send_attempting") {
                    let mut patch = Map::new();
                    patch.insert("state".into(), Value::String("sending".into()));
                    patch.insert("holdReason".into(), Value::String("send_uncertain".into()));
                    patch.insert("holdSince".into(), Value::from(hold_since));
                    if transition_queued(root, &role, id, patch, None).is_some() {
                        let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
                        let _ = append_mail_log(
                            root,
                            &role,
                            "hold",
                            LogFields {
                                from,
                                to: &role,
                                id,
                                reason: "send_uncertain",
                                now: Some(ctx.now_ms()),
                                extra: "",
                            },
                            None,
                        );
                    }
                } else if existing_hs.is_none() {
                    let mut patch = Map::new();
                    patch.insert("holdSince".into(), Value::from(hold_since));
                    if transition_queued(root, &role, id, patch, None).is_some() {
                        // C1451 §二.5: preserve original mtime after backfilling `holdSince`.
                        let _ = fs::File::options()
                            .write(true)
                            .open(&qpath)
                            .and_then(|f| f.set_modified(orig_mtime));
                    }
                }
            } else if !circuit_open {
                let attempts = letter.get("attempts").and_then(Value::as_u64).unwrap_or(0);
                let mut patch = Map::new();
                patch.insert("state".into(), Value::String("queued".into()));
                patch.insert("attempts".into(), Value::from(attempts + 1));
                patch.insert("holdReason".into(), Value::String("sending_stale".into()));
                if transition_queued(root, &role, id, patch, None).is_some() {
                    let from = letter.get("from").and_then(Value::as_str).unwrap_or("");
                    let _ = append_mail_log(
                        root,
                        &role,
                        "hold",
                        LogFields {
                            from,
                            to: &role,
                            id,
                            reason: "sending_stale",
                            now: Some(ctx.now_ms()),
                            extra: "",
                        },
                        None,
                    );
                    out.requeued.push(id.to_string());
                }
            }
        }

        // Stash recovery when no live delivery lock owns the mailbox.
        if read_deliver_lock(root, &role)
            .is_some_and(|rec| deliver_lock_owner_alive(&rec, ctx.now_ms()))
        {
            continue;
        }
        let mut cached_labels: Option<Map<String, Value>> = None;
        for s in list_stashes(root, &role) {
            let st = s.meta.state.as_str();
            if st != "stashed" && st != "pending_restore" {
                continue;
            }
            if s.meta.deferred_by.as_deref() == Some("rotate") {
                let labels = cached_labels.get_or_insert_with(|| {
                    term.as_deref()
                        .and_then(|t| safe_get_async(&id_ctx, t).as_ok().cloned())
                        .map(|g| g.terminal.labels)
                        .unwrap_or_default()
                });
                if (ctx.rotating_state_safe)(root, &role, labels).as_deref() == Some("rotating") {
                    continue;
                }
            }
            let state_patch = |st_val: &str| {
                let mut m = Map::new();
                m.insert("state".into(), Value::String(st_val.to_string()));
                m
            };
            let s_engine = stash_engine(&s, &engine);
            if s.meta.confirmed_draft != Some(true)
                && is_placeholder(&s.text, &get_input_spec(&s_engine))
            {
                let _ = update_stash_meta(root, &role, &s.stash_id, &state_patch("card"));
                let _ = append_mail_log(
                    root,
                    &role,
                    "card",
                    LogFields {
                        from: "",
                        to: &role,
                        id: &s.stash_id,
                        reason: "unconfirmed_placeholder",
                        now: Some(ctx.now_ms()),
                        extra: "",
                    },
                    None,
                );
                out.carded.push(s.stash_id);
                continue;
            }
            let s_term = stash_pane_term(
                &stash_deps,
                &s,
                term.as_deref(),
                member.and_then(|m| m.hc_term.as_deref()).unwrap_or(""),
            );
            let Some(s_term) = s_term else {
                let _ = update_stash_meta(root, &role, &s.stash_id, &state_patch("card"));
                let _ = append_mail_log(
                    root,
                    &role,
                    "card",
                    LogFields {
                        from: "",
                        to: &role,
                        id: &s.stash_id,
                        reason: "no_term",
                        now: Some(ctx.now_ms()),
                        extra: "",
                    },
                    None,
                );
                out.carded.push(s.stash_id);
                continue;
            };
            if is_terminal_circuit_open(&id_ctx, &s_term) {
                continue;
            }
            let scr = read_screen_pair(&*transport, &s_term, &s_engine);
            if scr.error.as_deref() == Some("circuit_open")
                || is_terminal_circuit_open(&id_ctx, &s_term)
            {
                continue;
            }
            let rec_state = scr.rec.state.as_str();
            if scr.error.is_none() && matches!(rec_state, "ready" | "placeholder") {
                let pr = paste_draft_verified(
                    &*transport,
                    &s_term,
                    &s_engine,
                    &get_input_spec(&s_engine),
                    &s.text,
                );
                if pr.ok && matches!(pr.verified_via.as_deref(), Some("exact" | "collapsed")) {
                    delete_stash_files(root, &role, &s.stash_id);
                    let reason = if pr.verified_via.as_deref() == Some("collapsed") {
                        "recovered_fold_restored"
                    } else {
                        "recovered_restored"
                    };
                    let _ = append_mail_log(
                        root,
                        &role,
                        "stash_deleted",
                        LogFields {
                            from: "",
                            to: &role,
                            id: &s.stash_id,
                            reason,
                            now: Some(ctx.now_ms()),
                            extra: "",
                        },
                        None,
                    );
                    out.restored.push(s.stash_id);
                    continue;
                }
                if pr.reason.as_deref() == Some("paste_failed")
                    || pr.phase.as_deref() == Some("precheck")
                {
                    let _ = update_stash_meta(
                        root,
                        &role,
                        &s.stash_id,
                        &state_patch("pending_restore"),
                    );
                    let r = sanitize_reason_code(pr.reason.as_deref().unwrap_or("paste_failed"));
                    let _ = append_mail_log(
                        root,
                        &role,
                        "restore_fail",
                        LogFields {
                            from: "",
                            to: &role,
                            id: &s.stash_id,
                            reason: &r,
                            now: Some(ctx.now_ms()),
                            extra: "",
                        },
                        None,
                    );
                    continue;
                }
                let _ = update_stash_meta(root, &role, &s.stash_id, &state_patch("card"));
                let reason = if matches!(
                    pr.reason.as_deref(),
                    Some("read_failed") | Some("read_incomplete")
                ) {
                    "verify_read_failed"
                } else {
                    "mismatch"
                };
                let _ = append_mail_log(
                    root,
                    &role,
                    "card",
                    LogFields {
                        from: "",
                        to: &role,
                        id: &s.stash_id,
                        reason,
                        now: Some(ctx.now_ms()),
                        extra: "",
                    },
                    None,
                );
                out.carded.push(s.stash_id);
                continue;
            }
            let _ = update_stash_meta(root, &role, &s.stash_id, &state_patch("card"));
            let box_reason = if scr.error.is_some() {
                "read_failed".to_string()
            } else {
                format!("box_{rec_state}")
            };
            let _ = append_mail_log(
                root,
                &role,
                "card",
                LogFields {
                    from: "",
                    to: &role,
                    id: &s.stash_id,
                    reason: &box_reason,
                    now: Some(ctx.now_ms()),
                    extra: "",
                },
                None,
            );
            out.carded.push(s.stash_id);
        }
    }
    out
}

// ---------- manual_send ----------

/// Output of [`manual_send`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualSendResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<String>,
    #[serde(default)]
    pub notified: Vec<String>,
    #[serde(default)]
    pub restored: usize,
}

/// Manual send after `CLEAR_FAILED` (portal 【投递信件】 button): verifies the
/// input box is ready/placeholder, delivers pane-owned queued letters (including
/// `holdReason == "manual_clear"`), and restores any `manual_clear` stashes for
/// that pane. Panics are caught and returned as a structured failure (`C1469` §三.3).
pub fn manual_send(ctx: &CourierCtx, pane_id: &str, role_opt: Option<&str>) -> ManualSendResult {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manual_send_inner(ctx, pane_id, role_opt)
    })) {
        Ok(res) => res,
        Err(_) => ManualSendResult {
            ok: false,
            error: Some("internal_panic".to_string()),
            ..Default::default()
        },
    }
}

fn manual_send_inner(ctx: &CourierCtx, pane_id: &str, role_opt: Option<&str>) -> ManualSendResult {
    let Some(root) = ctx.root.as_deref() else {
        return ManualSendResult {
            ok: false,
            error: Some("no_root".to_string()),
            ..Default::default()
        };
    };
    let id = pane_id.trim();
    if id.is_empty() || id.starts_with('-') {
        return ManualSendResult {
            ok: false,
            error: Some("no_route".to_string()),
            ..Default::default()
        };
    }
    let id_ctx = ctx.identity_ctx();
    let roster = match parse_roster(root) {
        Ok(r) => r,
        Err(e) => {
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some(e.to_string()),
                ..Default::default()
            };
        }
    };

    let mut member: Option<RosterMember> = None;
    let mut term = id.to_string();
    let mut roster_pane: Option<String> = None;

    if let Some(role) = role_opt {
        member = roster.members.iter().find(|m| m.role == role).cloned();
        let Some(ref m) = member else {
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some("no_route".to_string()),
                ..Default::default()
            };
        };
        if is_terminal_circuit_open(&id_ctx, &term) {
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some("not_empty".to_string()),
                state: Some("circuit_open".to_string()),
                ..Default::default()
            };
        }
        let roster_key = m.hc_term.as_deref().unwrap_or("");
        if let Some(g) = safe_get_async(&id_ctx, &term).as_ok() {
            let is_roster = term == roster_key
                || g.terminal.name.as_deref() == Some(roster_key)
                || g.terminal.address.as_deref() == Some(roster_key);
            if is_roster {
                roster_pane = Some(term.clone());
            }
        }
    } else if let Some(m) = roster
        .members
        .iter()
        .find(|m| m.hc_term.as_deref() == Some(id))
        .cloned()
    {
        if let Some(g) = safe_get_async(&id_ctx, id).as_ok() {
            term = pane_term(
                g.terminal.address.as_deref(),
                g.terminal.name.as_deref(),
                id,
            );
            roster_pane = Some(term.clone());
        }
        member = Some(m);
    } else {
        for m in &roster.members {
            let Some(mt) = m
                .hc_term
                .as_deref()
                .filter(|t| !t.is_empty() && *t != "—")
            else {
                continue;
            };
            if let Some(g) = safe_get_async(&id_ctx, mt).as_ok() {
                let addr = pane_term(
                    g.terminal.address.as_deref(),
                    g.terminal.name.as_deref(),
                    mt,
                );
                if addr == id {
                    term = addr.clone();
                    roster_pane = Some(addr);
                    member = Some(m.clone());
                    break;
                }
            }
        }
    }

    let Some(mut m) = member else {
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult {
            ok: false,
            error: Some("no_route".to_string()),
            ..Default::default()
        };
    };
    if is_terminal_circuit_open(&id_ctx, &term) {
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult {
            ok: false,
            error: Some("not_empty".to_string()),
            state: Some("circuit_open".to_string()),
            ..Default::default()
        };
    }
    let roster_pane_str = roster_pane.unwrap_or_else(|| {
        m.hc_term
            .as_deref()
            .and_then(|t| safe_get_async(&id_ctx, t).as_ok().map(|g| {
                pane_term(
                    g.terminal.address.as_deref(),
                    g.terminal.name.as_deref(),
                    t,
                )
            }))
            .or_else(|| m.hc_term.clone())
            .unwrap_or_default()
    });

    // C1451 §二.4: 4-level engine resolution:
    // 1) live pane process inspection (`detect_live_pane_engine`);
    // 2) queued letter `targetEngine` (preferring `manual_clear` letters for this pane);
    // 3) existing `manual_clear` stash `engine` for this pane;
    // 4) roster `m.engine`.
    let stash_deps = ctx.stash_deps();
    let live_engine = safe_get_async(&id_ctx, &term)
        .as_ok()
        .and_then(detect_live_pane_engine);
    let queue_snapshot = list_queue(root, &m.role);
    let queued_engine = {
        let mut manual_hit: Option<String> = None;
        let mut any_hit: Option<String> = None;
        for l in &queue_snapshot {
            let te = l
                .get("targetEngine")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(te) = te else {
                continue;
            };
            let target = crate::steps::stash::LetterTarget {
                target_term: l
                    .get("targetTerm")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                target_engine: te.to_string(),
            };
            if !letter_belongs_to_pane(&stash_deps, &target, &term, te, &roster_pane_str) {
                continue;
            }
            if l.get("holdReason").and_then(Value::as_str) == Some("manual_clear") {
                manual_hit = Some(te.to_string());
                break;
            }
            if any_hit.is_none() {
                any_hit = Some(te.to_string());
            }
        }
        manual_hit.or(any_hit)
    };
    let stash_eng = list_stashes(root, &m.role).into_iter().find_map(|s| {
        if s.meta.state != "manual_clear" {
            return None;
        }
        let s_term = stash_pane_term(
            &stash_deps,
            &s,
            Some(&roster_pane_str),
            m.hc_term.as_deref().unwrap_or(""),
        );
        if s_term.as_deref() == Some(term.as_str()) {
            s.meta
                .engine
                .filter(|e| !e.trim().is_empty())
        } else {
            None
        }
    });
    let engine = live_engine
        .or(queued_engine)
        .or(stash_eng)
        .unwrap_or_else(|| m.engine.clone().unwrap_or_default());
    m.hc_term = Some(term.clone());
    m.engine = Some(engine.clone());
    if let Err(reason) = check_formal_seat_engine(Some(&engine)) {
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult { ok: false, error: Some(reason), ..Default::default() };
    }

    let transport = ctx.screen_transport();
    let scr = read_screen_pair(&*transport, &term, &engine);
    let rec_state = scr.rec.state.as_str();
    if scr.error.is_some() || !matches!(rec_state, "ready" | "placeholder") {
        let st = if scr.error.as_deref() == Some("circuit_open") {
            "circuit_open".to_string()
        } else if scr.error.is_some() {
            "read_failed".to_string()
        } else {
            rec_state.to_string()
        };
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult {
            ok: false,
            error: Some("not_empty".to_string()),
            state: Some(st),
            ..Default::default()
        };
    }

    // C1451 §二.4 + C1469 §一.4 (verbatim mirror of `scripts/mail/flow.mjs:1495-1549`):
    // When screen reports `placeholder`, acquire `PaneLockSession`, re-read screen
    // inside the lock (`draft` -> `not_empty`), verify `action_copy` matches
    // `stable_text(snap.rec.draft_text)`, abort without clearing if `stash_draft`
    // fails, and keep the SAME continuous lock across clear -> delivery -> restore.
    let lock_backend = M1bPaneLockBackend::new(ctx.runtime_hooks());
    let mut probe_ctx = ChannelContext::new(&engine, PayloadKind::MailNotify, "");
    probe_ctx.project_root = ctx.project_root.clone().or_else(|| ctx.root.clone());
    probe_ctx.cwd = probe_ctx.project_root.clone();
    probe_ctx.home_dir = ctx
        .env
        .get("HOME")
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from));
    probe_ctx.role = Some(m.role.clone());
    probe_ctx.seat = Some(m.role.clone());
    probe_ctx.terminal = Some(term.clone());
    probe_ctx.env = ctx.env_btree();
    probe_ctx.hc_runner = Some(HcHook(transport.clone()));

    let mut held_sess: Option<PaneLockSession<'_, M1bPaneLockBackend>> = None;
    let mut promoted_stash_id: Option<String> = None;
    let unlock_held = |slot: &mut Option<PaneLockSession<'_, M1bPaneLockBackend>>,
                       pctx: &ChannelContext,
                       keep_manual: bool| {
        if let Some(mut sess) = slot.take()
            && sess.try_unlock(pctx, keep_manual).is_err()
        {
            let _ = sess.try_unlock(pctx, keep_manual);
        }
    };

    if rec_state == "placeholder" {
        let mut sess = PaneLockSession::new(
            &lock_backend,
            &m.role,
            &term,
            &format!("mail:{}", m.role),
            "手动投递清框探测",
            false,
        );
        if let Err(e) = sess
            .claim(&probe_ctx)
            .and_then(|()| sess.observe(&probe_ctx, true).map(|_| ()))
            .and_then(|()| sess.lock_pty(&probe_ctx).map(|_| ()))
        {
            let _ = sess.try_unlock(&probe_ctx, false);
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some("not_empty".to_string()),
                state: Some(e),
                ..Default::default()
            };
        }
        held_sess = Some(sess);

        // Re-read screen inside lock (flow.mjs:1503-1511).
        let snap = read_screen_pair(&*transport, &term, &engine);
        if snap.error.is_some() {
            let st = if snap.error.as_deref() == Some("circuit_open") {
                "circuit_open".to_string()
            } else {
                "read_failed".to_string()
            };
            unlock_held(&mut held_sess, &probe_ctx, false);
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some("not_empty".to_string()),
                state: Some(st),
                ..Default::default()
            };
        }
        let snap_state = snap.rec.state.as_str();
        if snap_state == "draft" {
            unlock_held(&mut held_sess, &probe_ctx, false);
            prune_expired_breakers(&id_ctx, false);
            return ManualSendResult {
                ok: false,
                error: Some("not_empty".to_string()),
                state: Some("draft".to_string()),
                ..Default::default()
            };
        }
        if snap_state != "ready" {
            if snap_state != "placeholder" {
                unlock_held(&mut held_sess, &probe_ctx, false);
                prune_expired_breakers(&id_ctx, false);
                return ManualSendResult {
                    ok: false,
                    error: Some("not_empty".to_string()),
                    state: Some(snap_state.to_string()),
                    ..Default::default()
                };
            }
            let input_spec = get_input_spec(&engine);
            let mail_spec = ctx.mail_spec_for(&engine);
            if matches_fold_markers(&mail_spec.fold_markers, &snap.rec.draft_text) {
                unlock_held(&mut held_sess, &probe_ctx, false);
                prune_expired_breakers(&id_ctx, false);
                return ManualSendResult {
                    ok: false,
                    error: Some("not_empty".to_string()),
                    state: Some("draft_unrecoverable".to_string()),
                    ..Default::default()
                };
            }
            let input_deps = make_input_deps(&*transport);
            let copied = action_copy(&input_deps, &term, &engine, &input_spec);
            if !copied.ok || stable_text(&copied.text) != stable_text(&snap.rec.draft_text) {
                unlock_held(&mut held_sess, &probe_ctx, false);
                prune_expired_breakers(&id_ctx, false);
                return ManualSendResult {
                    ok: false,
                    error: Some("not_empty".to_string()),
                    state: Some("copy_mismatch".to_string()),
                    ..Default::default()
                };
            }
            // NEVER clear input if `stash_draft` fails (flow.mjs:1519-1522).
            let Some(stashed_id) = stash_draft(
                root,
                &m.role,
                Some(&term),
                &copied.text,
                None,
                Some(&engine),
                ctx.now_ms(),
                Some(false),
            ) else {
                unlock_held(&mut held_sess, &probe_ctx, false);
                prune_expired_breakers(&id_ctx, false);
                return ManualSendResult {
                    ok: false,
                    error: Some("not_empty".to_string()),
                    state: Some("stash_failed".to_string()),
                    ..Default::default()
                };
            };
            let cleared = clear_input(&*transport, &term, &engine, &input_spec, &|| {});
            match cleared {
                Ok(ref tag) if tag == "placeholder_dropped" => {
                    delete_stash_files(root, &m.role, &stashed_id);
                }
                Ok(_) => {
                    let mut p = Map::new();
                    p.insert("confirmedDraft".into(), Value::Bool(true));
                    let _ = update_stash_meta(root, &m.role, &stashed_id, &p);
                    promoted_stash_id = Some(stashed_id);
                }
                Err(code) => {
                    if code == "manual_clear" {
                        let mut p = Map::new();
                        p.insert("confirmedDraft".into(), Value::Bool(true));
                        p.insert("state".into(), Value::String("manual_clear".into()));
                        let _ = update_stash_meta(root, &m.role, &stashed_id, &p);
                        let _ = append_mail_log(
                            root,
                            &m.role,
                            "hold",
                            LogFields {
                                from: "",
                                to: &m.role,
                                id: &stashed_id,
                                reason: "manual_clear",
                                now: Some(ctx.now_ms()),
                                extra: "",
                            },
                            None,
                        );
                    } else if let Some(rec) = read_stash(root, &m.role, &stashed_id) {
                        emergency_restore(&stash_deps, root, &m.role, &term, &engine, &[rec]);
                    }
                    unlock_held(&mut held_sess, &probe_ctx, code == "manual_clear");
                    prune_expired_breakers(&id_ctx, false);
                    return ManualSendResult {
                        ok: false,
                        error: Some("not_empty".to_string()),
                        state: Some(code),
                        ..Default::default()
                    };
                }
            }
        }
    }

    let pane_letters: Vec<Value> = list_queue(root, &m.role)
        .into_iter()
        .filter(|l| {
            let target = crate::steps::stash::LetterTarget {
                target_term: l
                    .get("targetTerm")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                target_engine: l
                    .get("targetEngine")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            };
            letter_belongs_to_pane(&stash_deps, &target, &term, &engine, &roster_pane_str)
        })
        .collect();

    // C1502 #3 + C1509 #1: compare against the initial `queue_snapshot` taken
    // before screen reads/locking so concurrent deliveries that finished while
    // `manual_send` was probing are detected, while explicit re-notify of an
    // unchanged unread letter still proceeds.
    let initial_snapshots: HashMap<String, PickedLetterSnapshot> = queue_snapshot
        .iter()
        .filter_map(|l| {
            l.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), letter_notify_snapshot(l)))
        })
        .collect();
    let now_ms = ctx.now_ms();
    let retry_ms = resolve_engine_retry_ms(ctx, &engine);
    let mut letters: Vec<Value> = Vec::new();
    let mut already_notified_ids: Vec<String> = Vec::new();
    let mut already_uncertain_reason: Option<String> = None;
    for l in pane_letters {
        let picked = l
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| initial_snapshots.get(id).copied())
            .unwrap_or_else(|| letter_notify_snapshot(&l));
        match recheck_letter_under_lock(&l, picked, None, now_ms, retry_ms, true) {
            LetterLockRecheck::Deliverable => letters.push(l),
            LetterLockRecheck::AlreadyNotified { .. } => {
                if let Some(lid) = l.get("id").and_then(Value::as_str) {
                    already_notified_ids.push(lid.to_string());
                }
            }
            LetterLockRecheck::AlreadyUncertain { reason } => {
                if already_uncertain_reason.is_none() {
                    already_uncertain_reason = Some(reason);
                }
            }
            LetterLockRecheck::NotDeliverable => {}
        }
    }

    if letters.is_empty() {
        let _ = resolve_pane_address(&stash_deps, &term);
        let restored = restore_manual_clear_stash(
            &stash_deps,
            root,
            &m.role,
            &term,
            &engine,
            Some(&roster_pane_str),
        );
        if let Some(ref sid) = promoted_stash_id
            && let Some(rec) = read_stash(root, &m.role, sid)
        {
            emergency_restore(&stash_deps, root, &m.role, &term, &engine, &[rec]);
        }
        unlock_held(&mut held_sess, &probe_ctx, false);
        prune_expired_breakers(&id_ctx, false);
        if !already_notified_ids.is_empty() {
            return ManualSendResult {
                ok: true,
                outcome: Some("notified".to_string()),
                notified: already_notified_ids,
                restored: restored.len(),
                ..Default::default()
            };
        }
        if let Some(reason) = already_uncertain_reason {
            return ManualSendResult {
                ok: false,
                error: Some("held".to_string()),
                hold: Some(reason),
                restored: restored.len(),
                ..Default::default()
            };
        }
        return ManualSendResult {
            ok: true,
            outcome: Some("nothing_to_send".to_string()),
            restored: restored.len(),
            ..Default::default()
        };
    }

    let own_attempt_at = if held_sess.is_some() {
        let ts = ctx.now_ms();
        for l in &letters {
            if let Some(lid) = l.get("id").and_then(Value::as_str) {
                let mut patch = Map::new();
                patch.insert("lastNotifyAttemptAt".into(), Value::from(ts));
                let _ = transition_queued(root, &m.role, lid, patch, None);
            }
        }
        Some(ts)
    } else {
        None
    };

    // C1469 §一.3 & §一.4: allow `manual_clear` letters and reuse `held_sess` so
    // placeholder clear -> delivery -> restore all execute under one continuous lock.
    let res = deliver_via_channels_with_opts(
        ctx,
        root,
        &m,
        &letters,
        DeliverViaOpts { allow_manual_clear: true, gate_status: None, already_locked: held_sess.is_some(), own_attempt_at, notify_mode: NotifyMarkMode::Default },
    );
    if res.outcome == "notified" {
        let restored = restore_manual_clear_stash(
            &stash_deps,
            root,
            &m.role,
            &term,
            &engine,
            Some(&roster_pane_str),
        );
        if let Some(ref sid) = promoted_stash_id
            && let Some(rec) = read_stash(root, &m.role, sid)
        {
            emergency_restore(&stash_deps, root, &m.role, &term, &engine, &[rec]);
        }
        unlock_held(&mut held_sess, &probe_ctx, false);
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult {
            ok: true,
            outcome: Some("notified".to_string()),
            notified: res.notified,
            restored: restored.len(),
            ..Default::default()
        };
    }
    // C1492 §一.1: when a channel worker thread exceeds the cancellation grace
    // period (`thread_stuck`), match normal delivery: do NOT paste the draft
    // back and do NOT unlock (`sess.abandon()`), leave the draft in stash
    // marked `pending_restore` (recoverable), and surface the exact reason.
    let is_thread_stuck = res
        .reason
        .as_deref()
        .or(res.hold.as_deref())
        .is_some_and(|r| r.contains("thread_stuck"));
    if is_thread_stuck {
        let stuck_reason = res
            .reason
            .clone()
            .or_else(|| res.hold.clone())
            .unwrap_or_else(|| "channel_thread_stuck_timeout".to_string());
        if let Some(ref sid) = promoted_stash_id {
            let mut p = Map::new();
            p.insert("state".into(), Value::String("pending_restore".into()));
            let _ = update_stash_meta(root, &m.role, sid, &p);
        }
        if let Some(sess) = held_sess.as_mut() {
            sess.abandon();
        }
        prune_expired_breakers(&id_ctx, false);
        return ManualSendResult {
            ok: false,
            error: Some(stuck_reason.clone()),
            hold: Some(stuck_reason),
            ..Default::default()
        };
    }
    if let Some(ref sid) = promoted_stash_id
        && let Some(rec) = read_stash(root, &m.role, sid)
    {
        emergency_restore(&stash_deps, root, &m.role, &term, &engine, &[rec]);
    }
    unlock_held(&mut held_sess, &probe_ctx, false);
    prune_expired_breakers(&id_ctx, false);
    ManualSendResult {
        ok: false,
        error: Some(res.outcome),
        hold: res.hold,
        ..Default::default()
    }
}
