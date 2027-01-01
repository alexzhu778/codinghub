//! `m1e`: 1:1 port of `scripts/mail/steps/dispatch.mjs` channel orchestration.
//!
//! Pure channel-routing, parameter merging, step assembly, sibling spool cleanup,
//! unified-lock channel loop (with `C1430` Erratum 22 no-ack timeout -> next channel),
//! and round retry + escalation. Depends only on the `MailChannel` trait, `EngineMailConfig`,
//! and `crate::mail` (no direct terminal read/write).

use crate::channel::{ChannelContext, ChannelMeta, ChannelParamSpec, ChannelProbe, MailChannel};
use crate::config::EngineMailConfig;
use crate::constants::{
    now_epoch_ms, queued_letter, sanitize_reason_code, trail_for, transition_queued,
};
use crate::mail::{append_mail_log, apply_hold, read_mail, settle_mail, LogFields};
use crate::steps::screen::ScreenPair;
use crate::steps::slash_probe::SlashProbeResult;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1e";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/dispatch.mjs";

pub const DEFAULT_ACK_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_RETRY_WAIT_MS: u64 = 3_000;
pub const DEFAULT_MAX_FAIL_ROUNDS: u32 = 3;
/// Grace window to wait for a cancelled channel worker thread to actually exit
/// before declaring it stuck and refusing to switch channels / release lock.
pub const CANCEL_JOIN_GRACE_MS: u64 = 1_500;

/// Settles a letter to `dead` ONLY if it is still unread in `queue/`.
pub fn settle_queued_dead(
    root: &Path,
    role: &str,
    id: &str,
    patch: Map<String, Value>,
) -> Option<Value> {
    if !queued_letter(root, role, id) {
        return None;
    }
    settle_mail(root, role, id, patch, Some("dead"))
        .ok()
        .flatten()
}

