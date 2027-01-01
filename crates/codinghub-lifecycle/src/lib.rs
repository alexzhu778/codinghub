//! CodingHub lifecycle crate (Stage 185 M2, block 1 of 4).
//!
//! This block lands the public interface base plus three finished
//! modules:
//!
//! - [`traits`] — the only three external interface traits
//!   ([`traits::MailSender`], [`traits::TerminalIo`],
//!   [`traits::SeatStateSource`], all required at construction) retained
//!   ahead of the `M_CUT` assembly, and
//!   [`traits::LifecycleLoopSwitches`] (both background tickers
//!   default OFF, publicly queryable).
//! - [`test_guard`] — full port of `scripts/test-guard.mjs`.
//! - [`schedules`] — port of `core/l2/schedules.mjs` (engine + RPC
//!   handlers for `schedule.{list,upsert,delete,toggle,runNow}`).
//! - [`rotate_config`] — port of `scripts/rotate-config.mjs`
//!   (`rotate.settingsGet` / `rotate.settingsSave` /
//!   `rotate.settingsReset`).
//! - [`system_prompts`] — port of `scripts/system-prompts.mjs`.
//! - [`seat_runtime`] / [`seat_env`] / [`revive`] — ports of
//!   `scripts/seat-runtime.mjs` / `scripts/seat-env.mjs` /
//!   `scripts/revive.mjs` (block 3; RPC `seatRuntime.poll`,
//!   `seat.env`, `seat.revive`).
//! - [`rotate`] — port of `scripts/rotate.mjs` (block 4; RPC
//!   `rotate.{prepare,exec,complete,force,cancel,adopt,trigger,
//!   active,capabilities,search,cancelHttp}`). Secret redaction is
//!   reused from `codinghub_subcli::redact`, never duplicated.
//!
//! Caller identity is the official
//! `codinghub_rpc_types::caller::{VerifiedCaller, require_verified_caller}`:
//! every RPC entry below takes `Option<&VerifiedCaller>`, runs
//! `require_verified_caller` + `require_not_subcli` first, and never
//! guesses identity from environment variables or `/proc`.

pub mod error;
pub mod fg_agent;
pub mod limits_config;
pub mod plugin_watchdog_hook;
pub mod revive;
pub mod revive_probe;
pub mod rotate;
pub mod rotate_config;
pub mod schedules;
pub mod seat_env;
pub mod seat_runtime;
pub mod traits;
pub mod watchdog;
pub mod watchdog_daemon;

// C1427: shared project library — `roster`, `rotate_overlimit`,
// `system_prompts` and `test_guard` now live in `codinghub-project`
// (local copies deleted); re-exported here so existing call sites
// (`crate::test_guard`, `codinghub_lifecycle::system_prompts::…`)
// keep working unchanged.
pub use codinghub_project::{roster, rotate_overlimit, system_prompts, test_guard};

pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;
pub use error::{LifecycleError, LifecycleResult, invalid_params, make_error, not_found};
pub use limits_config::{default_limits, get_limits_path_with_env, read_limits, write_limits};
pub use rotate_config::{
    default_rotate_settings, get_rotate_settings_path, read_rotate_settings,
    reset_rotate_settings, write_rotate_settings,
};
pub use schedules::{
    compute_next_run_at, format_schedule_mail_body, validate_and_normalize_trigger,
};
pub use codinghub_project::system_prompts::{
    DEFAULT_MAX_COMBO_CHARS, DEFAULT_MAX_SINGLE_CHARS, MAX_COMBO_CODES, SYSTEM_PROMPTS_ENV_VAR,
    PromptCatalog, PromptCatalogConfig, PromptSpec, clear_system_prompts_cache,
    default_system_prompt_catalog, inspect_system_prompts, interpolate_prompt,
    parse_prompt_markdown, render_system_prompt, render_system_prompt_combo,
    resolve_system_prompts_path, system_prompt_specs,
};
pub use traits::{
    LifecycleLoopSwitches, LoopSwitchesSnapshot, MailSender, SeatStateSource, TerminalIo,
};
pub use revive::{
    DEFAULT_REVIVE_CORE_STATE_TIMEOUT_MS, HealContext, HealOutcome, RecycleContext,
    ReviveLock, ReviveMemberObs,
};
pub use seat_env::{
    ENGINE_CONFIG_DIR_ENV, LabelSetResult, ProbedSeatEnv, SyncProjectResult,
};
pub use seat_runtime::{PollProjectResult, SeatRuntimeProbe};

use codinghub_rpc_types::{
    CoreRpcError, LimitsGetResult, RotateSettings, RotateSettingsGetResult, RotateSettingsSaveParams,
    ScheduleDeleteParams, ScheduleDeleteResult, ScheduleListParams, ScheduleListResult,
    RotatePtyLockItem, ScheduleRunNowParams, ScheduleRunNowResult,
    ScheduleToggleParams,
    ReviveParams, ReviveResult, RotateActionParams, RotateActiveItem, RotateActiveResult,
    RotateCancelHttpParams, RotateCancelHttpResult, RotateCapabilitiesResult, RotateSearchParams,
    RotateSearchResult, RotateTriggerParams, ScheduleToggleResult, ScheduleUpsertParams,
    ScheduleUpsertResult, SeatEnvParams, SeatEnvProjectResult, SeatEnvResult,
    WatchdogAlertsResult,
    WatchdogLifecycleResult, WatchdogRegistryResult, WatchdogStartParams, WatchdogStatusResult,
    WatchdogStopParams, WatchdogTickParams,
    caller::{VerifiedCaller, require_verified_caller},
    codes,
};
use schedules::{
    ScheduleDeliverFn, ScheduleDelivery, ScheduleDeliveryResult, ToggleOptions, UpsertOptions,
    non_human_roster_recipients, schedule_task_from_value, schedule_task_to_value,
    schedule_tasks_from_values,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use traits::{MailSendError, OutboundMailRequest};

/// Returns this crate's name.
pub fn crate_name() -> &'static str {
    "codinghub-lifecycle"
}

/// RPC methods owned by this block (subset of the frozen lifecycle
/// surface; later blocks add watchdog / seat / rotate-action methods).
pub const SCHEDULE_RPC_METHODS: &[&str] = &[
    "schedule.list",
    "schedule.upsert",
    "schedule.delete",
    "schedule.toggle",
    "schedule.runNow",
];

/// Rotate-settings RPC methods owned by this block (frozen wire names
/// from `codinghub-rpc-types`).
pub const ROTATE_SETTINGS_RPC_METHODS: &[&str] = &[
    "rotate.settingsGet",
    "rotate.settingsSave",
    "rotate.settingsReset",
];

/// Watchdog RPC methods owned by block 2 (`watchdog.mjs` /
/// `watchdog-start.mjs` / `watchdog-stop.mjs` ports;
/// `watchdog.registry` rides the frozen `WatchdogRegistryResult`).
pub const WATCHDOG_RPC_METHODS: &[&str] = &[
    "watchdog.status",
    "watchdog.tick",
    "watchdog.start",
    "watchdog.stop",
    "watchdog.registry",
    "watchdog.alerts",
];

/// Seat RPC methods owned by block 3 (frozen wire names from
/// `codinghub-rpc-types`: `seat.revive` for `revive.mjs`,
/// `seat.env` for `seat-env.mjs`).
pub const SEAT_RPC_METHODS: &[&str] = &["seat.revive", "seat.env"];

/// Seat-runtime RPC method owned by block 3 (`seat-runtime.mjs` has
/// no frozen rpc-types params/result pair, so the poll result rides
/// raw JSON through this block-local method name).
pub const SEAT_RUNTIME_RPC_METHODS: &[&str] = &["seatRuntime.poll"];

/// Rotate-action RPC methods owned by block 4 (`rotate.mjs` verbs;
/// frozen wire names from `codinghub-rpc-types::CORE_RPC_METHODS`).
/// `rotate.settings*` stays in [`ROTATE_SETTINGS_RPC_METHODS`];
/// `rotate.trigger` / `rotate.cancelHttp` are portal HTTP shapes
/// served by the same service methods + dispatcher arms below.
pub const ROTATE_RPC_METHODS: &[&str] = &[
    "rotate.capabilities",
    "rotate.active",
    "rotate.search",
    "rotate.prepare",
    "rotate.exec",
    "rotate.complete",
    "rotate.cancel",
    "rotate.force",
    "rotate.adopt",
];

/// Owned deliver closure (see `schedules::ScheduleDelivery`).
type OwnedDeliverFn =
    Box<dyn Fn(&ScheduleDelivery) -> Result<ScheduleDeliveryResult, MailSendError> + Send + Sync>;

/// Caller gate shared by every RPC entry: verified identity required
/// (exit 4 `CALLER_UNVERIFIED` when absent), subcli callers refused
/// (exit 2 `SUBCLI_FORBIDDEN`).
fn gate(caller: Option<&VerifiedCaller>) -> Result<&VerifiedCaller, CoreRpcError> {
    let verified = require_verified_caller(caller)?;
    verified.require_not_subcli()?;
    Ok(verified)
}

/// Outcome of [`LifecycleService::run_startup_hooks`] (C1462).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupHooksOutcome {
    /// Whether the overlimit-hold release ran (watchdog gate open).
    pub overlimit_released: bool,
    /// Held letters released across registered projects.
    pub released: i64,
    /// Seats whose overlimit hold was cleared.
    pub cleared: i64,
    /// Stale rotate locks cleared (dead owner).
    pub stale_locks_cleared: usize,
    /// Whether the project was (re-)registered in the registry.
    pub registered: bool,
    /// Whether the schedule tick ran (schedule gate open).
    pub schedule_ticked: bool,
    /// Startup actions skipped because their loop switch was off.
    pub skipped: Vec<String>,
}

/// Lifecycle service facade for the M2 block-1 surface: schedules +
/// rotate settings, wired to an injectable [`MailSender`] and the two
/// default-OFF loop switches.
pub struct LifecycleService {
    default_root: PathBuf,
    rotate_settings_path: PathBuf,
    limits_path: PathBuf,
    mail_sender: Arc<dyn MailSender>,
    seat_state_source: Arc<dyn SeatStateSource>,
    loop_switches: Arc<LifecycleLoopSwitches>,
    terminal_io: Arc<dyn TerminalIo>,
    watchdog_deps: Arc<watchdog::WatchdogDeps>,
    registry_path: PathBuf,
    watchdog_env_override: Option<HashMap<String, String>>,
    block3_get_terminal: Option<seat_runtime::GetTerminalFn>,
    block3_set_label: Option<seat_env::SetLabelFn>,
    block3_send_keys: Option<revive::SendKeysFn>,
    block3_proc_env_reader: Option<seat_env::ProcEnvReaderFn>,
    revive_template: revive::HealContext,
    rotate_deps_template: rotate::RotateDeps,
}

impl LifecycleService {
    /// Build a service. All three external interfaces are
    /// **required** arguments (contract erratum 24 update, C1464 §2):
    /// there is no silent `None` mail/terminal/seat-state default
    /// anywhere in the service.
    pub fn new(
        default_root: PathBuf,
        rotate_settings_path: PathBuf,
        terminal_io: Arc<dyn TerminalIo>,
        mail_sender: Arc<dyn MailSender>,
        seat_state_source: Arc<dyn SeatStateSource>,
    ) -> Self {
        Self::assemble(
            default_root,
            rotate_settings_path,
            terminal_io,
            mail_sender,
            seat_state_source,
            Arc::new(LifecycleLoopSwitches::new()),
        )
    }

    /// Build a service sharing an existing [`LifecycleLoopSwitches`]
    /// instance (final-assembly wiring). All three interfaces are
    /// required.
    pub fn with_loop_switches(
        default_root: PathBuf,
        rotate_settings_path: PathBuf,
        terminal_io: Arc<dyn TerminalIo>,
        mail_sender: Arc<dyn MailSender>,
        seat_state_source: Arc<dyn SeatStateSource>,
        loop_switches: Arc<LifecycleLoopSwitches>,
    ) -> Self {
        Self::assemble(
            default_root,
            rotate_settings_path,
            terminal_io,
            mail_sender,
            seat_state_source,
            loop_switches,
        )
    }