/// Merges channel default parameters with `engines.json` overrides (without mutating inputs).
pub fn merge_channel_params(
    defaults: &Map<String, Value>,
    raw_override: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut merged = defaults.clone();
    if let Some(ov) = raw_override {
        for (k, v) in ov {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

/// Callback that removes a spool entry (`(ctx, id, merged_params) -> removed`).
pub type SpoolCleanerFn =
    Arc<dyn Fn(&ChannelContext, &str, &Map<String, Value>) -> bool + Send + Sync>;

/// Callback that waits for an ack receipt on an `Unknown` outcome.
pub type WaitReceiptFn<'a> = &'a mut dyn FnMut(&str, u64) -> Option<Value>;

/// A registered channel plugin entry (channel implementation + default param map + optional spool cleaner).
pub struct RegisteredChannel {
    pub channel: Arc<dyn MailChannel>,
    pub default_params: Map<String, Value>,
    pub spool_cleaner: Option<SpoolCleanerFn>,
}

/// Resolved channel ready for dispatch, in configured priority order.
pub struct ResolvedChannel {
    pub name: String,
    pub channel: Option<Arc<dyn MailChannel>>,
    pub meta: Option<ChannelMeta>,
    pub params: Map<String, Value>,
    pub spool_cleaner: Option<SpoolCleanerFn>,
}

/// Resolves active channels in `config.channels` order, skipping `support == "no"` and
/// `enabled == false`, deduplicating, and merging channel defaults + `engines.json` overrides.
pub fn resolve_engine_mail_channels(
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
) -> Vec<ResolvedChannel> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_name in &config.channels {
        let name = raw_name.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        let raw_cfg = config.channel.get(name);
        if let Some(cfg) = raw_cfg {
            if cfg.get("support").and_then(Value::as_str) == Some("no") {
                continue;
            }
            if cfg.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
        }
        if let Some(reg) = registry.get(name) {
            let params = merge_channel_params(&reg.default_params, raw_cfg);
            out.push(ResolvedChannel {
                name: name.to_string(),
                channel: Some(Arc::clone(&reg.channel)),
                meta: Some(reg.channel.meta()),
                params,
                spool_cleaner: reg.spool_cleaner.as_ref().map(Arc::clone),
            });
        } else {
            let params = merge_channel_params(&Map::new(), raw_cfg);
            out.push(ResolvedChannel {
                name: name.to_string(),
                channel: None,
                meta: None,
                params,
                spool_cleaner: None,
            });
        }
    }
    out
}

/// Resolves `[engine.rotate].rawCommandChannels` fallback channels: ignores `support == "no"`,
/// still respects `enabled == false`, and merges params from `config.channel`.
pub fn resolve_raw_command_fallback_channels(
    raw_command_channels: &[String],
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
) -> Vec<ResolvedChannel> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_name in raw_command_channels {
        let name = raw_name.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        let raw_cfg = config.channel.get(name);
        if let Some(cfg) = raw_cfg
            && cfg.get("enabled").and_then(Value::as_bool) == Some(false)
        {
            continue;
        }
        if let Some(reg) = registry.get(name) {
            let params = merge_channel_params(&reg.default_params, raw_cfg);
            out.push(ResolvedChannel {
                name: name.to_string(),
                channel: Some(Arc::clone(&reg.channel)),
                meta: Some(reg.channel.meta()),
                params,
                spool_cleaner: reg.spool_cleaner.as_ref().map(Arc::clone),
            });
        } else {
            let params = merge_channel_params(&Map::new(), raw_cfg);
            out.push(ResolvedChannel {
                name: name.to_string(),
                channel: None,
                meta: None,
                params,
                spool_cleaner: None,
            });
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledSteps {
    pub allowed: bool,
    pub reason: Option<String>,
    pub steps: Vec<String>,
    pub needs: Vec<String>,
}

/// Assembles channel pre-steps from `meta.needs`:
/// - `slashProbe` is included only when `slash_probe_enabled == true`.
/// - `payload_kind == "raw-command"` requires `"screen"` or `"typing"` in `needs`.
pub fn assemble_channel_steps(
    meta: Option<&ChannelMeta>,
    payload_kind: &str,
    slash_probe_enabled: bool,
) -> AssembledSteps {
    let mut needs = Vec::new();
    let mut seen = HashSet::new();
    if let Some(m) = meta {
        for &raw in m.needs {
            let s = raw.trim();
            if !s.is_empty() && seen.insert(s.to_string()) {
                needs.push(s.to_string());
            }
        }
    }
    let steps: Vec<String> = needs
        .iter()
        .filter(|s| s.as_str() != "slashProbe" || slash_probe_enabled)
        .cloned()
        .collect();
    if payload_kind == "raw-command" {
        let typing_capable = needs.iter().any(|s| s == "screen" || s == "typing");
        if !typing_capable {
            return AssembledSteps {
                allowed: false,
                reason: Some("raw_command_requires_typing_channel".to_string()),
                steps,
                needs,
            };
        }
    }
    AssembledSteps {
        allowed: true,
        reason: None,
        steps,
        needs,
    }
}

/// Returns `true` iff every active channel declares `"screen"` in `needs` (or no channels exist).
pub fn engine_requires_gate_screen(
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
) -> bool {
    if config.channels.is_empty() {
        return true;
    }
    let active = resolve_engine_mail_channels(config, registry);
    if active.is_empty() {
        return true;
    }
    for entry in &active {
        let needs_screen = entry
            .meta
            .as_ref()
            .is_some_and(|m| m.needs.contains(&"screen"));
        if !needs_screen {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpoolCleanupResult {
    pub removed: usize,
    pub channels: Vec<String>,
}

/// Double-delivery guard: once ANY channel returns `queued`, remove matching letter/notification
/// IDs from every sibling channel in `config.channels` that exposes a spool cleaner.
pub fn cleanup_sibling_spools(
    ctx: &ChannelContext,
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
    letter_ids: &[String],
    notification_id: Option<&str>,
) -> SpoolCleanupResult {
    let mut ids: Vec<String> = Vec::new();
    let mut seen_ids = HashSet::new();
    for id in letter_ids {
        if !id.is_empty() && seen_ids.insert(id.clone()) {
            ids.push(id.clone());
        }
    }
    if let Some(nid) = notification_id
        && !nid.is_empty()
        && seen_ids.insert(nid.to_string())
    {
        ids.push(nid.to_string());
    }
    if ids.is_empty() {
        return SpoolCleanupResult {
            removed: 0,
            channels: Vec::new(),
        };
    }

    let mut seen_ch = HashSet::new();
    let mut cleaned = Vec::new();
    let mut removed = 0usize;
    for raw_name in &config.channels {
        let name = raw_name.trim();
        if name.is_empty() || !seen_ch.insert(name.to_string()) {
            continue;
        }
        let Some(reg) = registry.get(name) else {
            continue;
        };
        let Some(cleaner) = reg.spool_cleaner.as_ref() else {
            continue;
        };
        let params = merge_channel_params(&reg.default_params, config.channel.get(name));
        for id in &ids {
            if cleaner(ctx, id, &params) {
                removed += 1;
            }
        }
        cleaned.push(name.to_string());
    }
    SpoolCleanupResult {
        removed,
        channels: cleaned,
    }
}

/// Per-channel dispatch outcome (`C1430` Erratum 22: strictly 3 outcomes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttemptOutcome {
    Queued,
    Rejected,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelAttempt {
    pub channel: String,
    pub outcome: AttemptOutcome,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedDeliveryResult {
    pub outcome: String, // "queued" | "failed"
    pub channel: Option<String>,
    pub receipt: Option<Value>,
    pub reason: Option<String>,
    pub attempts: Vec<ChannelAttempt>,
    pub lock_count: usize,
    pub retry_wait_ms: u64,
    pub max_fail_rounds: u32,
    pub steps: Vec<String>,
    pub spool_cleanup: Option<SpoolCleanupResult>,
    #[serde(skip)]
    pub slash_probe: Option<SlashProbeResult>,
}

/// Callback that reads the terminal screen pair for `"screen"` pre-step channels.
pub type ScreenReadHookFn<'a> = &'a mut dyn FnMut(&str, &str) -> ScreenPair;
/// Callback that checks whether a terminal's circuit breaker is open.
pub type CircuitOpenHookFn<'a> = &'a mut dyn FnMut(&str) -> bool;
/// Callback that runs the `/` empty-box probe once per lock for `"slashProbe"` channels.
pub type SlashProbeHookFn<'a> =
    &'a mut dyn FnMut(&ChannelContext, &EngineMailConfig) -> SlashProbeResult;

/// Required lock hooks + optional pre-step/receipt/sleep hooks for unified delivery.
///
/// Intentionally implements NO `Default`: every caller must supply real `lock`
/// and `unlock` closures (`C1451` §一.1). If `lock` fails, the entire round
/// aborts with `lock_count = 0`; once acquired, `unlock` is guaranteed to run on
/// every exit path including panics.
pub struct UnifiedLockHooks<'a> {
    pub lock: &'a mut dyn FnMut() -> Result<(), String>,
    /// Releases the lock on every exit path (normal or panic). Returning `Err`
    /// triggers one immediate retry (`C1455` #1c, matching legacy `releaseLock` retry).
    pub unlock: &'a mut dyn FnMut() -> Result<(), String>,
    /// Screen reader for channels whose `needs` includes `"screen"`.
    pub read_screen: Option<ScreenReadHookFn<'a>>,
    /// Circuit-open predicate checked alongside `read_screen`.
    pub is_circuit_open: Option<CircuitOpenHookFn<'a>>,
    /// `/` empty-box probe executed at most once per lock when a channel declares `"slashProbe"`.
    pub slash_probe: Option<SlashProbeHookFn<'a>>,
    /// Called when a channel returns `Unknown` (no-ack): given `(channel_name, ack_timeout_ms)`,
    /// returns `Some(receipt)` if ack arrived before timeout, or `None` if timed out.
    pub wait_receipt: Option<WaitReceiptFn<'a>>,
    /// Injectable sleep for waiting remaining `ackTimeoutMs` when no `wait_receipt` hook exists.
    pub sleep_fn: Option<&'a mut dyn FnMut(u64)>,
}

fn channel_ack_timeout_ms(params: &Map<String, Value>, payload_kind: &str) -> u64 {
    let base = params
        .get("ackTimeoutMs")
        .and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .map(|f| f.round() as u64)
            })
        })
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_ACK_TIMEOUT_MS);
    if payload_kind == "raw-command" {
        base.max(10_000)
    } else {
        base
    }
}

/// Runs `plugin.probe(&ch_ctx)` on a worker thread with cooperative cancel +
/// deadline. `probe` is read-only and never writes to the terminal, so a probe
/// timeout is treated simply as an unavailable channel (`probe_timeout`) — never
/// as `thread_stuck` (`C1492` §一.2).
fn probe_with_timeout(
    plugin: &Arc<dyn MailChannel>,
    ch_ctx: &ChannelContext,
    timeout_ms: u64,
) -> ChannelProbe {
    let cap_ms = timeout_ms.max(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_millis(cap_ms);
    let (tx, rx) = mpsc::channel();
    let plugin_cloned = Arc::clone(plugin);
    let mut worker_ctx = ch_ctx.clone();
    worker_ctx.cancel = Some(Arc::clone(&cancel));
    worker_ctx.deadline = Some(deadline);
    let handle = std::thread::spawn(move || {
        let out = plugin_cloned.probe(&worker_ctx);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(Duration::from_millis(cap_ms)) {
        Ok(probe) => {
            let _ = handle.join();
            probe
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            ChannelProbe::unavailable("probe_panic")
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::SeqCst);
            match rx.recv_timeout(Duration::from_millis(CANCEL_JOIN_GRACE_MS)) {
                Ok(probe) => {
                    let _ = handle.join();
                    probe
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    ChannelProbe::unavailable("probe_timeout")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => ChannelProbe::unavailable("probe_timeout"),
            }
        }
    }
}

fn is_thread_stuck_reason(reason: Option<&str>) -> bool {
    reason.is_some_and(|r| r.contains("thread_stuck"))
}

fn is_non_retryable_uncertain_reason(reason: Option<&str>) -> bool {
    // C1502 #1: `submit_uncertain` is intentionally excluded here so dispatch
    // waits for an async receipt (and does not switch channels if none arrives).
    reason.is_some_and(|r| {
        r.starts_with("cancel_scrub_")
            || r.starts_with("paste_scrub_")
            || r.starts_with("submit_scrub_")
    })
}

fn is_lock_busy_failure(lock_count: usize, reason: &str) -> bool {
    lock_count == 0 && reason == "lock_busy"
}

struct TimedDeliverOutcome {
    outcome: AttemptOutcome,
    reason: Option<String>,
    receipt: Option<Value>,
    timed_out: bool,
    thread_stuck: bool,
}

fn map_channel_outcome(
    delivered: crate::channel::ChannelOutcome,
    timed_out: bool,
) -> TimedDeliverOutcome {
    if delivered.delivered {
        TimedDeliverOutcome {
            outcome: AttemptOutcome::Queued,
            reason: None,
            receipt: delivered.ack,
            timed_out: false,
            thread_stuck: false,
        }
    } else if delivered.uncertain {
        TimedDeliverOutcome {
            outcome: AttemptOutcome::Unknown,
            reason: Some(
                delivered
                    .reason
                    .unwrap_or_else(|| "ack_timeout".to_string()),
            ),
            receipt: None,
            timed_out,
            thread_stuck: false,
        }
    } else {
        TimedDeliverOutcome {
            outcome: AttemptOutcome::Rejected,
            reason: Some(
                delivered
                    .reason
                    .unwrap_or_else(|| if timed_out { "ack_timeout" } else { "rejected" }.to_string()),
            ),
            receipt: None,
            timed_out,
            thread_stuck: false,
        }
    }
}

/// Runs `plugin.deliver(&ch_ctx)` on a worker thread capped at `ack_timeout_ms`
/// with a cooperative cancellation flag + absolute deadline.
///
/// On timeout, sets `cancel = true` and waits up to [`CANCEL_JOIN_GRACE_MS`]
/// for the worker thread to actually exit before allowing the caller to switch
/// channels or release the lock. If the worker is still stuck after the grace
/// window, returns `thread_stuck = true` so the caller aborts the round
/// immediately without switching channels or releasing the lock.
fn deliver_with_timeout(
    plugin: &Arc<dyn MailChannel>,
    ch_ctx: &ChannelContext,
    ack_timeout_ms: u64,
) -> TimedDeliverOutcome {
    let cap_ms = ack_timeout_ms.max(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_millis(cap_ms);
    let (tx, rx) = mpsc::channel();
    let plugin_cloned = Arc::clone(plugin);
    let mut worker_ctx = ch_ctx.clone();
    worker_ctx.cancel = Some(Arc::clone(&cancel));
    worker_ctx.deadline = Some(deadline);
    let handle = std::thread::spawn(move || {
        let out = plugin_cloned.deliver(&worker_ctx);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(Duration::from_millis(cap_ms)) {
        Ok(delivered) => {
            let _ = handle.join();
            map_channel_outcome(delivered, false)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            TimedDeliverOutcome {
                outcome: AttemptOutcome::Rejected,
                reason: Some("channel_panic".to_string()),
                receipt: None,
                timed_out: false,
                thread_stuck: false,
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            cancel.store(true, Ordering::SeqCst);
            match rx.recv_timeout(Duration::from_millis(CANCEL_JOIN_GRACE_MS)) {
                Ok(delivered) => {
                    let _ = handle.join();
                    map_channel_outcome(delivered, true)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = handle.join();
                    TimedDeliverOutcome {
                        outcome: AttemptOutcome::Unknown,
                        reason: Some("ack_timeout".to_string()),
                        receipt: None,
                        timed_out: true,
                        thread_stuck: false,
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => TimedDeliverOutcome {
                    outcome: AttemptOutcome::Unknown,
                    reason: Some("channel_thread_stuck_timeout".to_string()),
                    receipt: None,
                    timed_out: true,
                    thread_stuck: true,
                },
            }
        }
    }
}

/// Unified-lock channel delivery loop (`scripts/mail/steps/dispatch.mjs::deliverWithUnifiedLock`):
/// 1. Acquire lock ONCE for the entire round; NEVER unlock between channel switches.
/// 2. Screen pre-step (`needs` contains `"screen"`): `circuit_open` aborts whole round;
///    non-ready/draft/placeholder skips this channel.
/// 3. Optional `slashProbe` step: runs at most once per lock when a channel declares `"slashProbe"`.
/// 4. `probe` failed or `deliver` returned `Rejected` -> immediately try next channel.
/// 5. `deliver` timed out or returned `Unknown` (no-ack, `C1430` Erratum 22) -> wait remaining
///    `ackTimeoutMs` for a receipt; if still none, switch to next channel (keeping lock!).
/// 6. On `queued` -> call `cleanup_sibling_spools` -> unlock -> return `queued`.
/// 7. All channels failed -> unlock -> return `failed`.
/// 8. Unlock runs on EVERY exit path including panics.
pub fn deliver_with_unified_lock(
    base_ctx: &ChannelContext,
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
    raw_command_channels: &[String],
    hooks: &mut UnifiedLockHooks<'_>,
) -> UnifiedDeliveryResult {
    let payload_kind = base_ctx.payload_kind.as_str();
    let mut channels = resolve_engine_mail_channels(config, registry);
    if payload_kind == "raw-command" {
        let typing_capable = channels
            .iter()
            .any(|c| assemble_channel_steps(c.meta.as_ref(), payload_kind, config.slash_probe).allowed);
        if !typing_capable && !raw_command_channels.is_empty() {
            let known: HashSet<String> = channels.iter().map(|c| c.name.clone()).collect();
            for fb in resolve_raw_command_fallback_channels(raw_command_channels, config, registry) {
                if !known.contains(&fb.name) {
                    channels.push(fb);
                }
            }
        }
    }

    let retry_wait_ms = if config.retry_wait_ms > 0 {
        config.retry_wait_ms
    } else {
        DEFAULT_RETRY_WAIT_MS
    };
    let max_fail_rounds = config.max_fail_rounds.max(1);

    let mut attempts: Vec<ChannelAttempt> = Vec::new();
    let mut last_reason: Option<String> = None;
    let mut last_outcome: Option<AttemptOutcome> = None;
    let mut last_steps: Vec<String> = Vec::new();
    let mut slash_probe_ran = false;
    let mut slash_probe_res: Option<SlashProbeResult> = None;

    if let Err(err) = (hooks.lock)() {
        return UnifiedDeliveryResult {
            outcome: "failed".into(),
            channel: None,
            receipt: None,
            reason: Some(sanitize_reason_code(&err)),
            attempts,
            lock_count: 0,
            retry_wait_ms,
            max_fail_rounds,
            steps: last_steps,
            spool_cleanup: None,
            slash_probe: None,
        };
    }
    let lock_count = 1usize;

    let mut hold_lock_for_stuck_thread = false;

    let loop_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut result: Option<UnifiedDeliveryResult> = None;
        let term = base_ctx.terminal.as_deref().unwrap_or("");

        for entry in &channels {
            let assembled =
                assemble_channel_steps(entry.meta.as_ref(), payload_kind, config.slash_probe);
            last_steps = assembled.steps.clone();
            if !assembled.allowed {
                let r = assembled
                    .reason
                    .unwrap_or_else(|| "step_gate_rejected".into());
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome: AttemptOutcome::Rejected,
                    phase: "gate".into(),
                    reason: Some(r.clone()),
                    receipt: None,
                });
                last_outcome = Some(AttemptOutcome::Rejected);
                last_reason = Some(r);
                continue;
            }

            if assembled.steps.iter().any(|s| s == "screen")
                && let Some(read_scr) = hooks.read_screen.as_mut()
            {
                let scr = read_scr(term, &base_ctx.engine);
                let circ = scr.error.as_deref() == Some("circuit_open")
                    || hooks
                        .is_circuit_open
                        .as_mut()
                        .is_some_and(|f| f(term));
                if circ {
                    attempts.push(ChannelAttempt {
                        channel: entry.name.clone(),
                        outcome: AttemptOutcome::Rejected,
                        phase: "screen".into(),
                        reason: Some("circuit_open".into()),
                        receipt: None,
                    });
                    last_outcome = Some(AttemptOutcome::Rejected);
                    last_reason = Some("circuit_open".into());
                    break;
                }
                let st = scr.rec.state.as_str();
                if scr.error.is_some() || !matches!(st, "ready" | "draft" | "placeholder") {
                    let r = if scr.error.is_none() && st == "busy" { "temporarily_busy" } else { "no_input_box" };
                    attempts.push(ChannelAttempt {
                        channel: entry.name.clone(),
                        outcome: AttemptOutcome::Rejected,
                        phase: "screen".into(),
                        reason: Some(r.into()),
                        receipt: None,
                    });
                    last_outcome = Some(AttemptOutcome::Rejected);
                    last_reason = Some(r.into());
                    continue;
                }
            }

            if assembled.steps.iter().any(|s| s == "slashProbe") && !slash_probe_ran {
                slash_probe_ran = true;
                if let Some(sp_fn) = hooks.slash_probe.as_mut() {
                    slash_probe_res = Some(sp_fn(base_ctx, config));
                }
            }

            let Some(plugin) = entry.channel.as_ref() else {
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome: AttemptOutcome::Rejected,
                    phase: "load".into(),
                    reason: Some("plugin_missing".into()),
                    receipt: None,
                });
                last_outcome = Some(AttemptOutcome::Rejected);
                last_reason = Some("plugin_missing".into());
                continue;
            };

            let mut ch_ctx = base_ctx.clone();
            ch_ctx.params = entry.params.clone();

            let ack_timeout_ms = channel_ack_timeout_ms(&ch_ctx.params, payload_kind);
            let probe_timeout_ms = ack_timeout_ms.min(5_000);
            let probed = probe_with_timeout(plugin, &ch_ctx, probe_timeout_ms);
            if !probed.available {
                let r = sanitize_reason_code(probed.reason.as_deref().unwrap_or("probe_failed"));
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome: AttemptOutcome::Rejected,
                    phase: "probe".into(),
                    reason: Some(r.clone()),
                    receipt: None,
                });
                last_outcome = Some(AttemptOutcome::Rejected);
                last_reason = Some(r);
                continue;
            }

            let started = Instant::now();
            let timed_deliver = deliver_with_timeout(plugin, &ch_ctx, ack_timeout_ms);
            if timed_deliver.thread_stuck {
                let r = timed_deliver
                    .reason
                    .unwrap_or_else(|| "channel_thread_stuck_timeout".to_string());
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome: AttemptOutcome::Unknown,
                    phase: "deliver".into(),
                    reason: Some(r.clone()),
                    receipt: None,
                });
                last_outcome = Some(AttemptOutcome::Unknown);
                last_reason = Some(r);
                hold_lock_for_stuck_thread = true;
                break;
            }
            let mut outcome = timed_deliver.outcome;
            let mut reason = timed_deliver.reason;
            let mut receipt = timed_deliver.receipt;
            let timed_out = timed_deliver.timed_out;

            // C1492 §二.3: when PTY scrub/submit leaves the box uncertain, do
            // NOT wait for an async receipt and do NOT switch to another channel.
            if outcome == AttemptOutcome::Unknown
                && is_non_retryable_uncertain_reason(reason.as_deref())
            {
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome,
                    phase: "deliver".into(),
                    reason: reason.clone(),
                    receipt: None,
                });
                last_outcome = Some(outcome);
                last_reason = reason;
                break;
            }

            // C1430 Erratum 22 (mirrors dispatch.mjs:833-899) + C1502 #1/#2:
            // On Unknown (no-ack or `submit_uncertain`), wait remaining
            // `ackTimeoutMs` for a receipt. If still none:
            // - For `submit_uncertain` (Enter was already sent), do NOT switch
            //   to another channel; break out and record `submit_uncertain` so
            //   retries wait `retryWaitMs`.
            // - For other Unknown outcomes (e.g. socket no-ack), move to next
            //   channel while keeping the lock.
            let is_submit_uncertain = reason.as_deref() == Some("submit_uncertain");
            if outcome == AttemptOutcome::Unknown {
                if let Some(wait_fn) = hooks.wait_receipt.as_mut() {
                    let rem = if timed_out {
                        0
                    } else {
                        ack_timeout_ms.saturating_sub(started.elapsed().as_millis() as u64)
                    };
                    if let Some(r) = wait_fn(&entry.name, rem) {
                        outcome = AttemptOutcome::Queued;
                        reason = None;
                        receipt = Some(r);
                    } else if !is_submit_uncertain {
                        reason = Some("ack_timeout".into());
                    }
                } else if !timed_out {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    if ack_timeout_ms > elapsed_ms {
                        let rem = ack_timeout_ms - elapsed_ms;
                        if let Some(sleep_fn) = hooks.sleep_fn.as_mut() {
                            sleep_fn(rem);
                        } else {
                            std::thread::sleep(Duration::from_millis(rem));
                        }
                    }
                    if !is_submit_uncertain {
                        reason = Some("ack_timeout".into());
                    }
                }
            }

            if outcome == AttemptOutcome::Queued {
                attempts.push(ChannelAttempt {
                    channel: entry.name.clone(),
                    outcome: AttemptOutcome::Queued,
                    phase: "deliver".into(),
                    reason: None,
                    receipt: receipt.clone(),
                });
                let cleanup = cleanup_sibling_spools(
                    &ch_ctx,
                    config,
                    registry,
                    &ch_ctx.mail_ids,
                    ch_ctx.notification_id.as_deref(),
                );
                result = Some(UnifiedDeliveryResult {
                    outcome: "queued".into(),
                    channel: Some(entry.name.clone()),
                    receipt,
                    reason: None,
                    attempts: std::mem::take(&mut attempts),
                    lock_count,
                    retry_wait_ms,
                    max_fail_rounds,
                    steps: std::mem::take(&mut last_steps),
                    spool_cleanup: Some(cleanup),
                    slash_probe: slash_probe_res.take(),
                });
                break;
            }

            attempts.push(ChannelAttempt {
                channel: entry.name.clone(),
                outcome,
                phase: "deliver".into(),
                reason: reason.clone(),
                receipt: None,
            });
            last_outcome = Some(outcome);
            last_reason = reason;
            if is_submit_uncertain && outcome == AttemptOutcome::Unknown {
                break;
            }
        }
        result
    }));

    // Release lock on normal exit or panic (retry once on failure, C1455 #1c),
    // EXCEPT when a worker thread refused to exit after cancellation + grace:
    // keeping the lock until TTL prevents concurrent writes from another channel
    // or courier while the stuck worker is still alive (C1469 §一.2).
    if !hold_lock_for_stuck_thread && (hooks.unlock)().is_err() {
        let _ = (hooks.unlock)();
    }

    let result = match loop_outcome {
        Ok(res) => res,
        Err(_) => {
            return UnifiedDeliveryResult {
                outcome: "failed".into(),
                channel: None,
                receipt: None,
                reason: Some("dispatch_panic".to_string()),
                attempts,
                lock_count,
                retry_wait_ms,
                max_fail_rounds,
                steps: last_steps,
                spool_cleanup: None,
                slash_probe: slash_probe_res,
            };
        }
    };

    if let Some(ok_res) = result {
        return ok_res;
    }

    let final_reason = if channels.is_empty() {
        "no_channels".to_string()
    } else if let Some(r) = last_reason {
        r
    } else if last_outcome == Some(AttemptOutcome::Unknown) {
        "unknown".to_string()
    } else {
        "rejected".to_string()
    };

    UnifiedDeliveryResult {
        outcome: "failed".into(),
        channel: None,
        receipt: None,
        reason: Some(final_reason),
        attempts,
        lock_count,
        retry_wait_ms,
        max_fail_rounds,
        steps: last_steps,
        spool_cleanup: None,
        slash_probe: slash_probe_res,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnifiedRoundsResult {
    pub outcome: String, // "queued" | "escalated" | "failed"
    pub channel: Option<String>,
    pub receipt: Option<Value>,
    pub reason: Option<String>,
    pub escalated: bool,
    pub rounds: u32,
    pub lock_count: usize,
    pub retry_wait_ms: u64,
    pub max_fail_rounds: u32,
    pub attempts: Vec<ChannelAttempt>,
    pub spool_cleanup: Option<SpoolCleanupResult>,
    #[serde(skip)]
    pub slash_probe: Option<SlashProbeResult>,
}

#[derive(Debug, Clone, Default)]
pub struct UnifiedRoundsOpts<'a> {
    pub root: Option<&'a Path>,
    pub role: &'a str,
    pub raw_command_channels: &'a [String],
    pub single_round: bool,
    pub now_ms: Option<i64>,
}

/// Multi-round (or `single_round: true` tick-mode) delivery loop with `apply_hold` + `attempts`
/// increment and automatic escalation to `state = "escalated"` at `max_fail_rounds`.
pub fn run_unified_delivery_rounds(
    base_ctx: &ChannelContext,
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
    opts: &UnifiedRoundsOpts<'_>,
    hooks: &mut UnifiedLockHooks<'_>,
) -> UnifiedRoundsResult {
    let root = opts.root;
    let role = opts.role;
    let raw_command_channels = opts.raw_command_channels;
    let single_round = opts.single_round;
    let now_ms = opts.now_ms;
    let retry_wait_ms = if config.retry_wait_ms > 0 {
        config.retry_wait_ms
    } else {
        DEFAULT_RETRY_WAIT_MS
    };
    let max_fail_rounds = config.max_fail_rounds.max(1);
    let now = now_ms.unwrap_or_else(now_epoch_ms);

    if single_round {
        let res = deliver_with_unified_lock(base_ctx, config, registry, raw_command_channels, hooks);
        if res.outcome == "queued" {
            return UnifiedRoundsResult {
                outcome: "queued".into(),
                channel: res.channel,
                receipt: res.receipt,
                reason: None,
                escalated: false,
                rounds: 1,
                lock_count: res.lock_count,
                retry_wait_ms,
                max_fail_rounds,
                attempts: res.attempts,
                spool_cleanup: res.spool_cleanup,
                slash_probe: res.slash_probe,
            };
        }
        let reason = res
            .reason
            .clone()
            .unwrap_or_else(|| "delivery_failed".into());
        let failed_channel = res
            .attempts
            .last()
            .map(|a| a.channel.as_str())
            .unwrap_or("");
        let mut escalated_count = 0usize;
        let lock_busy = is_lock_busy_failure(res.lock_count, &reason) || reason == "temporarily_busy";
        if let Some(root_path) = root
            && !role.is_empty()
        {
            for id in &base_ctx.mail_ids {
                let Some(cur) = read_mail(root_path, role, id) else {
                    continue;
                };
                let st = cur.get("state").and_then(Value::as_str).unwrap_or("");
                if matches!(st, "delivered" | "dead" | "escalated") {
                    continue;
                }
                if lock_busy {
                    // C1498 #2 / I-522: lock contention or temporary busy UI is NOT a
                    // delivery failure; hold without incrementing `attempts` or escalating.
                    let _ = apply_hold(root_path, role, id, &reason, Some(now), Map::new());
                    continue;
                }
                let prior = cur.get("attempts").and_then(Value::as_u64).unwrap_or(0) as u32;
                if prior + 1 < max_fail_rounds {
                    let mut patch = Map::new();
                    patch.insert("attempts".into(), Value::from(prior + 1));
                    if reason == "submit_uncertain" {
                        patch.insert("lastNotifyAttemptAt".into(), Value::from(now));
                    }
                    if !failed_channel.is_empty() {
                        let trail =
                            trail_for(root_path, role, &cur, failed_channel, false, &reason);
                        patch.insert(
                            "fallbackTrail".into(),
                            serde_json::to_value(&trail).unwrap_or(Value::Array(vec![])),
                        );
                    }
                    let _ = apply_hold(root_path, role, id, &reason, Some(now), patch);
                } else {
                    let mut patch = Map::new();
                    patch.insert("state".into(), Value::String("escalated".into()));
                    patch.insert("holdReason".into(), Value::String(reason.clone()));
                    patch.insert("escalatedAt".into(), Value::from(now));
                    if let Some(merged) = transition_queued(root_path, role, id, patch, None)
                        && merged.get("state").and_then(Value::as_str) == Some("escalated")
                    {
                        let from = cur.get("from").and_then(Value::as_str).unwrap_or("");
                        let _ = append_mail_log(
                            root_path,
                            role,
                            "escalated",
                            LogFields {
                                from,
                                to: role,
                                id,
                                reason: &reason,
                                now: Some(now),
                                extra: "",
                            },
                            None,
                        );
                        escalated_count += 1;
                    }
                }
            }
        }
        return UnifiedRoundsResult {
            outcome: if escalated_count > 0 {
                "escalated".into()
            } else {
                "failed".into()
            },
            channel: None,
            receipt: None,
            reason: Some(reason),
            escalated: escalated_count > 0,
            rounds: 1,
            lock_count: res.lock_count,
            retry_wait_ms,
            max_fail_rounds,
            attempts: res.attempts,
            spool_cleanup: None,
            slash_probe: res.slash_probe,
        };
    }

    let mut total_locks = 0usize;
    let mut last_res: Option<UnifiedDeliveryResult> = None;
    let mut escalated_count = 0usize;

    for round in 1..=max_fail_rounds {
        let res = deliver_with_unified_lock(base_ctx, config, registry, raw_command_channels, hooks);
        total_locks += res.lock_count;
        if res.outcome == "queued" {
            return UnifiedRoundsResult {
                outcome: "queued".into(),
                channel: res.channel,
                receipt: res.receipt,
                reason: None,
                escalated: false,
                rounds: round,
                lock_count: total_locks,
                retry_wait_ms,
                max_fail_rounds,
                attempts: res.attempts,
                spool_cleanup: res.spool_cleanup,
                slash_probe: res.slash_probe,
            };
        }
        let reason = res
            .reason
            .clone()
            .unwrap_or_else(|| "delivery_failed".into());
        let lock_busy = is_lock_busy_failure(res.lock_count, &reason) || reason == "temporarily_busy";
        if let Some(root_path) = root
            && !role.is_empty()
        {
            for id in &base_ctx.mail_ids {
                let Some(cur) = read_mail(root_path, role, id) else {
                    continue;
                };
                let st = cur.get("state").and_then(Value::as_str).unwrap_or("");
                if matches!(st, "delivered" | "dead" | "escalated") {
                    continue;
                }
                if lock_busy {
                    let _ = apply_hold(root_path, role, id, &reason, Some(now), Map::new());
                    continue;
                }
                if round < max_fail_rounds {
                    let prior = cur.get("attempts").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let mut patch = Map::new();
                    patch.insert("attempts".into(), Value::from(prior + 1));
                    if reason == "submit_uncertain" {
                        patch.insert("lastNotifyAttemptAt".into(), Value::from(now));
                    }
                    let _ = apply_hold(root_path, role, id, &reason, Some(now), patch);
                } else {
                    let mut patch = Map::new();
                    patch.insert("state".into(), Value::String("escalated".into()));
                    patch.insert("holdReason".into(), Value::String(reason.clone()));
                    patch.insert("escalatedAt".into(), Value::from(now));
                    if let Some(merged) = transition_queued(root_path, role, id, patch, None)
                        && merged.get("state").and_then(Value::as_str) == Some("escalated")
                    {
                        let from = cur.get("from").and_then(Value::as_str).unwrap_or("");
                        let _ = append_mail_log(
                            root_path,
                            role,
                            "escalated",
                            LogFields {
                                from,
                                to: role,
                                id,
                                reason: &reason,
                                now: Some(now),
                                extra: "",
                            },
                            None,
                        );
                        escalated_count += 1;
                    }
                }
            }
        }
        let stop_immediately = is_thread_stuck_reason(Some(&reason))
            || is_non_retryable_uncertain_reason(Some(&reason));
        if stop_immediately {
            return UnifiedRoundsResult {
                outcome: if escalated_count > 0 {
                    "escalated".into()
                } else {
                    "failed".into()
                },
                channel: None,
                receipt: None,
                reason: Some(reason),
                escalated: escalated_count > 0,
                rounds: round,
                lock_count: total_locks,
                retry_wait_ms,
                max_fail_rounds,
                attempts: res.attempts,
                spool_cleanup: None,
                slash_probe: res.slash_probe,
            };
        }
        last_res = Some(res);
        if round < max_fail_rounds {
            if let Some(sleep_fn) = hooks.sleep_fn.as_mut() {
                sleep_fn(retry_wait_ms);
            } else {
                std::thread::sleep(Duration::from_millis(retry_wait_ms));
            }
        }
    }

    let last = last_res.unwrap();
    UnifiedRoundsResult {
        outcome: if escalated_count > 0 {
            "escalated".into()
        } else {
            "failed".into()
        },
        channel: None,
        receipt: None,
        reason: last.reason,
        escalated: escalated_count > 0,
        rounds: max_fail_rounds,
        lock_count: total_locks,
        retry_wait_ms,
        max_fail_rounds,
        attempts: last.attempts,
        spool_cleanup: None,
        slash_probe: last.slash_probe,
    }
}