    fn assemble(
        default_root: PathBuf,
        rotate_settings_path: PathBuf,
        terminal_io: Arc<dyn TerminalIo>,
        mail_sender: Arc<dyn MailSender>,
        seat_state_source: Arc<dyn SeatStateSource>,
        loop_switches: Arc<LifecycleLoopSwitches>,
    ) -> Self {
        Self {
            default_root,
            rotate_settings_path,
            limits_path: limits_config::get_limits_path_with_env(None),
            mail_sender: mail_sender.clone(),
            seat_state_source: seat_state_source.clone(),
            loop_switches,
            watchdog_deps: Arc::new(watchdog::WatchdogDeps::new(
                terminal_io.clone(),
                mail_sender.clone(),
                seat_state_source,
            )),
            terminal_io: terminal_io.clone(),
            registry_path: codinghub_project::roster::get_registry_path(),
            watchdog_env_override: None,
            block3_get_terminal: None,
            block3_set_label: None,
            block3_send_keys: None,
            block3_proc_env_reader: None,
            // Per-call roster `fullAccess` overwrites this template
            // value in `seat_revive` before any heal (parsed roster).
            revive_template: revive::HealContext::new(terminal_io.clone(), true),
            rotate_deps_template: rotate::RotateDeps::new(terminal_io, mail_sender),
        }
    }

    /// Replace the terminal gateway and rebuild the default
    /// templates around it (custom deps injected afterwards via
    /// `with_watchdog_deps` / `with_revive_template` /
    /// `with_rotate_deps` still win).
    pub fn with_terminal_io(mut self, terminal_io: Arc<dyn TerminalIo>) -> Self {
        self.terminal_io = terminal_io.clone();
        self.watchdog_deps = Arc::new(watchdog::WatchdogDeps::new(
            terminal_io.clone(),
            self.mail_sender.clone(),
            self.seat_state_source.clone(),
        ));
        self.revive_template = revive::HealContext::new(terminal_io.clone(), true);
        self.rotate_deps_template =
            rotate::RotateDeps::new(terminal_io, self.mail_sender.clone());
        self
    }

    /// The required core seat-state source.
    pub fn seat_state_source(&self) -> &Arc<dyn SeatStateSource> {
        &self.seat_state_source
    }

    /// Inject watchdog tick dependencies (heal/core/gc closures, …).
    /// The injected deps carry their own required gateways.
    pub fn with_watchdog_deps(mut self, deps: watchdog::WatchdogDeps) -> Self {
        self.watchdog_deps = Arc::new(deps);
        self
    }

    /// Pin the watchdog registry path (tests use a temp registry;
    /// production defaults to `CODINGHUB_PROJECTS_FILE` resolution).
    pub fn with_registry_path(mut self, registry_path: PathBuf) -> Self {
        self.registry_path = registry_path;
        self
    }

    /// Pin the global concurrency limits file path (`~/.config/codinghub/limits.json`).
    pub fn with_limits_path(mut self, limits_path: PathBuf) -> Self { self.limits_path = limits_path; self }

    /// Pin the environment map for watchdog env switches (plugin
    /// hook, core-state mode, probe paths, test guard).
    pub fn with_watchdog_env(mut self, env: HashMap<String, String>) -> Self {
        self.watchdog_env_override = Some(env);
        self
    }

    /// Inject the block-3 observation provider (JS `hcGet` seam for
    /// seat-env / seat-runtime / revive); absent falls back to the
    /// [`TerminalIo`] terminal list.
    pub fn with_block3_observation_provider(
        mut self,
        get_terminal: Option<seat_runtime::GetTerminalFn>,
    ) -> Self {
        self.block3_get_terminal = get_terminal;
        self
    }

    /// Inject the block-3 label setter (JS `hc label` seam for
    /// seat-env calibration and revive label restoration).
    pub fn with_block3_label_setter(
        mut self,
        set_label: Option<seat_env::SetLabelFn>,
    ) -> Self {
        self.block3_set_label = set_label;
        self
    }

    /// Inject the block-3 keys sender (JS `hc keys` seam for revive
    /// draft-clearing and post-resume keys).
    pub fn with_block3_send_keys(
        mut self,
        send_keys: Option<revive::SendKeysFn>,
    ) -> Self {
        self.block3_send_keys = send_keys;
        self
    }

    /// Inject the `/proc/<pid>/environ` reader for seat-env probes
    /// (JS `opts.readProcEnvVar`); absent reads the real proc root
    /// named by the call options.
    pub fn with_block3_proc_env_reader(
        mut self,
        reader: Option<seat_env::ProcEnvReaderFn>,
    ) -> Self {
        self.block3_proc_env_reader = reader;
        self
    }

    /// Pin a heal-context template for `seat.revive` (native probes,
    /// runtime resolver, omp guards, mail-inject seams, …). Per-call
    /// root/members/roster/env/log fields are overwritten by the RPC
    /// layer; the template carries its own required terminal gateway.
    pub fn with_revive_template(mut self, template: revive::HealContext) -> Self {
        self.revive_template = template;
        self
    }

    /// Pin a [`rotate::RotateDeps`] template for the `rotate.*`
    /// actions (hc runner / observation provider, mail delivery,
    /// stop/capture overrides, clock, env, …). Per-call root /
    /// roster / env fields are filled by [`Self::rotate_deps_for`];
    /// absent closures stay fail-closed exactly like the JS deps
    /// defaults (no process is signalled with no backend wired).
    pub fn with_rotate_deps(mut self, template: rotate::RotateDeps) -> Self {
        self.rotate_deps_template = template;
        self
    }

    /// Effective rotate deps for one call: template first, then the
    /// service-level terminal/mail gateways and block-3 observation
    /// provider fill any slots the template left empty.
    pub fn rotate_deps_for_caller(&self, root: &Path, caller: Option<&VerifiedCaller>) -> rotate::RotateDeps {
        let mut deps = self.rotate_deps_for(root);
        deps.caller_hc_term = caller.and_then(|c| c.hc_term.clone()).filter(|s| !s.trim().is_empty());
        deps
    }
    fn rotate_deps_for(&self, _root: &Path) -> rotate::RotateDeps {
        let mut deps = self.rotate_deps_template.clone();
        if deps.env.is_empty() { deps.env = self.block3_env(); }
        if deps.hc_get.is_none() {
            if let Some(get) = &self.block3_get_terminal {
                let get = Arc::clone(get);
                deps.hc_get = Some(Arc::new(move |term: &str| match get(term) {
                    Some(obs) => rotate::RotateTermObs::from_terminal_observation(&obs),
                    None => rotate::RotateTermObs { error: true, error_text: Some("hc_get_failed".into()), ..Default::default() },
                }));
            } else {
                // Default single-terminal fetch through the service
                // gateway (the template's own defaults normally win).
                let io = Arc::clone(&self.terminal_io);
                deps.hc_get = Some(Arc::new(move |term: &str| {
                    let failed = || rotate::RotateTermObs {
                        error: true,
                        error_text: Some("hc_get_failed".to_string()),
                        ..Default::default()
                    };
                    match io.get_terminal(term) {
                        Ok(Some(snap)) => rotate::RotateTermObs::from_terminal_snapshot(&snap),
                        _ => failed(),
                    }
                }));
            }
        }
        if deps.hc_read.is_none() {
            let io = Arc::clone(&self.terminal_io);
            deps.hc_read = Some(Arc::new(move |term: &str| {
                io.read_terminal(term).unwrap_or_default()
            }));
        }
        deps
    }

    fn watchdog_env(&self) -> HashMap<String, String> {
        match &self.watchdog_env_override {
            Some(env) => env.clone(),
            None => codinghub_project::test_guard::process_env(),
        }
    }

    fn merged_watchdog_deps(&self) -> watchdog::WatchdogDeps {
        // Both gateways are mandatory on the deps bundle itself; the
        // service-level arcs only seed the default bundle.
        (*self.watchdog_deps).clone()
    }

    /// The shared loop switches.
    pub fn loop_switches(&self) -> &LifecycleLoopSwitches {
        &self.loop_switches
    }

    /// Whether the schedule ticker loop is enabled (default `false`).
    pub fn is_schedule_ticker_enabled(&self) -> bool {
        self.loop_switches.is_schedule_ticker_enabled()
    }

    /// Whether the watchdog ticker loop is enabled (default `false`).
    pub fn is_watchdog_ticker_enabled(&self) -> bool {
        self.loop_switches.is_watchdog_ticker_enabled()
    }

    /// Read-only snapshot of both loop switches (for `rehearse` /
    /// `live-readonly-compare` closed-state verification).
    pub fn loop_switches_snapshot(&self) -> LoopSwitchesSnapshot {
        self.loop_switches.loop_switches_snapshot()
    }

    /// Whether the watchdog env kill switch closes the watchdog
    /// (`CODINGHUB_DISABLE_WATCHDOG=1|true`).
    fn watchdog_env_disabled(env: &HashMap<String, String>) -> bool {
        env.get("CODINGHUB_DISABLE_WATCHDOG")
            .is_some_and(|v| {
                let t = v.trim().to_lowercase();
                t == "1" || t == "true"
            })
    }

    /// Core-startup hook gate for watchdog-side actions (C1462):
    /// the watchdog ticker switch must be ON and the env kill
    /// switch must not close it.
    pub fn watchdog_startup_actions_allowed(&self, env: &HashMap<String, String>) -> bool {
        self.is_watchdog_ticker_enabled() && !Self::watchdog_env_disabled(env)
    }