/// Compat entry mirroring `dispatchPayloadViaChannels`: maps final failure to `rejected` | `unknown`.
pub fn dispatch_payload_via_channels(
    base_ctx: &ChannelContext,
    config: &EngineMailConfig,
    registry: &BTreeMap<String, RegisteredChannel>,
    raw_command_channels: &[String],
    hooks: &mut UnifiedLockHooks<'_>,
) -> UnifiedDeliveryResult {
    let mut res = deliver_with_unified_lock(base_ctx, config, registry, raw_command_channels, hooks);
    if res.outcome != "queued" {
        let last_unknown = res
            .attempts
            .last()
            .is_some_and(|a| a.outcome == AttemptOutcome::Unknown);
        res.outcome = if last_unknown {
            "unknown".into()
        } else {
            "rejected".into()
        };
    }
    res
}

/// External lifecycle label written by `scripts/rotate.mjs` (`LIFECYCLE_LABEL`).
pub const LIFECYCLE_LABEL: &str = "codinghub.lifecycle";
const ROTATE_LOCK_FILENAME: &str = ".rotate.lock";
const DEFAULT_SWITCH_DEADLOCK_MIN: i64 = 5;

fn read_switch_deadlock_min() -> i64 {
    let settings_path = std::env::var("CODINGHUB_ROTATE_SETTINGS_FILE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.trim().is_empty())
                .map(|h| {
                    PathBuf::from(h)
                        .join(".config")
                        .join("codinghub")
                        .join("rotate-settings.json")
                })
        });
    let Some(path) = settings_path else {
        return DEFAULT_SWITCH_DEADLOCK_MIN;
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return DEFAULT_SWITCH_DEADLOCK_MIN;
    };
    let Ok(j) = serde_json::from_str::<Value>(&raw) else {
        return DEFAULT_SWITCH_DEADLOCK_MIN;
    };
    let Some(val) = j.get("switchDeadlockMin") else {
        return DEFAULT_SWITCH_DEADLOCK_MIN;
    };
    let n = val
        .as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
    match n {
        Some(v) if v.is_finite() => (v as i64).clamp(1, 120),
        _ => DEFAULT_SWITCH_DEADLOCK_MIN,
    }
}

fn read_rotate_lock(root: &Path, role: &str) -> Option<Value> {
    if role.trim().is_empty() {
        return None;
    }
    let file = root
        .join("work")
        .join("handoffs")
        .join(role)
        .join(ROTATE_LOCK_FILENAME);
    let raw = std::fs::read_to_string(file).ok()?;
    let j: Value = serde_json::from_str(&raw).ok()?;
    let obj = j.as_object()?;
    let pid = obj.get("pid").and_then(Value::as_i64)?;
    if pid <= 0 {
        return None;
    }
    let _phase = obj.get("phase").and_then(Value::as_str)?;
    Some(j)
}

fn rotate_pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Safe rotating-state lookup (verbatim port of `scripts/rotate.mjs::isRoleRotating`,
/// lines 1084–1100):
/// - `codinghub.lifecycle == "rotating_blocked"` → `Some("rotating_blocked")`;
/// - missing or any other label → `None` (legacy `.rotate.lock` alone does NOT count);
/// - `codinghub.lifecycle == "rotating"` + `work/handoffs/<role>/.rotate.lock`:
///   - `blocked == true` → `Some("rotating_blocked")`;
///   - `phase` in `{"switching", "awaiting_new"}` and `now - started >= switchDeadlockMin * 60_000`
///     and `!pid_alive(pid)` → `Some("rotating_blocked")`;
///   - otherwise → `Some("rotating")`.
pub fn rotating_state_safe(root: &Path, role: &str, labels: &Map<String, Value>) -> Option<String> {
    let life = labels
        .get(LIFECYCLE_LABEL)
        .and_then(Value::as_str)
        .map(str::trim);
    if life == Some("rotating_blocked") {
        return Some("rotating_blocked".to_string());
    }
    if life != Some("rotating") {
        return None;
    }
    if let Some(lock) = read_rotate_lock(root, role) {
        if lock.get("blocked").and_then(Value::as_bool) == Some(true) {
            return Some("rotating_blocked".to_string());
        }
        let phase = lock.get("phase").and_then(Value::as_str).unwrap_or("");
        if phase == "switching" || phase == "awaiting_new" {
            let deadlock_ms = read_switch_deadlock_min() * 60_000;
            let now = std::env::var("ROTATE_NOW_MS")
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or_else(now_epoch_ms);
            let pid = lock.get("pid").and_then(Value::as_i64).unwrap_or(0);
            let started = lock
                .get("phaseStartedAt")
                .and_then(Value::as_i64)
                .or_else(|| lock.get("startedAt").and_then(Value::as_i64))
                .unwrap_or(0);
            if now - started >= deadlock_ms && !rotate_pid_alive(pid) {
                return Some("rotating_blocked".to_string());
            }
        }
    }
    Some("rotating".to_string())
}

fn defaults_from_specs(specs: Vec<(&'static str, ChannelParamSpec)>) -> Map<String, Value> {
    let mut map = Map::new();
    for (k, spec) in specs {
        map.insert(k.to_string(), spec.default);
    }
    map
}

fn simple_defaults(ack_timeout_ms: u64) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert("enabled".to_string(), Value::Bool(true));
    map.insert("ackTimeoutMs".to_string(), Value::from(ack_timeout_ms));
    map
}

/// Builds the default registry containing all built-in `m1c` + `m1d` channels,
/// wired with explicit [`crate::channels::pty::MailRuntimeHooks`], channel
/// default parameters (so e.g. `pty` uses 15s `ackTimeoutMs` instead of 5s),
/// and real sibling spool cleaners (`claude-stop-hook` →
/// [`crate::channels::claude_stop_hook::remove_spool_entry`]).
pub fn default_channel_registry(
    runtime: crate::channels::pty::MailRuntimeHooks,
) -> BTreeMap<String, RegisteredChannel> {
    let mut reg = BTreeMap::new();
    let mut add = |ch: Arc<dyn MailChannel>,
                   default_params: Map<String, Value>,
                   spool_cleaner: Option<SpoolCleanerFn>| {
        let name = ch.meta().name.to_string();
        reg.insert(
            name,
            RegisteredChannel {
                channel: ch,
                default_params,
                spool_cleaner,
            },
        );
    };
    add(
        Arc::new(crate::channels::claude_socket::ClaudeSocketChannel),
        simple_defaults(1_000),
        None,
    );
    add(
        Arc::new(crate::channels::claude_stop_hook::ClaudeStopHookChannel),
        simple_defaults(1_000),
        Some(Arc::new(|ctx, id, params| {
            crate::channels::claude_stop_hook::remove_spool_entry(ctx, id, params).removed
        })),
    );
    add(
        Arc::new(crate::channels::codex_app_server::CodexAppServerChannel),
        simple_defaults(1_000),
        None,
    );
    add(
        Arc::new(crate::channels::opencode_http::OpencodeHttpChannel),
        simple_defaults(8_000),
        None,
    );
    add(
        Arc::new(crate::channels::editor::EditorChannel::new()),
        defaults_from_specs(crate::channels::editor::param_specs()),
        None,
    );
    add(
        Arc::new(crate::channels::ext_inbox::ExtInboxChannel::new()),
        defaults_from_specs(crate::channels::ext_inbox::param_specs()),
        None,
    );
    add(
        Arc::new(crate::channels::opencode_plugin::OpencodePluginChannel::new()),
        defaults_from_specs(crate::channels::opencode_plugin::param_specs()),
        None,
    );
    add(
        Arc::new(crate::channels::watch::WatchChannel::new()),
        defaults_from_specs(crate::channels::watch::param_specs()),
        None,
    );
    add(
        Arc::new(crate::channels::pty::PtyChannel::new(runtime)),
        defaults_from_specs(crate::channels::pty::param_specs()),
        None,
    );
    reg
}