    /// Clear rotate locks whose recorded owner is verifiably dead
    /// (or pid-reused) and clear their lifecycle label. Returns the
    /// number cleared. Only called from gated startup hooks.
    fn cleanup_stale_rotate_locks(
        &self,
        root: &Path,
        env: &HashMap<String, String>,
    ) -> usize {
        let Ok(parsed) = roster::parse_roster(root) else {
            return 0;
        };
        let proc_root = env
            .get("WATCHDOG_PROC_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/proc"));
        let deps = self.rotate_deps_for(root);
        let mut cleared = 0usize;
        for member in &parsed.members {
            let Some(lock) = rotate::lock::read_rotate_lock(root, &member.role) else {
                continue;
            };
            let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let stale = pid <= 0
                || (pid != std::process::id() as i64
                    && (!revive::is_pid_alive(pid, &proc_root)
                        || !rotate::lock::lock_pid_start_matches(&lock, &proc_root)));
            if !stale {
                continue;
            }
            if rotate::blue_green::recover_stale_rotate_lock(root, &member.role, &lock, &deps, &rotate::noop_log()) {
                cleared += 1;
            }
        }
        cleared
    }

    /// Core startup hooks (C1462): every startup action that writes
    /// disk or touches a terminal is funnelled through here and
    /// gated by its `LifecycleLoopSwitches` switch, so with all
    /// switches OFF (or the env kill switch set) startup is
    /// byte-for-byte read-only.
    ///
    /// Action → switch map:
    /// - release all overlimit holds → watchdog switch (+ env gate)
    /// - stale rotate-lock cleanup (+ lifecycle label clear) → watchdog switch
    /// - registry (re-)registration → watchdog switch
    /// - one schedule tick → schedule switch
    pub fn run_startup_hooks(&self, root: &Path) -> StartupHooksOutcome {
        let env = self.watchdog_env();
        let mut out = StartupHooksOutcome::default();
        if self.watchdog_startup_actions_allowed(&env) {
            // C1475 §4.1: startup only releases held overlimit
            // letters when the reminder itself is OFF — either
            // `warnEnabled=false` in rotate settings or the V2
            // overlimit switch disabled — matching the JS watcher
            // (warn-off releases immediately; warn-on holds stay).
            let settings = rotate_config::read_rotate_settings(&self.rotate_settings_path);
            let reminder_off = !settings.warn_enabled
                || !rotate_overlimit::is_rotate_overlimit_v2_enabled_with_env(&env);
            if reminder_off {
                let rel = watchdog::release_all_rotate_overlimit_holds(&self.registry_path);
                out.overlimit_released = true;
                out.released = rel.released;
                out.cleared = rel.cleared;
            } else {
                out.skipped.push("overlimit_release_warn_enabled".to_string());
            }
            out.stale_locks_cleared = self.cleanup_stale_rotate_locks(root, &env);
        } else {
            out.skipped.push("watchdog_startup_actions".to_string());
        }
        if self.is_schedule_ticker_enabled() {
            out.schedule_ticked = self.tick_schedules(root, false).is_ok();
        } else {
            out.skipped.push("schedule_tick".to_string());
        }
        out
    }

    fn resolve_root(
        &self,
        caller: &VerifiedCaller,
        raw_override: Option<&str>,
    ) -> Result<PathBuf, CoreRpcError> {
        if let Some(raw) = raw_override.map(str::trim).filter(|s| !s.is_empty()) {
            return caller.resolve_path_checked(raw);
        }
        if let Some(root) = &caller.project_root {
            return Ok(root.clone());
        }
        Ok(self.default_root.clone())
    }

    fn allowed_recipients(&self, root: &Path) -> Option<Vec<String>> {
        non_human_roster_recipients(root)
    }

    // -- schedule.* ----------------------------------------------------

    /// `schedule.list`
    pub fn schedule_list(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ScheduleListParams,
    ) -> Result<ScheduleListResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        let outcome = schedules::list_schedules(&root);
        Ok(ScheduleListResult {
            project_root: outcome.project_root.to_string_lossy().to_string(),
            tasks: schedule_tasks_from_values(&outcome.tasks),
            extra: Default::default(),
        })
    }

    /// `schedule.upsert`
    pub fn schedule_upsert(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ScheduleUpsertParams,
    ) -> Result<ScheduleUpsertResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        let Some(task) = &params.task else {
            return Err(invalid_params("task 必须是对象"));
        };
        let allowed = self.allowed_recipients(&root);
        let input = schedule_task_to_value(task);
        let outcome = schedules::upsert_schedule(
            &root,
            &input,
            UpsertOptions {
                allowed_recipients: allowed.as_deref(),
                now_ms: traits::now_ms(),
            },
        )?;
        Ok(ScheduleUpsertResult {
            task: Some(schedule_task_from_value(&outcome.task)),
            tasks: schedule_tasks_from_values(&outcome.tasks),
            extra: Default::default(),
        })
    }

    /// `schedule.delete`
    pub fn schedule_delete(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ScheduleDeleteParams,
    ) -> Result<ScheduleDeleteResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        let outcome = schedules::delete_schedule(&root, params.id.as_deref().unwrap_or(""))?;
        Ok(ScheduleDeleteResult {
            deleted: outcome.deleted,
            id: outcome.id,
            tasks: schedule_tasks_from_values(&outcome.tasks),
            extra: Default::default(),
        })
    }

    /// `schedule.toggle`
    pub fn schedule_toggle(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ScheduleToggleParams,
    ) -> Result<ScheduleToggleResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        let Some(enabled) = params.enabled else {
            return Err(invalid_params("enabled 必须是布尔值"));
        };
        let allowed = self.allowed_recipients(&root);
        let outcome = schedules::toggle_schedule(
            &root,
            params.id.as_deref().unwrap_or(""),
            enabled,
            ToggleOptions {
                now_ms: traits::now_ms(),
                allowed_recipients: allowed.as_deref(),
            },
        )?;
        Ok(ScheduleToggleResult {
            task: Some(schedule_task_from_value(&outcome.task)),
            tasks: schedule_tasks_from_values(&outcome.tasks),
            extra: Default::default(),
        })
    }

    /// `schedule.runNow`: delivers through the injected [`MailSender`]
    /// exactly like the JS L3 handler — a recipient no longer in
    /// `roster.md` fails with `RECIPIENT_NOT_IN_ROSTER` (persisted as
    /// `lastStatus=error` and auto-disabled by the engine), otherwise
    /// the signed body is enqueued and the mailbox kicked.
    pub fn schedule_run_now(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ScheduleRunNowParams,
    ) -> Result<ScheduleRunNowResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        let deliver = self.build_deliver_fn(&root);
        let outcome = schedules::run_schedule_now(
            &root,
            params.id.as_deref().unwrap_or(""),
            &deliver,
            traits::now_ms(),
        )?;
        Ok(ScheduleRunNowResult {
            ok: Some(outcome.ok),
            task: Some(schedule_task_from_value(&outcome.task)),
            mail_id: Some(outcome.mail_id),
            error: Some(outcome.error),
            extra: Default::default(),
        })
    }

    fn build_deliver_fn(&self, root: &Path) -> OwnedDeliverFn {
        let allowed = self.allowed_recipients(root);
        let mail_sender = self.mail_sender.clone();
        let root_owned = root.to_path_buf();
        Box::new(move |delivery: &ScheduleDelivery| {
            let to = delivery
                .task
                .get("to")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if let Some(list) = &allowed
                && !list.iter().any(|a| a == &to)
            {
                return Err(MailSendError::RecipientNotInRoster(format!(
                    "收件人已不在席位表（roster.md）中：{to}"
                )));
            }
            // C1490 §III: ride the tick's pre-generated firing
            // idempotency key so a crash-recovery mailbox lookup
            // can find this letter by key even before bookkeeping.
            let firing_idem = delivery
                .task
                .get("firing")
                .and_then(|f| {
                    f.get("idempotencyKey")
                        .or_else(|| f.get("idempotency_key"))
                        .or_else(|| f.get("mailId"))
                })
                .and_then(Value::as_str)
                .map(str::to_string);
            let sender = &mail_sender;
            let sent = sender.send_mail(&OutboundMailRequest {
                project_root: root_owned.clone(),
                from: "scheduler".to_string(),
                to: to.clone(),
                body: delivery.signed.clone(),
                mail_type: Some("schedule_trigger".to_string()),
                idempotency_key: firing_idem,
                urgent: false,
                session_scoped: false,
                bound_native_id: None,
                system_code: None,
                bypass_rotate_queue: false,
                // JS L3 deliverFn enqueues with `system: true`.
                system: true,
            })?;
            // L3 parity: enqueue, then kick the recipient mailbox.
            sender.kick_mail(&root_owned, &to)?;
            Ok(ScheduleDeliveryResult {
                mail_id: Some(sent.mail_id),
            })
        })
    }

    /// One schedule tick for `root` when the schedule ticker switch is
    /// enabled (or forced). The switch gates the *loop driver*; the
    /// engine tick itself (JS `tickProjectSchedules`) is switch-free,
    /// hence `force` for explicit one-shot invocations.
    pub fn tick_schedules(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<schedules::TickOutcome, CoreRpcError> {
        if !force && !self.is_schedule_ticker_enabled() {
            return Ok(schedules::TickOutcome::default());
        }
        let deliver = self.build_deliver_fn(root);
        let deliver_ref: ScheduleDeliverFn<'_> = &*deliver;
        Ok(schedules::tick_project_schedules(
            root,
            deliver_ref,
            traits::now_ms(),
        ))
    }

    // -- rotate.settings* ----------------------------------------------

    /// `rotate.settingsGet`
    pub fn rotate_settings_get(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<RotateSettingsGetResult, CoreRpcError> {
        gate(caller)?;
        Ok(rotate_config::rotate_settings_get_result(
            &self.rotate_settings_path,
        ))
    }

    /// `rotate.settingsSave` (typed params): the `settings` carrier
    /// wins over `patch`; neither present is an empty patch (JS
    /// `writeRotateSettings({})` returns current settings unchanged).
    /// Unknown fields riding in `extra` are *not* patch keys and are
    /// dropped from the patch (file-level unknowns are preserved by
    /// the writer itself).
    pub fn rotate_settings_save(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateSettingsSaveParams,
    ) -> Result<RotateSettingsGetResult, CoreRpcError> {
        gate(caller)?;
        let carrier: Option<&RotateSettings> = params.settings.as_ref().or(params.patch.as_ref());
        let patch: Value = match carrier {
            Some(settings) => {
                let mut value = serde_json::to_value(settings).unwrap_or(Value::Null);
                if let Some(obj) = value.as_object_mut() {
                    for key in settings.extra.keys() {
                        obj.remove(key);
                    }
                }
                value
            }
            None => Value::Object(Map::new()),
        };
        // Still run the strict JS write gate on the raw shape so typed
        // and raw saves share one validation path.
        let next = rotate_config::write_rotate_settings(&self.rotate_settings_path, &patch)?;
        // C1467 §1 (server.mjs settings POST): turning the overlimit
        // warning off releases every held overlimit letter in every
        // registered project immediately — never waiting for the
        // next watchdog round.
        if !next.warn_enabled {
            let _ = watchdog::release_all_rotate_overlimit_holds(&self.registry_path);
        }
        Ok(rotate_config::get_result(
            &self.rotate_settings_path,
            next,
        ))
    }

    /// `rotate.settingsSave` (raw JSON params, used by the dispatcher
    /// so type/unknown-key validation runs on the wire shape).
    pub fn rotate_settings_save_raw(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &Value,
    ) -> Result<RotateSettingsGetResult, CoreRpcError> {
        gate(caller)?;
        let result = rotate_config::rotate_settings_save_raw(&self.rotate_settings_path, params)?;
        // C1467 §1: same immediate release when the saved settings
        // turn the overlimit warning off (strict validation above
        // already rejected unknown keys / non-booleans / non-numbers).
        let next = rotate_config::read_rotate_settings(&self.rotate_settings_path);
        if !next.warn_enabled {
            let _ = watchdog::release_all_rotate_overlimit_holds(&self.registry_path);
        }
        Ok(result)
    }

    /// `rotate.settingsReset`
    pub fn rotate_settings_reset(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<RotateSettingsGetResult, CoreRpcError> {
        gate(caller)?;
        rotate_config::rotate_settings_reset_result(&self.rotate_settings_path)
    }
    pub fn limits_get(&self, caller: Option<&VerifiedCaller>) -> Result<LimitsGetResult, CoreRpcError> { gate(caller)?; Ok(limits_config::limits_get_result(&self.limits_path)) }
    pub fn limits_set_raw(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &Value,
    ) -> Result<LimitsGetResult, CoreRpcError> {
        let caller = gate(caller)?;
        if !caller.is_verified_host_human() {
            let label = caller
                .position
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(caller.seat.as_deref())
                .unwrap_or("unknown");
            return Err(make_error(
                "ROLE_FORBIDDEN",
                format!("权限越界：席位 \"{label}\" 禁止调用 limits.set（仅允许宿主机 human）"),
                2,
            ));
        }
        limits_config::limits_set_raw(&self.limits_path, params)
    }

    // -- watchdog.* ------------------------------------------------------

    fn resolve_watchdog_root(
        &self,
        caller: &VerifiedCaller,
        explicit: Option<&str>,
        dir: Option<&str>,
    ) -> Result<PathBuf, CoreRpcError> {
        let raw = explicit
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| dir.map(str::trim).filter(|s| !s.is_empty()));
        self.resolve_root(caller, raw)
    }

    fn watchdog_now_ms(&self, env: &HashMap<String, String>) -> i64 {
        match env
            .get("WATCHDOG_NOW_MS")
            .and_then(|raw| crate::traits::js_parse_number_string(raw))
            .filter(|v| v.is_finite() && *v != 0.0)
        {
            Some(v) => v as i64,
            None => traits::now_ms(),
        }
    }

    pub(crate) fn run_watchdog_tick(
        &self,
        root: &Path,
    ) -> Result<watchdog::WatchdogTickOutcome, CoreRpcError> {
        let env = self.watchdog_env();
        let opts = roster::ParseRosterOptions {
            default_mode: Some("M".to_string()),
            ..Default::default()
        };
        let parsed = roster::parse_roster_with_options_with_env(root, &opts, &env)
            .map_err(|e| crate::error::internal(format!("parseRoster 失败: {e}")))?;
        let is_s_mode = parsed.mode_or("M") == "S";
        let deps = self.merged_watchdog_deps();
        let proc_root = env
            .get("WATCHDOG_PROC_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/proc"));
        let mut ctx = watchdog::WatchdogTickContext {
            root: root.to_path_buf(),
            roster: parsed,
            is_s_mode,
            now_ms: self.watchdog_now_ms(&env),
            env,
            proc_root,
            rotate_settings_path: Some(self.rotate_settings_path.clone()),
            rotate_settings_override: None,
            health_probe_log_path: None,
            health_probe_port: None,
        };
        let outcome = watchdog::watchdog_tick(&mut ctx, &deps);
        if let Some(message) = &outcome.save_error {
            return Err(crate::error::internal(message.clone()));
        }
        Ok(outcome)
    }

    /// One watchdog tick for `root` when the watchdog ticker switch
    /// is enabled (or forced). The switch gates the *loop driver*;
    /// the single-round tick itself is switch-free, hence `force`
    /// for explicit one-shot invocations (mirrors `tick_schedules`).
    pub fn tick_watchdog(
        &self,
        root: &Path,
        force: bool,
    ) -> Result<watchdog::WatchdogTickOutcome, CoreRpcError> {
        if !force && !self.is_watchdog_ticker_enabled() {
            return Ok(watchdog::WatchdogTickOutcome {
                ledger: watchdog::WatchdogLedger::default(),
                ledger_path: watchdog::ledger_path_for(root, false),
                state: "normal".to_string(),
                healed: 0,
                hc_core_down: false,
                paused_short_circuit: false,
                members_paused_short_circuit: false,
                save_error: None,
                unread: None,
                gc: None,
                reaped: Vec::new(),
            });
        }
        self.run_watchdog_tick(root)
    }

    /// `watchdog.tick`: explicit single-round inspection. Plugin
    /// override delegation runs first (JS CLI order).
    pub fn watchdog_tick(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &WatchdogTickParams,
    ) -> Result<WatchdogStatusResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_watchdog_root(
            caller,
            params.project_root.as_deref(),
            params.dir.as_deref(),
        )?;
        let env = self.watchdog_env();
        let delegate_args: Vec<String> = match params.dir.as_ref().or(params.project_root.as_ref()) {
            Some(raw) if !raw.trim().is_empty() => {
                vec!["--project-root".to_string(), raw.clone()]
            }
            _ => Vec::new(),
        };
        if let Some(hit) = plugin_watchdog_hook::delegate_watchdog_if_overridden(
            Some("tick"),
            &delegate_args,
            &plugin_watchdog_hook::DelegateOptions { env: Some(env.clone()), cwd: Some(root.clone()) },
        ) {
            let mut extra = codinghub_rpc_types::ExtraFields::default();
            extra.insert("delegated".to_string(), Value::Bool(true));
            extra.insert("pluginName".to_string(), Value::from(hit.plugin_name.clone()));
            extra.insert(
                "scriptPath".to_string(),
                Value::from(hit.script_path.to_string_lossy().to_string()),
            );
            extra.insert("status".to_string(), Value::from(hit.status));
            if let Some(signal) = &hit.signal {
                extra.insert("signal".to_string(), Value::from(signal.clone()));
            }
            // C1464 §12: takeover child output surfaces via the
            // formal RPC result.
            if let Some(stdout) = &hit.stdout {
                extra.insert("stdout".to_string(), Value::String(stdout.clone()));
            }
            if let Some(stderr) = &hit.stderr {
                extra.insert("stderr".to_string(), Value::String(stderr.clone()));
            }
            extra.insert("dir".to_string(), Value::from(root.to_string_lossy().to_string()));
            return Ok(WatchdogStatusResult {
                ok: Some(hit.status == 0),
                state: None,
                extra,
                ..Default::default()
            });
        }
        if !root.join("ledger").join("roster.md").exists() {
            return Err(make_error(
                "INVALID_PARAMS",
                "未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）",
                3,
            ));
        }
        codinghub_project::test_guard::assert_writable_root(&root, "watchdog", Some(&env))?;
        let outcome = self.run_watchdog_tick(&root)?;
        let mut extra = codinghub_rpc_types::ExtraFields::default();
        extra.insert("dir".to_string(), Value::from(root.to_string_lossy().to_string()));
        extra.insert("healed".to_string(), Value::from(outcome.healed));
        extra.insert("hcCoreDown".to_string(), Value::from(outcome.hc_core_down));
        extra.insert(
            "pausedShortCircuit".to_string(),
            Value::from(outcome.paused_short_circuit),
        );
        Ok(WatchdogStatusResult {
            ok: Some(true),
            state: Some(Some(outcome.state)),
            projects: Vec::new(),
            alerts: Vec::new(),
            extra,
        })
    }

    fn scan_projects(
        &self,
        enrich: bool,
    ) -> Vec<codinghub_rpc_types::WatchdogProjectItem> {
        let env = self.watchdog_env();
        let terminal_io = &*self.terminal_io;
        watchdog::scan_watchdog_registry(
            &self.registry_path,
            &env,
            traits::now_ms(),
            enrich,
            terminal_io,
            None,
        )
    }

    /// `watchdog.registry`: read-only registry scan.
    pub fn watchdog_registry(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<WatchdogRegistryResult, CoreRpcError> {
        gate(caller)?;
        Ok(WatchdogRegistryResult {
            ok: Some(true),
            projects: self.scan_projects(true),
            extra: Default::default(),
        })
    }

    /// `watchdog.alerts`: active alert collection (read-only).
    pub fn watchdog_alerts(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<WatchdogAlertsResult, CoreRpcError> {
        gate(caller)?;
        let env = self.watchdog_env();
        let result = watchdog::collect_watchdog_alerts(
            &self.registry_path,
            &env,
            traits::now_ms(),
            &*self.terminal_io,
        );
        Ok(WatchdogAlertsResult {
            ok: Some(true),
            alerts: result.alerts,
            projects: result.projects,
            extra: Default::default(),
        })
    }

    /// `watchdog.status`: registry + alerts roll-up.
    pub fn watchdog_status(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<WatchdogStatusResult, CoreRpcError> {
        gate(caller)?;
        let env = self.watchdog_env();
        let collected = watchdog::collect_watchdog_alerts(
            &self.registry_path,
            &env,
            traits::now_ms(),
            &*self.terminal_io,
        );
        let projects = self.scan_projects(true);
        let state = if projects.iter().any(|p| p.wd_state == "paused") {
            "paused"
        } else if !collected.alerts.is_empty() {
            "alert"
        } else if !projects.is_empty() && projects.iter().all(|p| p.wd_state == "stopped") {
            "stopped"
        } else {
            "normal"
        };
        Ok(WatchdogStatusResult {
            ok: Some(true),
            state: Some(Some(state.to_string())),
            projects,
            alerts: collected.alerts,
            extra: Default::default(),
        })
    }

    /// `watchdog.start` (`watchdog-start.mjs` semantics).
    pub fn watchdog_start(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &WatchdogStartParams,
    ) -> Result<WatchdogLifecycleResult, CoreRpcError> {
        let caller = gate(caller)?;
        let raw = params
            .project_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| params.dir.as_deref().map(str::trim).filter(|s| !s.is_empty()));
        let root = self.resolve_root(caller, raw)?;
        let mut env = self.watchdog_env();
        if params.no_initial_tick == Some(true) {
            env.insert("WATCHDOG_START_NO_INITIAL_TICK".to_string(), "1".to_string());
        }
        let now_ms = self.watchdog_now_ms(&env);
        let tick_fn = |tick_root: &Path| self.run_watchdog_tick(tick_root).is_ok();
        watchdog_daemon::watchdog_start(
            Some(&root),
            &self.registry_path,
            &env,
            now_ms,
            Some(&tick_fn),
        )
    }

    /// `watchdog.stop` (`watchdog-stop.mjs` semantics).
    pub fn watchdog_stop(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &WatchdogStopParams,
    ) -> Result<WatchdogLifecycleResult, CoreRpcError> {
        let caller = gate(caller)?;
        let raw = params
            .project_root
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| params.dir.as_deref().map(str::trim).filter(|s| !s.is_empty()));
        let root = self.resolve_root(caller, raw)?;
        let env = self.watchdog_env();
        let now_ms = self.watchdog_now_ms(&env);
        watchdog_daemon::watchdog_stop(Some(&root), &self.registry_path, &env, now_ms)
    }

    // -- seat.env / seatRuntime.poll / seat.revive (block 3) ------------

    fn block3_env(&self) -> HashMap<String, String> {
        self.watchdog_env()
    }

    fn seat_env_sync_options(&self) -> seat_env::SyncOptions {
        seat_env::SyncOptions {
            env: Some(self.block3_env()),
            terminal_io: Some(self.terminal_io.clone()),
            get_terminal: self.block3_get_terminal.clone(),
            set_label: self.block3_set_label.clone(),
            read_proc_env_var: self.block3_proc_env_reader.clone(),
            ..Default::default()
        }
    }

    fn map_seat_env_project(
        root: String,
        r: &seat_env::SyncProjectResult,
    ) -> SeatEnvProjectResult {
        SeatEnvProjectResult {
            ok: r.ok,
            root,
            changed: r.changed,
            count: r.count as i64,
            labels_updated: r
                .labels_updated
                .iter()
                .map(|l| match &l.key {
                    Some(key) => format!("{}:{key}={}", l.term, l.to),
                    None => format!("{}={}", l.term, l.to),
                })
                .collect(),
            error: r.error.clone().map(Some),
            extra: Default::default(),
        }
    }

    /// `seat.env` (`seat-env.mjs` CLI surface): single-project sync
    /// or `--all` over the registry. A missing roster on the single
    /// path is the CLI's exit-3 not-found error.
    pub fn seat_env_sync(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &SeatEnvParams,
    ) -> Result<SeatEnvResult, CoreRpcError> {
        let caller = gate(caller)?;
        if params.all == Some(true) {
            let opts = seat_env::SyncAllOptions {
                sync: self.seat_env_sync_options(),
                registry_path: Some(self.registry_path.clone()),
            };
            let result = seat_env::sync_all_active_projects_seat_env(&opts);
            return Ok(SeatEnvResult {
                ok: result.ok,
                project: None,
                projects: result
                    .projects
                    .iter()
                    .map(|p| Self::map_seat_env_project(p.root.clone(), &p.result))
                    .collect(),
                error: result.error.map(Some),
                extra: Default::default(),
            });
        }
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        if !root.join("ledger").join("roster.md").exists() {
            return Err(make_error(
                "INVALID_PARAMS",
                "未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）",
                3,
            ));
        }
        let result = seat_env::sync_project_seat_env(&root, &self.seat_env_sync_options());
        Ok(SeatEnvResult {
            ok: result.ok,
            project: Some(Self::map_seat_env_project(
                root.to_string_lossy().to_string(),
                &result,
            )),
            projects: Vec::new(),
            error: result.error.clone().map(Some),
            extra: Default::default(),
        })
    }

    /// `seatRuntime.poll` (block-local name; raw JSON params
    /// `{projectRoot|root|dir, all}`): poll one project or every
    /// registered project, returning the `seat-runtime.mjs` result
    /// object(s) verbatim as JSON.
    pub fn seat_runtime_poll_json(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &Value,
    ) -> Result<Value, CoreRpcError> {
        let caller = gate(caller)?;
        let env = self.block3_env();
        let poll_opts = seat_runtime::PollOptions {
            env: Some(env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            terminal_io: Some(self.terminal_io.clone()),
            get_terminal: self.block3_get_terminal.clone(),
            ..Default::default()
        };
        if params.get("all").and_then(Value::as_bool) == Some(true) {
            let result = seat_runtime::poll_all_projects_seat_runtime(
                &seat_runtime::PollAllOptions {
                    poll: poll_opts,
                    registry_path: Some(self.registry_path.clone()),
                },
            );
            return serde_json::to_value(&result).map_err(|e| {
                CoreRpcError::internal(format!("failed to encode seatRuntime.poll result: {e}"))
            });
        }
        let raw = params
            .get("projectRoot")
            .or_else(|| params.get("root"))
            .or_else(|| params.get("dir"))
            .and_then(Value::as_str);
        let root = self.resolve_root(caller, raw)?;
        let result = seat_runtime::poll_project_seat_runtime(&root, &poll_opts);
        serde_json::to_value(&result).map_err(|e| {
            CoreRpcError::internal(format!("failed to encode seatRuntime.poll result: {e}"))
        })
    }

    /// `seat.revive` (frozen name for `revive.mjs`): heal one seat
    /// (JS CLI single-target path — needsHeal no-op, rotating hard
    /// reject, non-local skip). `ReviveParams.extra` recycle/force
    /// carriers are honored (`recycle`, `force` booleans).
    pub fn seat_revive(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &ReviveParams,
    ) -> Result<ReviveResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        if !root.join("ledger").join("roster.md").exists() {
            return Err(make_error(
                "INVALID_PARAMS",
                "未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）",
                3,
            ));
        }
        let target = params
            .name
            .as_deref()
            .or(params.seat.as_deref())
            .or(params.role.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        if target.is_empty() {
            return Err(invalid_params("缺少席位名（name/seat/role）"));
        }
        let env = self.block3_env();
        let parse_opts = roster::ParseRosterOptions {
            default_mode: Some("M".to_string()),
            ..Default::default()
        };
        let parsed = roster::parse_roster_with_options_with_env(&root, &parse_opts, &env)
            .map_err(|e| crate::error::internal(format!("parseRoster 失败: {e}")))?;
        let local_members: Vec<roster::RosterMember> = parsed
            .members
            .iter()
            .filter(|m| roster::is_local_seat(m))
            .cloned()
            .collect();
        let Some(member) = parsed
            .members
            .iter()
            .find(|m| m.role == target || m.name == target)
            .cloned()
        else {
            let available: Vec<String> = local_members
                .iter()
                .filter(|m| m.hc_term.as_deref().is_some_and(|t| !t.is_empty() && t != "—"))
                .map(|m| m.role.clone())
                .collect();
            let list = if available.is_empty() {
                "（空）".to_string()
            } else {
                available.join(", ")
            };
            return Err(make_error(
                "INVALID_PARAMS",
                format!("roster 无可用成员 \"{target}\"；可选: {list}"),
                3,
            ));
        };
        let role = if member.role.is_empty() {
            member.name.clone()
        } else {
            member.role.clone()
        };
        if !roster::is_local_seat(&member) {
            let runtime = if member.runtime.is_empty() {
                "external".to_string()
            } else {
                member.runtime.clone()
            };
            return Ok(ReviveResult {
                ok: Some(true),
                workspace_id: params.workspace_id.clone().map(Some),
                name: Some(Some(target.clone())),
                seat: Some(Some(target)),
                exit_code: Some(0),
                stdout: Some(Some(format!(
                    "席位 \"{role}\" 为非 local 运行归属（runtime={runtime}），跳过本地终端恢复席位"
                ))),
                stderr: None,
                code: None,
                error: None,
                extra: Default::default(),
            });
        }
        if let Some(eng) = member.engine.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "—") {
            let catalog = codinghub_engines::load_engine_capabilities(None);
            if let Some(cap) = codinghub_engines::find_engine_capability(eng, &catalog) && !cap.seat {
                let msg = format!("席位 \"{role}\" 使用引擎 \"{}\"，按 D-141 不能作为正式席位恢复；请使用 codinghub rotate {role} --engine <正席引擎> 迁移", cap.id);
                return Ok(ReviveResult { ok: Some(false), workspace_id: params.workspace_id.clone().map(Some), name: Some(Some(target.clone())), seat: Some(Some(target)), exit_code: Some(2), stdout: None, stderr: Some(Some(msg.clone())), code: Some(Some("unsupported_seat_engine".into())), error: Some(Some(msg)), extra: Default::default() });
            }
        }
        // Terminal-name gate (JS CLI targets filter): a local seat
        // without a terminal name (`hc_term` empty/`—`) is not a
        // revive target at all — exit 3, never launch a fresh
        // terminal for a decommissioned/unbound seat.
        let hc_term_value = member.hc_term.clone().unwrap_or_default();
        if hc_term_value.trim().is_empty() || hc_term_value.trim() == "—" {
            return Err(make_error(
                "INVALID_PARAMS",
                format!("roster 无可用成员 \"{role}\"（hc 终端名为空）"),
                3,
            ));
        }
        let recycle = params.extra.get("recycle").and_then(Value::as_bool) == Some(true)
            || params.extra.get("mode").and_then(Value::as_str) == Some("recycle");
        let force = params.extra.get("force").and_then(Value::as_bool) == Some(true);
        // Recycle/force authority (JS revive.mjs CLI gate): only a
        // verified `leader` or the verified host `human` may recycle;
        // every other seat (supervisor/architect/verifier/…) is
        // refused with exit 2 before any terminal is touched.
        if (recycle || force)
            && !caller.is_leader()
            && !caller.is_verified_host_human()
        {
            let label = caller
                .position
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(caller.seat.as_deref())
                .unwrap_or("unknown");
            return Err(make_error(
                "ROLE_FORBIDDEN",
                format!(
                    "权限越界：hc 终端内代理 \"{label}\" 禁止执行 --recycle（仅允许 leader 或宿主机 human）"
                ),
                2,
            ));
        }
        // Heal context from the service template + per-call wiring.
        let logs: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut heal_ctx = self.revive_template.clone();
        heal_ctx.root = root.clone();
        heal_ctx.members = local_members;
        heal_ctx.roster = Some(parsed.clone());
        heal_ctx.full_access = parsed.full_access;
        heal_ctx.env = Some(env.clone());
        // The template's gateway is mandatory; the block-3 seams
        // only fill slots the template left unset. HealContext::new
        // pre-wires label/keys from the gateway, so a block-3
        // override replaces that default only when explicitly set.
        if heal_ctx.get_terminal.is_none() {
            heal_ctx.get_terminal = self.block3_get_terminal.clone();
        }
        if let Some(set_label) = &self.block3_set_label {
            heal_ctx.set_label = Some(set_label.clone());
        }
        if let Some(send_keys) = &self.block3_send_keys {
            heal_ctx.send_keys = Some(send_keys.clone());
        }
        let logs_sink = logs.clone();
        heal_ctx.on_log = Arc::new(move |event: &str, detail: &str| {
            logs_sink
                .lock()
                .expect("revive log lock")
                .push(format!("· {event}: {detail}"));
        });
        let hc_term = member.hc_term.clone().unwrap_or_default();
        let observation = if hc_term.is_empty() {
            None
        } else {
            heal_ctx.get_terminal(&root, &hc_term)
        };
        let g = observation.unwrap_or_else(|| watchdog::TerminalObservation {
            error: true,
            state: Some("dead".to_string()),
            ..Default::default()
        });
        let obs = revive::ReviveMemberObs {
            member: member.clone(),
            g,
            core_seat_state: None,
            resume_runtime: None,
        };
        let lifecycle = revive::member_lifecycle_state(
            Some(&root),
            Some(&role),
            &obs.g.labels,
        );
        if lifecycle.as_deref() == Some("rotating") {
            let detail =
                "当前处于 rotating 新生中，禁止重启/恢复席位（待新会话 --complete 解标，或按 D-014 分级介入规则处理）"
                    .to_string();
            return Ok(ReviveResult {
                ok: Some(false),
                workspace_id: params.workspace_id.clone().map(Some),
                name: Some(Some(target.clone())),
                seat: Some(Some(target)),
                exit_code: Some(4),
                stdout: None,
                stderr: None,
                code: Some(Some("rotating".to_string())),
                error: Some(Some(detail)),
                extra: Default::default(),
            });
        }
        if !recycle {
            let needs_opts = revive::NeedsHealOptions {
                env: Some(env.clone()),
                core_seat_state: revive::query_core_seat_state_for_revive(&obs.member, self.seat_state_source.as_ref(), &root, &env, None),
                rotate_settings: heal_ctx.rotate_settings.clone(),
                proc_root: Some(heal_ctx.proc_root.clone()),
                ..Default::default()
            };
            if !revive::needs_heal(&obs, Some(&root), &needs_opts) {
                let status = obs.g.status_state.clone().unwrap_or_else(|| "live".to_string());
                return Ok(ReviveResult {
                    ok: Some(true),
                    workspace_id: params.workspace_id.clone().map(Some),
                    name: Some(Some(target.clone())),
                    seat: Some(Some(target)),
                    exit_code: Some(0),
                    stdout: Some(Some(format!(
                        "✓ {role} 已在线（{hc_term}，status={status}），无需恢复席位"
                    ))),
                    stderr: None,
                    code: None,
                    error: None,
                    extra: Default::default(),
                });
            }
        }
        let outcome = if recycle {
            let rctx = revive::RecycleContext {
                heal: heal_ctx.clone(),
                force,
                seat_state_source: Arc::clone(&self.seat_state_source),
                core_state_timeout_ms: None,
            };
            revive::recycle_member(&obs, &rctx)?
        } else {
            heal_ctx.ignore_hold = true;
            revive::heal_member(&obs, &heal_ctx)?
        };
        let stdout_text = {
            let guard = logs.lock().expect("revive log lock");
            if guard.is_empty() {
                None
            } else {
                Some(guard.join("\n"))
            }
        };
        Ok(ReviveResult {
            ok: Some(outcome.ok),
            workspace_id: params.workspace_id.clone().map(Some),
            name: Some(Some(target.clone())),
            seat: Some(Some(target)),
            exit_code: Some(if outcome.ok { 0 } else { 4 }),
            stdout: stdout_text.map(Some),
            stderr: None,
            code: if outcome.ok {
                None
            } else {
                Some(Some(outcome.reason.clone()))
            },
            error: if outcome.ok {
                None
            } else {
                Some(Some(outcome.detail.clone()))
            },
            extra: Default::default(),
        })
    }

    // -- rotate.* actions (block 4, rotate.mjs verbs) -------------------

    fn rotate_role_of(params: &RotateActionParams) -> String {
        params
            .role
            .as_deref()
            .or(params.seat.as_deref())
            .or(params.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string()
    }

    fn rotate_flat_or_target(
        flat: &Option<String>,
        target: &Option<Option<String>>,
    ) -> Option<String> {
        if let Some(v) = flat.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(v.to_string());
        }
        target
            .as_ref()
            .and_then(|o| o.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    /// C1448 §4.5: RPC flag fields accept both camelCase and
    /// snake_case spellings (`hardFallback`/`hard_fallback`,
    /// `detachedWorker`/`detached_worker`, `skipWait`/`skip_wait`),
    /// aligned with the CLI flag names (`--hard-fallback`,
    /// `--detached-worker`, `--skip-wait`).
    fn extra_flag<'a>(
        get: impl Fn(&str) -> Option<&'a Value>,
        camel: &str,
        snake: &str,
    ) -> bool {
        get(camel).and_then(Value::as_bool) == Some(true)
            || get(snake).and_then(Value::as_bool) == Some(true)
    }

    fn rotate_opts_from_action(params: &RotateActionParams) -> rotate::prepare::CmdOpts {
        let target = &params.target;
        let pick = |flat: &Option<String>, slot: &Option<Option<String>>| {
            Self::rotate_flat_or_target(flat, slot)
        };
        rotate::prepare::CmdOpts {
            engine: pick(
                &params.target_engine,
                target.as_ref().map(|t| &t.engine).unwrap_or(&None),
            ),
            model: pick(
                &params.target_model,
                target.as_ref().map(|t| &t.model).unwrap_or(&None),
            ),
            effort: pick(
                &params.target_effort,
                target.as_ref().map(|t| &t.effort).unwrap_or(&None),
            ),
            profile: pick(
                &params.target_profile,
                target.as_ref().map(|t| &t.profile).unwrap_or(&None),
            ),
            hard_fallback: Self::extra_flag(|k| params.extra.get(k), "hardFallback", "hard_fallback"),
            inline: params.extra.get("inline").and_then(Value::as_bool) == Some(true),
            detached_worker: Self::extra_flag(
                |k| params.extra.get(k),
                "detachedWorker",
                "detached_worker",
            ),
            skip_wait: Self::extra_flag(|k| params.extra.get(k), "skipWait", "skip_wait"),
        }
    }

    fn rotate_opts_from_trigger(params: &RotateTriggerParams) -> rotate::prepare::CmdOpts {
        let target = &params.target;
        let pick = |flat: &Option<String>, slot: &Option<Option<String>>| {
            Self::rotate_flat_or_target(flat, slot)
        };
        rotate::prepare::CmdOpts {
            engine: pick(
                &params.target_engine,
                target.as_ref().map(|t| &t.engine).unwrap_or(&None),
            ),
            model: pick(
                &params.target_model,
                target.as_ref().map(|t| &t.model).unwrap_or(&None),
            ),
            effort: pick(
                &params.target_effort,
                target.as_ref().map(|t| &t.effort).unwrap_or(&None),
            ),
            profile: pick(
                &params.target_profile,
                target.as_ref().map(|t| &t.profile).unwrap_or(&None),
            ),
            hard_fallback: Self::extra_flag(|k| params.extra.get(k), "hardFallback", "hard_fallback"),
            inline: params.extra.get("inline").and_then(Value::as_bool) == Some(true),
            detached_worker: Self::extra_flag(
                |k| params.extra.get(k),
                "detachedWorker",
                "detached_worker",
            ),
            skip_wait: Self::extra_flag(|k| params.extra.get(k), "skipWait", "skip_wait"),
        }
    }

    /// Shared driver for the six cmd* verbs: gate already applied by
    /// the caller, roster context resolved, `RotateCliError` mapped
    /// to `CoreRpcError` with the JS exit code preserved.
    fn rotate_run_action<F>(
        &self,
        caller: &VerifiedCaller,
        root: &Path,
        role: &str,
        opts: rotate::prepare::CmdOpts,
        op: F,
    ) -> Result<Value, CoreRpcError>
    where
        F: FnOnce(
            &rotate::prepare::CmdParams,
            &rotate::RotateDeps,
            &rotate::LogFn,
        ) -> Result<rotate::prepare::CmdActionOutcome, rotate::RotateCliError>,
    {
        let (roster, member) =
            rotate::prepare::resolve_rotate_context(root, role).map_err(CoreRpcError::from)?;
        let mut deps = self.rotate_deps_for_caller(root, Some(caller));
        if deps.roster.is_none() { deps.roster = Some(roster.clone()); }
        let logs: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let logs_sink = Arc::clone(&logs);
        // C1475 §3.4: every core-driven rotate action mirrors its
        // log lines into the seat's `rotate.log` (in addition to
        // the in-memory sink), success and failure alike.
        let log_root = root.to_path_buf();
        let log_role = role.to_string();
        let on_log: rotate::LogFn = Arc::new(move |event: &str, detail: &str| {
            rotate::lock::append_rotate_log(&log_root, &log_role, event, detail);
            logs_sink
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(format!("· {event}: {detail}"));
        });
        let cmd_params = rotate::prepare::CmdParams {
            root: root.to_path_buf(),
            roster,
            member,
            caller: rotate::RotateCaller::from_verified(caller),
            opts,
            worker_nonce: None,
        };
        let outcome = op(&cmd_params, &deps, &on_log).map_err(CoreRpcError::from)?;
        Ok(serde_json::json!({
            "ok": true,
            "exitCode": outcome.exit_code,
            "stdout": outcome.stdout,
            "newNativeId": outcome.new_native_id,
            // C1467 §2: detached-surgery launch semantics — only a
            // really-spawned independent worker reports started/pid.
            "started": outcome.started,
            "pid": outcome.pid,
        }))
    }

    fn rotate_action_entry(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
        op: fn(
            &rotate::prepare::CmdParams,
            &rotate::RotateDeps,
            &rotate::LogFn,
        ) -> Result<rotate::prepare::CmdActionOutcome, rotate::RotateCliError>,
    ) -> Result<Value, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(
            caller,
            params
                .project_root
                .as_deref()
                .or(params.dir.as_deref()),
        )?;
        let role = Self::rotate_role_of(params);
        if role.is_empty() {
            return Err(invalid_params("缺少席位名（role/seat/name）"));
        }
        self.rotate_run_action(caller, &root, &role, Self::rotate_opts_from_action(params), op)
    }

    /// `rotate.prepare` (`cmdPrepare`). C1460 §3: with `shout`
    /// (rpc-types field, `extra` compatible) set, a successful
    /// prepare also dispatches the auto-mode write-instruction
    /// shout in the background (server.mjs `sendAutoRotateShout`:
    /// bound to the current native session, `sessionScoped`,
    /// `urgent`, `from: "rotate"`, old terminal/engine pinned).
    /// Shout failure never fails the prepare — the result carries
    /// `shoutQueued` / `shoutBackground` either way.
    pub fn rotate_prepare(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        let shout = params.shout == Some(true)
            || params.extra.get("shout").and_then(Value::as_bool) == Some(true);
        let verified = gate(caller)?;
        let root = self.resolve_root(
            verified,
            params
                .project_root
                .as_deref()
                .or(params.dir.as_deref()),
        )?;
        let role = Self::rotate_role_of(params);
        let mut value =
            self.rotate_action_entry(Some(verified), params, rotate::prepare::cmd_prepare)?;
        if shout {
            if let Ok(text) =
                rotate::handoff::build_rotate_write_instruction(&role, "auto", None)
                && !text.trim().is_empty()
            {
                let deps = self.rotate_deps_for(&root);
                let member_engine = roster::parse_roster(&root)
                    .ok()
                    .and_then(|parsed| {
                        parsed
                            .members
                            .into_iter()
                            .find(|m| m.role == role || m.name == role)
                    });
                let (term, engine, bound_native_id) = match &member_engine {
                    Some(member) => (
                        member.hc_term.clone(),
                        member
                            .engine
                            .clone()
                            .filter(|s| !s.is_empty() && s != "—"),
                        rotate::lock::normalize_native_id(member.native_id.as_deref()),
                    ),
                    None => (None, None, None),
                };
                let root_c = root.clone();
                let role_c = role.clone();
                std::thread::spawn(move || {
                    let opts = rotate::DeliverCallOpts {
                        await_ms: rotate::surgery::mail_await_ms(&deps),
                        from: "rotate".to_string(),
                        session_scoped: true,
                        bound_native_id,
                        urgent: true,
                        engine,
                        term,
                        env: deps.env.clone(),
                        ..Default::default()
                    };
                    let _ = rotate::lock::deliver_system_now_prefer_server(
                        &root_c, &role_c, &text, &opts, &deps,
                    );
                });
            }
            if let Some(obj) = value.as_object_mut() {
                obj.insert("shoutQueued".to_string(), Value::Bool(true));
                obj.insert("shoutBackground".to_string(), Value::Bool(true));
            }
        }
        Ok(value)
    }

    /// `rotate.exec` (`cmdExec`)
    pub fn rotate_exec(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        self.rotate_action_entry(caller, params, rotate::prepare::cmd_exec)
    }

    /// `rotate.complete` (`cmdComplete`)
    pub fn rotate_complete(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        self.rotate_action_entry(caller, params, rotate::prepare::cmd_complete)
    }

    /// `rotate.cancel` (`cmdCancel`)
    pub fn rotate_cancel(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        self.rotate_action_entry(caller, params, rotate::prepare::cmd_cancel)
    }

    /// `rotate.force` (`cmdForce`)
    pub fn rotate_force(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        self.rotate_action_entry(caller, params, rotate::prepare::cmd_force)
    }

    /// `rotate.adopt` (internal `cmdAdopt`, host-human only)
    pub fn rotate_adopt(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<Value, CoreRpcError> {
        self.rotate_action_entry(caller, params, rotate::prepare::cmd_adopt)
    }

    /// `rotate.trigger` (portal shape): dispatch by `mode` —
    /// `cancel` -> cmdCancel, `force` -> cmdForce, otherwise
    /// (auto/absent) -> cmdPrepare.
    pub fn rotate_trigger(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateTriggerParams,
    ) -> Result<Value, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(
            caller,
            params
                .project_root
                .as_deref()
                .or(params.dir.as_deref()),
        )?;
        let role = params
            .role
            .as_deref()
            .or(params.seat.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        if role.is_empty() {
            return Err(invalid_params("缺少席位名（role/seat）"));
        }
        let opts = Self::rotate_opts_from_trigger(params);
        let mode = params.mode.as_deref().unwrap_or("").trim().to_lowercase();
        let op: fn(
            &rotate::prepare::CmdParams,
            &rotate::RotateDeps,
            &rotate::LogFn,
        ) -> Result<rotate::prepare::CmdActionOutcome, rotate::RotateCliError> =
            match mode.as_str() {
                "cancel" => rotate::prepare::cmd_cancel,
                "force" => rotate::prepare::cmd_force,
                _ => rotate::prepare::cmd_prepare,
            };
        self.rotate_run_action(caller, &root, &role, opts, op)
    }

    /// `rotate.search` (read-only archive search)
    pub fn rotate_search(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateSearchParams,
    ) -> Result<RotateSearchResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(caller, params.project_root.as_deref())?;
        Ok(rotate::search::search_archive_params(&root, params))
    }

    /// `rotate.active`: seats currently holding a rotate lock
    /// (C1490 §VI lock-centric: a lock without a roster terminal
    /// still lists, a leftover label without a lock never lists)
    /// with a `rotating` / `rotating_blocked` lifecycle state (a legacy
    /// lock phase `rotate_failed` maps to `rotating_blocked`),
    /// scanned across EVERY registered project plus the caller's
    /// project (server.mjs `collectActiveRotates` parity), the
    /// live PTY-locked terminals (`collectActivePtyLocks` parity —
    /// really collected, never a constant empty list), plus the
    /// over-threshold roll-up (`collect_over_thresholds`, C1460
    /// §4: project seats + standalone panes).
    pub fn rotate_active(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateActionParams,
    ) -> Result<RotateActiveResult, CoreRpcError> {
        fn pty_lock_item(
            term: &str,
            address: Option<&str>,
            name: Option<&str>,
            labels: &std::collections::BTreeMap<String, String>,
            now_ms: i64,
        ) -> Option<RotatePtyLockItem> {
            let mut map = Map::new();
            for (k, v) in labels {
                map.insert(k.clone(), Value::String(v.clone()));
            }
            let info = codinghub_mail::pty_lock::parse_pty_lock_from_labels(&map, now_ms)?;
            Some(RotatePtyLockItem {
                hc_term: Some(Some(term.to_string())),
                address: Some(Some(
                    address
                        .map(str::to_string)
                        .unwrap_or_else(|| term.to_string()),
                )),
                name: Some(name.map(str::to_string)),
                reason: info.reason.clone(),
                message: Some(
                    (!info.message.trim().is_empty()).then(|| info.message.clone()),
                ),
                locked_at: Some(info.locked_at),
                extra: Default::default(),
            })
        }
        let caller = gate(caller)?;
        let root = self.resolve_root(
            caller,
            params
                .project_root
                .as_deref()
                .or(params.dir.as_deref()),
        )?;
        // All registered projects (registry) + the caller's own
        // project, deduped, existing dirs only.
        let mut roots: Vec<PathBuf> = vec![root.clone()];
        let registry =
            watchdog_daemon::read_registry_at(&self.registry_path, traits::now_ms());
        for entry in &registry.projects {
            let dir = PathBuf::from(&entry.dir);
            if dir.exists() && !roots.contains(&dir) {
                roots.push(dir);
            }
        }
        let mut items: Vec<RotateActiveItem> = Vec::new();
        let mut locks: Vec<RotatePtyLockItem> = Vec::new();
        let mut seen_lock_keys: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for proj_root in &roots {
            let deps = self.rotate_deps_for(proj_root);
            let project = proj_root
                .file_name()
                .map(|n| n.to_string_lossy().to_string());
            let proj_snaps = self.terminal_io.list_terminals(proj_root).unwrap_or_default();
            let norm_dir = |raw: &str| raw.trim().trim_end_matches('/').to_string();
            let proj_dir_norm = norm_dir(&proj_root.to_string_lossy());
            let resolve_live_address = |role: &str| -> Option<String> {
                let addr_of = |snap: &traits::TerminalSnapshot| -> Option<String> {
                    snap.address
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| (!snap.hc_term.trim().is_empty()).then(|| snap.hc_term.clone()))
                };
                let candidates: Vec<&traits::TerminalSnapshot> = proj_snaps
                    .iter()
                    .filter(|snap| {
                        if !snap.live {
                            return false;
                        }
                        let role_match = snap
                            .labels
                            .get("codinghub.role")
                            .or_else(|| snap.labels.get("codinghub.seat"))
                            .map(|s| s.trim() == role)
                            .unwrap_or(false);
                        if !role_match {
                            return false;
                        }
                        match snap
                            .labels
                            .get("codinghub.dir")
                            .map(|s| norm_dir(s))
                            .filter(|s| !s.is_empty())
                        {
                            Some(d) => d == proj_dir_norm,
                            None => {
                                let cwd_in_proj = snap
                                    .cwd
                                    .as_deref()
                                    .map(|p| norm_dir(&p.to_string_lossy()))
                                    .is_some_and(|c| {
                                        !c.is_empty()
                                            && (c == proj_dir_norm
                                                || c.starts_with(&format!("{proj_dir_norm}/")))
                                    });
                                if !cwd_in_proj {
                                    return false;
                                }
                                snap.labels
                                    .get("codinghub.project")
                                    .map(|s| s.trim())
                                    .filter(|s| !s.is_empty())
                                    .is_none_or(|p| project.as_deref() == Some(p))
                            }
                        }
                    })
                    .collect();
                if candidates.len() == 1 {
                    return addr_of(candidates[0]);
                }
                if candidates.len() > 1 {
                    let rotating: Vec<&traits::TerminalSnapshot> = candidates
                        .into_iter()
                        .filter(|snap| {
                            snap.labels
                                .get("codinghub.lifecycle")
                                .map(|s| s.trim())
                                .is_some_and(|v| v == "rotating" || v == "rotating_blocked")
                        })
                        .collect();
                    if rotating.len() == 1 {
                        return addr_of(rotating[0]);
                    }
                }
                None
            };
            // C1490 §VI: rotate.active is lock-centric. A seat
            // lists iff it holds a rotate lock — a leftover
            // lifecycle label without a lock never lists, and a
            // lock whose seat has no (usable) roster terminal
            // still lists (member loop tolerates empty terms;
            // the orphan scan below covers roles with no roster
            // row at all).
            let lock_state = |lock: &Value| -> &'static str {
                if lock.get("blocked") == Some(&Value::Bool(true))
                    || lock.get("phase").and_then(Value::as_str) == Some("rotate_failed")
                {
                    "rotating_blocked"
                } else {
                    "rotating"
                }
            };
            let members: Vec<roster::RosterMember> =
                if proj_root.join("ledger").join("roster.md").exists() {
                    roster::parse_roster(proj_root)
                        .map(|parsed| parsed.members)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
            let mut handled_roles: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for member in &members {
                handled_roles.insert(member.role.clone());
                let term = member
                    .hc_term
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "—")
                    .unwrap_or_default()
                    .to_string();
                let (obs, labels) = if term.is_empty() {
                    (
                        rotate::RotateTermObs::default(),
                        std::collections::BTreeMap::new(),
                    )
                } else {
                    let obs = deps.hc_get_obs(&term);
                    let labels = if obs.error {
                        Default::default()
                    } else {
                        obs.labels.clone()
                    };
                    // PTY locks from the member observation.
                    if let Some(item) = pty_lock_item(
                        &term,
                        obs.address.as_deref(),
                        obs.name.as_deref(),
                        &labels,
                        deps.now_ms(),
                    ) {
                        let key = item
                            .address
                            .clone()
                            .flatten()
                            .unwrap_or_else(|| term.clone());
                        if seen_lock_keys.insert(key) {
                            locks.push(item);
                        }
                    }
                    (obs, labels)
                };
                let Some(lock) = rotate::lock::read_rotate_lock(proj_root, &member.role)
                else {
                    continue;
                };
                let state = rotate::lock::is_role_rotating(
                    proj_root,
                    &member.role,
                    &labels,
                    &rotate::lock::IsRoleRotatingOpts {
                        now_ms: Some(deps.now_ms()),
                        ..Default::default()
                    },
                    &deps,
                )
                .map(|state| {
                    if state == "rotating"
                        && lock.get("phase").and_then(Value::as_str) == Some("rotate_failed")
                    {
                        "rotating_blocked".to_string()
                    } else {
                        state.to_string()
                    }
                })
                .unwrap_or_else(|| lock_state(&lock).to_string());
                let lock_str = |key: &str| {
                    lock.get(key)
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                };
                items.push(RotateActiveItem {
                    project: Some(project.clone()),
                    dir: Some(Some(proj_root.to_string_lossy().to_string())),
                    role: Some(Some(member.role.clone())),
                    hc_term: Some(if term.is_empty() {
                        None
                    } else {
                        Some(term)
                    }),
                    address: Some(
                        obs.address
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| resolve_live_address(&member.role)),
                    ),
                    engine: Some(Some(
                        lock_str("engine").unwrap_or_else(|| {
                            member
                                .engine
                                .clone()
                                .filter(|s| !s.is_empty() && s != "—")
                                .unwrap_or_default()
                        }),
                    )),
                    lifecycle: Some(Some(state)),
                    phase: Some(lock_str("phase")),
                    mode: Some(lock_str("mode")),
                    started_at: Some(
                        lock.get("startedAt").and_then(Value::as_i64),
                    ),
                    extra: Default::default(),
                });
            }
            // C1490 §VI orphan scan: handoff dirs holding a lock
            // but no roster member (or no roster at all) still list.
            let handoffs_dir = proj_root.join("work").join("handoffs");
            if let Ok(entries) = std::fs::read_dir(&handoffs_dir) {
                let mut orphan_roles: Vec<String> = entries
                    .flatten()
                    .filter(|e| e.path().is_dir())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .filter(|role| !handled_roles.contains(role))
                    .collect();
                orphan_roles.sort();
                for role_name in orphan_roles {
                    let Some(lock) = rotate::lock::read_rotate_lock(proj_root, &role_name)
                    else {
                        continue;
                    };
                    let lock_str = |key: &str| {
                        lock.get(key)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    };
                    let hc_term = lock
                        .get("hcTerm")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && *s != "—")
                        .map(str::to_string);
                    let live_addr = resolve_live_address(&role_name);
                    items.push(RotateActiveItem {
                        project: Some(project.clone()),
                        dir: Some(Some(proj_root.to_string_lossy().to_string())),
                        role: Some(Some(role_name)),
                        hc_term: Some(hc_term),
                        address: Some(live_addr),
                        engine: Some(lock_str("engine")),
                        lifecycle: Some(Some(lock_state(&lock).to_string())),
                        phase: Some(lock_str("phase")),
                        mode: Some(lock_str("mode")),
                        started_at: Some(lock.get("startedAt").and_then(Value::as_i64)),
                        extra: Default::default(),
                    });
                }
            }
            // PTY locks across every terminal of this project.
            for snap in &proj_snaps {
                let term_key = snap
                    .address
                    .clone()
                    .unwrap_or_else(|| snap.hc_term.clone());
                if term_key.is_empty() || seen_lock_keys.contains(&term_key) {
                    continue;
                }
                if let Some(item) = pty_lock_item(
                    &snap.hc_term,
                    snap.address.as_deref(),
                    snap.name.as_deref(),
                    &snap.labels,
                    traits::now_ms(),
                ) {
                    seen_lock_keys.insert(term_key);
                    locks.push(item);
                }
            }
        }
        // C1460 §4: over-threshold badges (project seats + standalone
        // panes) via the watchdog collector (server.mjs parity).
        let env = self.watchdog_env();
        let caller_deps = self.rotate_deps_for(&root);
        let over_thresholds = watchdog::collect_over_thresholds(
            &self.registry_path,
            &env,
            caller_deps.now_ms(),
            &self.rotate_settings_path,
            &self.terminal_io,
            &self.mail_sender,
        );
        Ok(RotateActiveResult {
            ok: Some(true),
            active: items,
            locks,
            over_thresholds,
            extra: Default::default(),
        })
    }

    /// `rotate.capabilities`: agent-panel capability collection with
    /// a snapshot-file fallback (injected fetch first, then the
    /// deps-pinned snapshot JSON; empty agents when neither exists).
    pub fn rotate_capabilities(
        &self,
        caller: Option<&VerifiedCaller>,
    ) -> Result<RotateCapabilitiesResult, CoreRpcError> {
        gate(caller)?;
        let deps = self.rotate_deps_for(&self.default_root);
        let fetched = deps
            .capabilities_fetch
            .as_ref()
            .and_then(|f| f())
            .filter(|v| v.is_object());
        let snapshot = fetched.or_else(|| {
            deps.capabilities_snapshot_path
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .and_then(|p| std::fs::read_to_string(p).ok())
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .filter(|v| v.is_object())
        });
        // C1475 §4.2: when no fetch/snapshot is pinned, fall back
        // to the real agent-panel snapshot location
        // (`$AGENT_PANEL_DATA_DIR/rotate-capabilities.json`, else
        // `~/.agent-panel/rotate-capabilities.json`, server.mjs
        // `rotateCapabilitiesSnapshotPath` parity) instead of an
        // unconditional empty capability list.
        let snapshot = snapshot.or_else(|| {
            let default_path = match deps
                .env
                .get("AGENT_PANEL_DATA_DIR")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
            {
                Some(dir) => PathBuf::from(dir).join("rotate-capabilities.json"),
                None => deps
                    .home_dir_path()
                    .join(".agent-panel")
                    .join("rotate-capabilities.json"),
            };
            std::fs::read_to_string(&default_path)
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .filter(|v| v.is_object())
        });
        let Some(source) = snapshot else {
            return Ok(RotateCapabilitiesResult {
                ok: Some(true),
                updated_at: None,
                agents: Vec::new(),
                extra: Default::default(),
            });
        };
        let agents = source
            .get("agents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(RotateCapabilitiesResult {
            ok: Some(true),
            updated_at: source.get("updatedAt").cloned().map(Some),
            agents,
            extra: Default::default(),
        })
    }

    /// `rotate.cancelHttp` (portal shape): cmdCancel reported in the
    /// frozen HTTP result shape (failure variants ride `ok:false`
    /// with `code`/`error`/`exitCode` instead of an RPC error).
    pub fn rotate_cancel_http(
        &self,
        caller: Option<&VerifiedCaller>,
        params: &RotateCancelHttpParams,
    ) -> Result<RotateCancelHttpResult, CoreRpcError> {
        let caller = gate(caller)?;
        let root = self.resolve_root(
            caller,
            params
                .project_root
                .as_deref()
                .or(params.dir.as_deref()),
        )?;
        let role = params
            .name
            .as_deref()
            .or(params.role.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_default()
            .to_string();
        let base = RotateCancelHttpResult {
            ok: Some(false),
            workspace_id: params.workspace_id.clone().map(Some),
            name: Some(if role.is_empty() { None } else { Some(role.clone()) }),
            stdout: None,
            stderr: None,
            exit_code: None,
            code: None,
            error: None,
            timeout: None,
            extra: Default::default(),
        };
        if role.is_empty() {
            return Ok(RotateCancelHttpResult {
                error: Some(Some("缺少席位名（name/role）".to_string())),
                exit_code: Some(2),
                code: Some(Some(codes::INVALID_PARAMS.to_string())),
                ..base
            });
        }
        let action_params = RotateActionParams {
            project_root: Some(root.to_string_lossy().to_string()),
            role: Some(role),
            ..Default::default()
        };
        match self.rotate_action_entry(Some(caller), &action_params, rotate::prepare::cmd_cancel) {
            Ok(value) => Ok(RotateCancelHttpResult {
                ok: Some(true),
                stdout: Some(value.get("stdout").and_then(Value::as_str).map(str::to_string)),
                exit_code: Some(
                    value.get("exitCode").and_then(Value::as_i64).unwrap_or(0) as i32,
                ),
                ..base
            }),
            Err(e) => Ok(RotateCancelHttpResult {
                error: Some(Some(e.message)),
                exit_code: Some(e.exit_code),
                code: Some(Some(e.code)),
                ..base
            }),
        }
    }

    // -- dispatcher (this block's methods) ------------------------------

    /// JSON dispatcher for this block's methods
    /// (`schedule.*` + `rotate.settings*`). Later blocks extend it;
    /// unknown methods fail with `UNKNOWN_METHOD` (exit 2).
    pub fn dispatch_json(
        &self,
        method: &str,
        caller: Option<&VerifiedCaller>,
        params: Value,
    ) -> Result<Value, CoreRpcError> {
        fn decode<T: serde::de::DeserializeOwned>(
            method: &str,
            v: Value,
        ) -> Result<T, CoreRpcError> {
            serde_json::from_value(v).map_err(|e| {
                CoreRpcError::invalid_params(format!("invalid params for {method}: {e}"))
            })
        }
        fn encode<T: serde::Serialize>(method: &str, v: &T) -> Result<Value, CoreRpcError> {
            serde_json::to_value(v)
                .map_err(|e| CoreRpcError::internal(format!("failed to encode {method} result: {e}")))
        }
        match method {
            "schedule.list" => {
                let p: ScheduleListParams = decode(method, params)?;
                encode(method, &self.schedule_list(caller, &p)?)
            }
            "schedule.upsert" => {
                let p: ScheduleUpsertParams = decode(method, params)?;
                encode(method, &self.schedule_upsert(caller, &p)?)
            }
            "schedule.delete" => {
                let p: ScheduleDeleteParams = decode(method, params)?;
                encode(method, &self.schedule_delete(caller, &p)?)
            }
            "schedule.toggle" => {
                let p: ScheduleToggleParams = decode(method, params)?;
                encode(method, &self.schedule_toggle(caller, &p)?)
            }
            "schedule.runNow" => {
                let p: ScheduleRunNowParams = decode(method, params)?;
                encode(method, &self.schedule_run_now(caller, &p)?)
            }
            "rotate.settingsGet" => encode(method, &self.rotate_settings_get(caller)?),
            "rotate.settingsSave" => {
                encode(method, &self.rotate_settings_save_raw(caller, &params)?)
            }
            "rotate.settingsReset" => encode(method, &self.rotate_settings_reset(caller)?),
            "limits.get" => encode(method, &self.limits_get(caller)?),
            "limits.set" => encode(method, &self.limits_set_raw(caller, &params)?),
            "watchdog.status" => encode(method, &self.watchdog_status(caller)?),
            "watchdog.tick" => {
                let p: WatchdogTickParams = decode(method, params)?;
                encode(method, &self.watchdog_tick(caller, &p)?)
            }
            "watchdog.start" => {
                let p: WatchdogStartParams = decode(method, params)?;
                encode(method, &self.watchdog_start(caller, &p)?)
            }
            "watchdog.stop" => {
                let p: WatchdogStopParams = decode(method, params)?;
                encode(method, &self.watchdog_stop(caller, &p)?)
            }
            "watchdog.registry" => encode(method, &self.watchdog_registry(caller)?),
            "watchdog.alerts" => encode(method, &self.watchdog_alerts(caller)?),
            "seat.revive" => {
                let p: ReviveParams = decode(method, params)?;
                encode(method, &self.seat_revive(caller, &p)?)
            }
            "seat.env" => {
                let p: SeatEnvParams = decode(method, params)?;
                encode(method, &self.seat_env_sync(caller, &p)?)
            }
            "seatRuntime.poll" => self.seat_runtime_poll_json(caller, &params),
            "rotate.prepare" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_prepare(caller, &p)
            }
            "rotate.exec" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_exec(caller, &p)
            }
            "rotate.complete" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_complete(caller, &p)
            }
            "rotate.cancel" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_cancel(caller, &p)
            }
            "rotate.force" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_force(caller, &p)
            }
            "rotate.adopt" => {
                let p: RotateActionParams = decode(method, params)?;
                self.rotate_adopt(caller, &p)
            }
            "rotate.trigger" => {
                let p: RotateTriggerParams = decode(method, params)?;
                self.rotate_trigger(caller, &p)
            }
            "rotate.active" => {
                let p: RotateActionParams = decode(method, params)?;
                encode(method, &self.rotate_active(caller, &p)?)
            }
            "rotate.capabilities" => encode(method, &self.rotate_capabilities(caller)?),
            "rotate.search" => {
                let p: RotateSearchParams = decode(method, params)?;
                encode(method, &self.rotate_search(caller, &p)?)
            }
            "rotate.cancelHttp" => {
                let p: RotateCancelHttpParams = decode(method, params)?;
                encode(method, &self.rotate_cancel_http(caller, &p)?)
            }
            _ => Err(CoreRpcError::new(
                codes::UNKNOWN_METHOD,
                format!("unknown lifecycle RPC method: {method}"),
                2,
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codinghub_rpc_types::ScheduleTask;

    struct StubTerminalIo;

    impl TerminalIo for StubTerminalIo {
        fn list_terminals(
            &self,
            _project_root: &Path,
        ) -> Result<Vec<traits::TerminalSnapshot>, CoreRpcError> {
            Ok(Vec::new())
        }
        fn get_terminal(
            &self,
            _term: &str,
        ) -> Result<Option<traits::TerminalSnapshot>, CoreRpcError> {
            Ok(None)
        }
        fn read_terminal(&self, _term: &str) -> Result<String, CoreRpcError> {
            Err(crate::error::internal("no screen".to_string()))
        }
        fn write_terminal(&self, _term: &str, _text: &str) -> Result<(), CoreRpcError> {
            Ok(())
        }
        fn start_terminal(
            &self,
            _req: &traits::TerminalStartRequest,
        ) -> Result<traits::TerminalStartOutcome, CoreRpcError> {
            Ok(traits::TerminalStartOutcome::default())
        }
        fn stop_terminal(&self, _term: &str) -> Result<(), CoreRpcError> {
            Ok(())
        }
    }

    struct StubMailSender;

    impl MailSender for StubMailSender {
        fn send_mail(
            &self,
            _req: &traits::OutboundMailRequest,
        ) -> Result<traits::OutboundMailResult, MailSendError> {
            Ok(traits::OutboundMailResult {
                mail_id: "mail-test".to_string(),
            })
        }
        fn read_mail(
            &self,
            _req: &traits::ReadMailRequest,
        ) -> Result<traits::ReadMailResult, MailSendError> {
            Ok(traits::ReadMailResult::default())
        }
        fn kick_mail(
            &self,
            _project_root: &Path,
            _to: &str,
        ) -> Result<(), MailSendError> {
            Ok(())
        }
    }

    struct StubSeatStateSource;

    impl SeatStateSource for StubSeatStateSource {
        fn list_seat_states(
            &self,
            _project_root: &Path,
        ) -> Result<Vec<Value>, CoreRpcError> {
            Ok(Vec::new())
        }
        fn get_seat_state(
            &self,
            _project_root: &Path,
            _role: &str,
        ) -> Result<Option<Value>, CoreRpcError> {
            Ok(None)
        }
    }

    fn test_service(root: PathBuf, settings: PathBuf) -> LifecycleService {
        LifecycleService::new(
            root,
            settings,
            Arc::new(StubTerminalIo),
            Arc::new(StubMailSender),
            Arc::new(StubSeatStateSource),
        )
    }

    fn caller(seat: Option<&str>, position: Option<&str>, is_subcli: bool) -> VerifiedCaller {
        VerifiedCaller {
            seat: seat.map(str::to_string),
            position: position.map(str::to_string),
            is_host_human: seat.is_none() && position.is_none(),
            is_subcli,
            subcli_job: if is_subcli { Some("job-x".to_string()) } else { None },
            subcli_name: None,
            hc_term: if seat.is_some() { Some("t1".to_string()) } else { None },
            cwd: PathBuf::from("/tmp/ch185-caller-cwd"),
            project_root: None,
            is_external: false,
            source: "test".to_string(),
            pid: Some(4242),
            lang: Some("zh".to_string()),
        }
    }

    #[test]
    fn loop_switches_default_off_and_queryable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(
            dir.path().to_path_buf(),
            dir.path().join("rotate-settings.json"),
        );
        assert!(!service.is_schedule_ticker_enabled());
        assert!(!service.is_watchdog_ticker_enabled());
        let snap = service.loop_switches_snapshot();
        assert!(!snap.schedule_ticker_enabled && !snap.watchdog_ticker_enabled);
        service.loop_switches().set_schedule_ticker_enabled(true);
        assert!(service.is_schedule_ticker_enabled());
        assert!(!service.is_watchdog_ticker_enabled());
        let snap2 = service.loop_switches_snapshot();
        assert!(snap2.schedule_ticker_enabled && !snap2.watchdog_ticker_enabled);
        // standalone switches also default off
        let bare = LifecycleLoopSwitches::new();
        assert!(!bare.is_schedule_ticker_enabled() && !bare.is_watchdog_ticker_enabled());
        let bare_default = LifecycleLoopSwitches::default();
        assert_eq!(bare_default.loop_switches_snapshot(), snap);
    }

    #[test]
    fn caller_gate_rejects_missing_and_subcli() {
        let dir = tempfile::tempdir().expect("tempdir");
        let service = test_service(
            dir.path().to_path_buf(),
            dir.path().join("rotate-settings.json"),
        );
        let params = ScheduleListParams::default();
        let err = service.schedule_list(None, &params).expect_err("missing caller");
        assert_eq!(err.code, "CALLER_UNVERIFIED");
        assert_eq!(err.exit_code, 4);
        let sub = caller(Some("leader"), Some("leader"), true);
        let err2 = service.schedule_list(Some(&sub), &params).expect_err("subcli caller");
        assert_eq!(err2.code, "SUBCLI_FORBIDDEN");
        assert_eq!(err2.exit_code, 2);
        let err3 = service.rotate_settings_get(None).expect_err("missing caller");
        assert_eq!(err3.code, "CALLER_UNVERIFIED");
        let human = caller(None, None, false);
        assert!(service.schedule_list(Some(&human), &params).is_ok());
        // wall-clock free check: crate name / protocol re-export sanity
        assert_eq!(crate_name(), "codinghub-lifecycle");
    }

    #[test]
    fn schedule_task_typecheck_anchor() {
        // Compile-time anchor that the typed task conversion used by the
        // RPC layer is the rpc-types ScheduleTask.
        let task = ScheduleTask::default();
        let _value: Value = schedule_task_to_value(&task);
        let _back = schedule_task_from_value(&_value);
    }

    #[test]
    fn t856r2_limits_set_raw_rejects_seat_and_allows_verified_host_human() {
        let dir = tempfile::tempdir().expect("tempdir");
        let limits_file = dir.path().join("limits.json");
        let service = test_service(
            dir.path().to_path_buf(),
            dir.path().join("rotate-settings.json"),
        )
        .with_limits_path(limits_file.clone());
        assert!(!limits_file.exists());

        // Seat callers (supervisor and leader) must be rejected and file untouched
        for (seat, pos) in [("supervisor", "supervisor"), ("leader", "leader")] {
            let seat_caller = caller(Some(seat), Some(pos), false);
            let err = service
                .limits_set_raw(
                    Some(&seat_caller),
                    &serde_json::json!({ "maxWrite": 6, "maxRunning": 12, "buildSlots": 3 }),
                )
                .expect_err("seat caller must be rejected from limits.set");
            assert_eq!(err.code, "ROLE_FORBIDDEN");
            assert_eq!(err.exit_code, 2);
            assert!(!limits_file.exists(), "limits.json must not be created by seat");
        }

        // Verified host human succeeds
        let human = caller(None, None, false);
        let saved = service
            .limits_set_raw(
                Some(&human),
                &serde_json::json!({ "maxWrite": 3, "maxRunning": 8, "buildSlots": 2 }),
            )
            .expect("verified host human must be allowed");
        assert_eq!(saved.ok, Some(true));
        let before = std::fs::read_to_string(&limits_file).expect("limits.json written");

        // Subsequent seat caller is still rejected and file stays byte-identical
        let seat_caller = caller(Some("supervisor2"), Some("supervisor"), false);
        let err = service
            .limits_set_raw(
                Some(&seat_caller),
                &serde_json::json!({ "maxWrite": 6, "maxRunning": 12, "buildSlots": 3 }),
            )
            .expect_err("seat caller must remain rejected");
        assert_eq!(err.code, "ROLE_FORBIDDEN");
        assert_eq!(std::fs::read_to_string(&limits_file).unwrap(), before);
    }

    #[test]
    fn t856r2_mail_inject_panel_revive_rotate_cwd_not_project_root_keeps_plan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("proj");
        let sub_cwd = proj.join("repo");
        std::fs::create_dir_all(proj.join("ledger")).unwrap();
        std::fs::create_dir_all(&sub_cwd).unwrap();
        std::fs::write(
            proj.join("ledger/roster.md"),
            "| 名字 | 职位 | 引擎 | 状态 | native_id |\n| :--- | :--- | :--- | :--- | :--- |\n| leader | leader | claude | 🟢闲 | s-l |\n| supervisor | supervisor | codex | 🟢闲 | s-s |\n",
        )
        .unwrap();

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let opts = codinghub_engines::MailInjectOptions {
            project_root: Some(proj.clone()),
            cwd: Some(sub_cwd.clone()),
            seat_key: Some("leader".to_string()),
            engines_json_override: Some(repo_root.join("scripts/engines.json")),
            scripts_dir_override: Some(repo_root.join("scripts")),
            data_dir: None,
            user_home: Some(dir.path().to_path_buf()),
            ..Default::default()
        };

        for launch_path in ["panel", "revive", "rotate"] {
            let plan = codinghub_engines::assemble_mail_channel_inject("claude", launch_path, &opts)
                .unwrap_or_else(|e| panic!("assemble failed for {launch_path}: {e}"));
            assert!(
                plan.files.iter().all(|f| !Path::new(&f.path).is_absolute()),
                "{launch_path}: plan.files must never contain absolute paths"
            );
            // Both revive and rotate call materialize_mail_inject_files(&plan.files, &cwd_path)
            let written = crate::revive::materialize_mail_inject_files(&plan.files, &sub_cwd)
                .unwrap_or_else(|e| panic!("{launch_path}: materialize failed: {e}"));
            assert!(written.is_empty(), "{launch_path}: no stray cwd files expected for claude");
            // Verify full plan is preserved into launch argv
            let cmd = crate::revive::apply_mail_inject_to_command("claude --resume s-l", &plan);
            assert!(cmd.contains("--append-system-prompt-file"), "{launch_path}: missing prompt arg in {cmd}");
            assert!(cmd.contains("leader-pretool-hook"), "{launch_path}: missing leader-pretool-hook in {cmd}");
            assert!(cmd.contains("claude-stop-hook.sh"), "{launch_path}: stop-hook must not be dropped in {cmd}");
            assert_eq!(plan.env.get("CODINGHUB_SEAT_ROLE").map(String::as_str), Some("leader"));
        }
    }
}
