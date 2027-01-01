//! `m1d`: 1:1 port of `scripts/mail/channels/pty.mjs`.
//!
//! JS exports mirrored:
//! - `meta` → [`PtyChannel::meta`] + [`param_specs`]
//! - `probe` / `deliver` / `inject` → `MailChannel` methods (JS has no `idle`)
//! - `createPaneLockSession` → [`PaneLockSession`]
//!
//! `deliver` (C956): locate the input box; if a human draft is present,
//! stash it to disk **first** (stash failure aborts with zero clear keys),
//! clear the box, paste the notification, submit, then restore the draft.
//! Restore failure after a successful submit surfaces as `uncertain` (never
//! swallowed, never `failed` — a second channel must not re-deliver).
//!
//! Terminal primitives live in `m1b` (`hc`, `input`, `input_row`,
//! `pty_lock`, `steps::{screen,stash,lock,slash_probe}`) and are rewired
//! onto directly (`C1434` §一): the default backends
//! [`M1bPtyTerminal`] / [`M1bPaneLockBackend`] are thin adapters over
//! `crate::input::lib` actions, `crate::steps::screen`,
//! `crate::steps::stash`, `crate::steps::lock`, `crate::hc` and
//! `crate::pty_lock::{paste_text_no_enter_sync}` (via
//! `RealScreenTransport`), with every `m1a`/`m1e` callback supplied
//! explicitly through [`MailRuntimeHooks`]. The
//! [`PtyTerminal`] / [`PaneLockBackend`] traits remain as test-injection seams only.

use crate::channel::{
    ChannelContext, ChannelMeta, ChannelOutcome, ChannelParamSpec, ChannelProbe, MailChannel,
    ParamType,
};
use crate::channels::watch::{now_ms_default, param_u64, project_root_of, sleep_ms};
use crate::input::lib::{self as input_lib, InputSpec, PasteAnchor};
use crate::pty_lock::HcRunner;
use crate::steps::lock as lock_step;
use crate::steps::screen::{self as screen_step, CircuitOpenFn, ScreenTransport};
use crate::steps::stash::{
    MailLogSink, RealStashDeps, RosterTermEngineFn, RotatingStateFn, SawTypedInputFn,
    StashLogFields, StashRecord,
};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

pub const JS_SOURCE: &str = "scripts/mail/channels/pty.mjs";

// Mail constants live in `m1b` (`steps::lock` / `pty_lock`); re-exported here.
pub use crate::pty_lock::{
    PTY_LOCK_AT_LABEL, PTY_LOCK_DEFAULT_TTL_MS, PTY_LOCK_LABEL, PTY_LOCK_MSG_LABEL,
    PTY_LOCK_TTL_LABEL,
};
pub use crate::steps::lock::{
    DELIVER_LOCK_FILENAME, DELIVER_LOCK_TTL_MS, LOCK_RENEW_MS, MAIL_PHASE_LABEL, MAIL_UNTIL_LABEL,
};
pub const PREVIEW_MS: i64 = 10_000;
pub const STABLE_QUIET_MS: u64 = 800;
pub const STABILITY_MAX_WAIT_MS: i64 = 60_000;
pub const BACKDOOR_STASH_MAX: usize = 2;

/// JS `meta.params` (pty only). JS `normalizeParams` is lenient (unknown keys
/// ignored, invalid values fall back to defaults at use sites); the Rust
/// `validate_params` still reports type/bound violations for known keys.
pub fn param_specs() -> Vec<(&'static str, ChannelParamSpec)> {
    let num = |min: f64, max: f64, default: f64| ChannelParamSpec {
        param_type: ParamType::Number,
        min: Some(min),
        max: Some(max),
        allowed_values: Vec::new(),
        default: json!(default),
    };
    vec![
        (
            "enabled",
            ChannelParamSpec {
                param_type: ParamType::Boolean,
                min: None,
                max: None,
                allowed_values: Vec::new(),
                default: json!(true),
            },
        ),
        ("ackTimeoutMs", num(200.0, 30000.0, 15000.0)),
        ("visibleTimeoutMs", num(500.0, 60000.0, 10000.0)),
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub struct PtyParams {
    pub enabled: bool,
    pub ack_timeout_ms: u64,
    pub visible_timeout_ms: u64,
}

impl PtyParams {
    /// JS `normalizeParams`: defaults filled; only known keys with the right
    /// shape override (validation strictness lives in `validate_params`).
    pub fn from_params(params: &Map<String, Value>) -> Self {
        Self {
            enabled: params
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            ack_timeout_ms: param_u64(params, "ackTimeoutMs", 15000),
            visible_timeout_ms: param_u64(params, "visibleTimeoutMs", 10000),
        }
    }

    pub fn validate(params: &Map<String, Value>) -> Result<(), String> {
        let mut errors: Vec<String> = Vec::new();
        for (key, value) in params.iter() {
            match key.as_str() {
                "enabled" => {
                    if !value.is_boolean() {
                        errors.push("enabled: expected boolean".to_string());
                    }
                }
                "ackTimeoutMs" => check_num(value, "ackTimeoutMs", 200.0, 30000.0, &mut errors),
                "visibleTimeoutMs" => {
                    check_num(value, "visibleTimeoutMs", 500.0, 60000.0, &mut errors)
                }
                _ => {} // JS normalizeParams ignores unknown keys
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

fn check_num(v: &Value, key: &str, min: f64, max: f64, errors: &mut Vec<String>) {
    match v.as_f64() {
        Some(f) if v.is_number() && f.is_finite() => {
            if f < min {
                errors.push(format!("{key}: below minimum {min}"));
            } else if f > max {
                errors.push(format!("{key}: above maximum {max}"));
            }
        }
        _ => errors.push(format!("{key}: expected number")),
    }
}

/// JS `sanitizeReasonCode`.
pub fn sanitize_reason_code(raw: &str) -> String {
    let mut out = String::new();
    let mut last_us = false;
    for ch in raw.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    let t = out.trim_matches('_');
    let s: String = t.chars().take(40).collect();
    if s.is_empty() { "error".to_string() } else { s }
}

// Text-normalisation / residue / fold oracles are owned by `m1b`
// (`steps::screen`, `input::lib`, `input_row`); re-exported here for
// call-site compatibility instead of duplicated implementations.
pub use crate::input::lib::{comparable, extract_submit_anchor, is_courier_notify_residue};
pub use crate::input_row::matches_fold_markers;
pub use crate::steps::screen::{normalize_text, stable_text};

fn payload_kind(ctx: &ChannelContext) -> &'static str {
    ctx.payload_kind.as_str()
}

pub fn role_of(ctx: &ChannelContext) -> String {
    for cand in [&ctx.role, &ctx.seat, &ctx.terminal] {
        if let Some(s) = cand.as_deref()
            && !s.trim().is_empty()
        {
            return s.trim().to_string();
        }
    }
    if let Some(s) = ctx.params.get("seatKey").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        return s.trim().to_string();
    }
    String::new()
}

/// Seat key for the single-send path (`C1434` §二.6): strictly
/// `params.seatKey` → `ctx.seat` → `ctx.role` → `ctx.terminal`, via the
/// shared `watch::seat_key_of`. All-empty ⇒ `Err("missing_seat_key")`,
/// never a shared `"default"` directory.
pub fn seat_key_of(ctx: &ChannelContext) -> Result<String, String> {
    crate::channels::watch::seat_key_of(ctx, &ctx.params)
}

pub fn term_of(ctx: &ChannelContext) -> String {
    ctx.terminal.clone().unwrap_or_default()
}

/// foldChars/foldMarkers from params → extra → defaults (JS reads the engine
/// mail spec; the dispatcher merges both into ctx — see integration notes).
pub fn fold_params(ctx: &ChannelContext) -> (u64, Vec<String>) {
    let get = |key: &str| ctx.params.get(key).or_else(|| ctx.extra.get(key));
    let chars = get("foldChars")
        .and_then(Value::as_u64)
        .or_else(|| get("foldChars").and_then(Value::as_f64).map(|f| f as u64))
        .unwrap_or(1023);
    let markers = match get("foldMarkers") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    (chars, markers)
}

// ---------------------------------------------------------------------------
// Input spec strictly from `engines.json` via `m1b` (`C1434` §一.5)
// ---------------------------------------------------------------------------

/// Loads `[engine.input]` through `m1b` `get_input_spec` (backed by
/// `scripts/engines.json`). A missing/unreadable spec is an error —
/// never a silent fall-back to a second hardcoded default.
pub fn spec_of(engine: &str) -> Result<InputSpec, String> {
    if engine.is_empty() || !input_lib::engine_has_input(engine) {
        return Err(format!("missing_input_spec:{engine}"));
    }
    Ok(input_lib::get_input_spec(engine))
}

// ---------------------------------------------------------------------------
// PtyTerminal injection trait + default hc backend
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ScreenRec {
    pub state: String,
    pub draft_text: String,
    pub typed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocateRec {
    pub ok: bool,
    pub state: String,
    pub text: String,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClearRec {
    pub ok: bool,
    pub reason: Option<String>,
    pub placeholder_dropped: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PasteRec {
    pub ok: bool,
    /// "precheck" (paste primitive never called) | "pasted"
    pub phase: Option<String>,
    pub reason: Option<String>,
    pub verified_via: Option<String>,
    /// Pre-paste anchor from `m1b` `action_paste`, passed straight into
    /// `action_submit` by the default backend (and by deliver paths).
    pub anchor: Option<PasteAnchor>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubmitRec {
    pub ok: bool,
    pub queued: bool,
    pub uncertain: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StashEntry {
    pub stash_id: String,
    pub text: String,
    pub typed: bool,
    pub mode: String,
    pub confirmed_draft: bool,
}

/// Gate phase setter (`ctx.gate.setPhase(term, phase, {until})`, owned by
/// `m1e`): invoked for `"preview"` / `"locked"` / `"manual_clear"` / `""`.
pub type GateSetPhaseFn = Arc<dyn Fn(&str, &str, i64) + Send + Sync>;

/// Required `m1a`/`m1e` callbacks for the default `m1b`-backed
/// terminals (`C1434` §一.3). Every field is mandatory and injected
/// explicitly at construction — there are NO silent `"default allow"` /
/// `"default none"` stubs: the circuit predicate, rotate state, typed-
/// input evidence, roster lookup, mail-log sink and gate phase setter
/// must all be wired by the dispatcher (or by a test fake) before a
/// default backend exists.
#[derive(Clone)]
pub struct MailRuntimeHooks {
    /// Per-terminal circuit-breaker predicate (`m1e` identity).
    pub circuit_open: CircuitOpenFn,
    /// Rotate-freeze state lookup (`rotatingStateSafe`).
    pub rotating_state: RotatingStateFn,
    /// Gate typed-input evidence predicate.
    pub saw_typed_input: SawTypedInputFn,
    /// Roster `(hcTerm, engine)` lookup.
    pub roster_term_engine: RosterTermEngineFn,
    /// Mail-log sink (`appendMailLog` seam).
    pub log_sink: MailLogSink,
    /// Required gate phase setter (no in-memory mirror fallback).
    pub gate_set_phase: GateSetPhaseFn,
}

impl MailRuntimeHooks {
    /// Wires every required callback explicitly (no defaults).
    pub fn new(
        circuit_open: CircuitOpenFn,
        rotating_state: RotatingStateFn,
        saw_typed_input: SawTypedInputFn,
        roster_term_engine: RosterTermEngineFn,
        log_sink: MailLogSink,
        gate_set_phase: GateSetPhaseFn,
    ) -> Self {
        Self {
            circuit_open,
            rotating_state,
            saw_typed_input,
            roster_term_engine,
            log_sink,
            gate_set_phase,
        }
    }

    /// Builds the real `m1b` screen transport with this circuit predicate.
    pub fn screen_transport(&self) -> Arc<dyn ScreenTransport> {
        Arc::new(screen_step::RealScreenTransport::new(
            self.circuit_open.clone(),
        ))
    }

    /// Builds `m1b` real stash deps over the given screen transport.
    pub fn stash_deps(&self, screen: Arc<dyn ScreenTransport>) -> RealStashDeps {
        RealStashDeps::new(
            screen,
            self.log_sink.clone(),
            self.roster_term_engine.clone(),
            self.saw_typed_input.clone(),
            self.rotating_state.clone(),
        )
    }
}

/// Terminal primitives owned by `m1b`; injected here as a test seam.
/// The default implementation is [`M1bPtyTerminal`].
pub trait PtyTerminal: Send + Sync {
    fn read_screen_pair(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
    ) -> Result<ScreenRec, String>;
    fn locate(&self, ctx: &ChannelContext, term: &str, engine: &str) -> LocateRec;
    fn clear_input(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
        allow_internal_blank: bool,
    ) -> ClearRec;
    fn paste_mail(&self, ctx: &ChannelContext, term: &str, engine: &str, text: &str) -> PasteRec;
    fn submit(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
        expect_text: &str,
        anchor: Option<PasteAnchor>,
    ) -> SubmitRec;
    fn paste_no_enter(&self, ctx: &ChannelContext, term: &str, text: &str) -> Result<(), String>;
    fn send_keys(&self, ctx: &ChannelContext, term: &str, keys: &[&str]) -> bool;
    fn read_screen_text(&self, ctx: &ChannelContext, term: &str) -> Option<String>;
    #[allow(clippy::too_many_arguments)]
    fn stash_draft(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        text: &str,
        mail_id: &str,
        engine: &str,
        confirmed: bool,
    ) -> Option<String>;
    fn restore_drafts(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) -> Result<(), String>;
    /// Batch-path restore passing the real `lock_start_ms` / `evidence_start_ms`
    /// window (`pty.mjs:624`) so engines needing proxy typing evidence do not
    /// lose human drafts to a 1ms window.
    #[allow(clippy::too_many_arguments)]
    fn restore_drafts_with_window(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
        lock_start_ms: i64,
        evidence_start_ms: Option<i64>,
    ) -> Result<(), String> {
        let _ = (lock_start_ms, evidence_start_ms);
        self.restore_drafts(ctx, role, term, engine, stashes)
    }
    fn emergency_restore(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    );
    fn update_stash_meta(&self, ctx: &ChannelContext, role: &str, stash_id: &str, patch: &Value);
    fn is_circuit_open(&self, ctx: &ChannelContext, term: &str) -> bool;
}

// PTY-lock label parsing is owned by `m1b` `pty_lock`; re-exported here
// instead of duplicated (the pane-lock session below consumes it).
pub use crate::pty_lock::{PtyLockInfo, parse_pty_lock_from_labels, sanitize_lock_value};

/// `m1b` screen transport bound to one call: real `hc` + framed paste via
/// `RealScreenTransport` (which delegates to
/// `pty_lock::paste_text_no_enter_sync`), or the injected
/// `ctx.hc_runner` when a test/host fake is present. The circuit check
/// always comes from the required [`MailRuntimeHooks`] predicate.
/// Dedicated deadline for post-cancellation input-box scrubbing and emergency
/// draft restore (`C1498` #3): bounded to 1 s so a slow `hc` never outlives the
/// dispatcher's 1.5 s cancel-join grace window and turns into a detached thread.
const CANCEL_SCRUB_TIMEOUT_MS: u64 = 1_000;

struct CtxScreenTransport {
    hooks: MailRuntimeHooks,
    runner: Option<Arc<dyn HcRunner>>,
    real: screen_step::RealScreenTransport,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    deadline: Option<std::time::Instant>,
}

impl CtxScreenTransport {
    fn new(hooks: &MailRuntimeHooks, ctx: &ChannelContext) -> Self {
        Self {
            hooks: hooks.clone(),
            runner: ctx.hc_runner.as_ref().map(|h| h.0.clone()),
            real: screen_step::RealScreenTransport::new(hooks.circuit_open.clone()),
            cancel: ctx.cancel.clone(),
            deadline: ctx.deadline,
        }
    }

    fn remaining_budget_ms(&self) -> Option<u64> {
        self.deadline.map(|dl| {
            dl.saturating_duration_since(std::time::Instant::now())
                .as_millis() as u64
        })
    }
}

impl ScreenTransport for CtxScreenTransport {
    fn is_cancelled(&self) -> bool {
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            return true;
        }
        if let Some(dl) = self.deadline
            && std::time::Instant::now() >= dl
        {
            return true;
        }
        false
    }
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> crate::hc::HcResult {
        let effective_timeout = if let Some(rem) = self.remaining_budget_ms() {
            if rem == 0 {
                return crate::hc::HcResult {
                    status: 1,
                    out: String::new(),
                    err: "cancelled".to_string(),
                    error: Some("cancelled".to_string()),
                };
            }
            timeout_ms.min(rem.max(1))
        } else {
            timeout_ms
        };
        match &self.runner {
            Some(runner) => runner.hc(args, effective_timeout),
            None => self.real.run_hc(args, effective_timeout),
        }
    }

    fn is_circuit_open(&self, term: &str) -> bool {
        (self.hooks.circuit_open)(term)
    }

    fn sleep_ms(&self, ms: u64) {
        let capped = match self.remaining_budget_ms() {
            Some(0) => return,
            Some(rem) => ms.min(rem),
            None => ms,
        };
        self.real.sleep_ms(capped);
    }

    fn now_ms(&self) -> i64 {
        self.real.now_ms()
    }

    fn paste_no_enter(&self, term: &str, text: &str) -> crate::pty_lock::PasteOutcome {
        if let Some(runner) = &self.runner {
            // Injected-fake path: route the paste through the fake `hc`
            // runner so test doubles observe (and simulate) the paste.
            let res = runner.hc(
                &[
                    "paste-no-enter".to_string(),
                    term.to_string(),
                    text.to_string(),
                ],
                15_000,
            );
            if res.is_ok() {
                return crate::pty_lock::PasteOutcome {
                    ok: true,
                    skipped: false,
                    reason: None,
                    error: None,
                    bytes: text.len(),
                    cols: 120,
                    rows: 36,
                };
            }
            let error = if !res.err.is_empty() {
                res.err.clone()
            } else {
                res.error
                    .clone()
                    .unwrap_or_else(|| "paste_failed".to_string())
            };
            return crate::pty_lock::PasteOutcome {
                ok: false,
                skipped: false,
                reason: None,
                error: Some(error),
                bytes: 0,
                cols: 0,
                rows: 0,
            };
        }
        self.real.paste_no_enter(term, text)
    }
}

/// Default `PtyTerminal`: a thin adapter delegating directly to `m1b`
/// (`input::lib` actions, `steps::screen` reads/clear, `steps::stash`
/// stash/restore, `hc` respecting `ctx.hc_runner`). Constructed only
/// with explicit [`MailRuntimeHooks`] — no silent defaults.
pub struct M1bPtyTerminal {
    hooks: MailRuntimeHooks,
}

impl M1bPtyTerminal {
    pub fn new(hooks: MailRuntimeHooks) -> Self {
        Self { hooks }
    }

    fn transport(&self, ctx: &ChannelContext) -> CtxScreenTransport {
        CtxScreenTransport::new(&self.hooks, ctx)
    }

    fn root_of(&self, ctx: &ChannelContext) -> Option<PathBuf> {
        project_root_of(ctx, &ctx.params)
    }

    fn stash_deps(&self, ctx: &ChannelContext) -> Arc<RealStashDeps> {
        let screen: Arc<dyn ScreenTransport> = Arc::new(self.transport(ctx));
        Arc::new(self.hooks.stash_deps(screen))
    }

    /// Diagnostic mail-log entry on paste/submit verify failure
    /// (mirrors JS `appendVerifyLog`, C1434 section II.5), via the
    /// required `log_sink` hook.
    fn log_verify_failure(&self, ctx: &ChannelContext, action: &str, reason: &str, detail: &str) {
        let root = self.root_of(ctx).unwrap_or_default();
        // Single mailbox name (C1441 §一.6): verification/audit logs use the
        // exact fail-closed seat key that single `deliver` uses for stash /
        // restore — never the divergent `role_of` priority order.
        let role = seat_key_of(ctx).unwrap_or_else(|_| role_of(ctx));
        (self.hooks.log_sink)(
            &root,
            &role,
            &format!("{action}_verify_failed"),
            &StashLogFields {
                from: String::new(),
                to: role.clone(),
                id: crate::channels::watch::letter_id_of(ctx).unwrap_or_default(),
                reason: format!("{reason}:{detail}"),
            },
        );
    }

    fn stash_records(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) -> Option<Vec<StashRecord>> {
        let root = self.root_of(ctx)?;
        let mut records = Vec::with_capacity(stashes.len());
        for entry in stashes {
            let record = crate::steps::stash::read_stash(&root, role, &entry.stash_id)
                .unwrap_or_else(|| StashRecord {
                    meta: crate::steps::stash::StashMeta {
                        v: 1,
                        stash_id: entry.stash_id.clone(),
                        role: role.to_string(),
                        term: if term.is_empty() {
                            None
                        } else {
                            Some(term.to_string())
                        },
                        engine: if engine.is_empty() {
                            None
                        } else {
                            Some(engine.to_string())
                        },
                        created_at: Some(now_ms_default()),
                        state: "stashed".to_string(),
                        mail_id: None,
                        chars: entry.text.encode_utf16().count(),
                        sha256: String::new(),
                        confirmed_draft: Some(entry.confirmed_draft),
                        copied_at: None,
                        deferred_by: None,
                        restore_verify_until: None,
                        restore_verify_text: None,
                        extra: Map::new(),
                    },
                    text: entry.text.clone(),
                    md_path: crate::steps::stash::stash_dir(root.as_path(), role)
                        .join(format!("{}.md", entry.stash_id)),
                    json_path: crate::steps::stash::stash_dir(root.as_path(), role)
                        .join(format!("{}.json", entry.stash_id)),
                    role: role.to_string(),
                    stash_id: entry.stash_id.clone(),
                    typed: entry.typed,
                    mode: entry.mode.clone(),
                    confirmed_draft: entry.confirmed_draft,
                });
            records.push(record);
        }
        Some(records)
    }
}

impl PtyTerminal for M1bPtyTerminal {
    fn read_screen_text(&self, ctx: &ChannelContext, term: &str) -> Option<String> {
        let transport = self.transport(ctx);
        let out = screen_step::read_plain_text(&transport, term);
        if out.error.is_some() {
            None
        } else {
            Some(out.text)
        }
    }

    fn read_screen_pair(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
    ) -> Result<ScreenRec, String> {
        let spec = spec_of(engine)?;
        let transport = self.transport(ctx);
        let pair = screen_step::read_screen_pair_with_spec(&transport, term, engine, &spec);
        if let Some(error) = pair.error {
            return Err(error);
        }
        Ok(ScreenRec {
            typed: pair.rec.typed,
            state: pair.rec.state,
            draft_text: pair.rec.draft_text,
        })
    }

    fn locate(&self, ctx: &ChannelContext, term: &str, engine: &str) -> LocateRec {
        let spec = match spec_of(engine) {
            Ok(s) => s,
            Err(e) => {
                return LocateRec {
                    ok: false,
                    state: "unknown".to_string(),
                    text: String::new(),
                    reason: Some(e),
                };
            }
        };
        let transport = self.transport(ctx);
        let deps = screen_step::make_input_deps(&transport);
        let r = input_lib::action_locate(&deps, term, engine, &spec);
        LocateRec {
            ok: r.ok,
            state: r.state.unwrap_or_else(|| "unknown".to_string()),
            text: r.text,
            reason: r.reason,
        }
    }

    fn clear_input(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
        allow_internal_blank: bool,
    ) -> ClearRec {
        let spec = match spec_of(engine) {
            Ok(s) => s,
            Err(e) => {
                return ClearRec {
                    ok: false,
                    reason: Some(e),
                    placeholder_dropped: false,
                };
            }
        };
        let transport = self.transport(ctx);
        if allow_internal_blank {
            let deps = screen_step::make_input_deps(&transport);
            let r = input_lib::action_clear(&deps, term, engine, &spec, true);
            return ClearRec {
                ok: r.ok,
                reason: r.reason,
                placeholder_dropped: r.placeholder_dropped,
            };
        }
        // Real renew (C1441 §一.5): `steps::screen::clear_input` invokes the
        // `&dyn Fn()` once after `actionClear` (JS `clearInput` calls
        // `renew()`); renew the deliver lock via `steps::lock::renew_locks`
        // when root + role are available instead of a no-op. No PTY-lock
        // params are passed here (the session owns those while `locked`);
        // `renew_locks` itself only rewrites `at` when due and pid-matched.
        let renew_root = self.root_of(ctx);
        let renew_role = seat_key_of(ctx).unwrap_or_else(|_| role_of(ctx));
        let renew_runner: Arc<dyn HcRunner> = match &ctx.hc_runner {
            Some(hook) => hook.0.clone(),
            None => Arc::new(crate::pty_lock::RealHcRunner),
        };
        let renew = move || {
            if let Some(root) = &renew_root
                && !renew_role.trim().is_empty()
            {
                let mut state = lock_step::RenewState {
                    last_renew_ms: 0,
                    token: None,
                };
                let _ = lock_step::renew_locks(
                    renew_runner.as_ref(),
                    root,
                    &renew_role,
                    &mut state,
                    None,
                    None,
                    now_ms_default(),
                    std::process::id(),
                );
            }
        };
        match screen_step::clear_input(&transport, term, engine, &spec, &renew) {
            Ok(outcome) => ClearRec {
                ok: true,
                reason: None,
                placeholder_dropped: outcome == "placeholder_dropped",
            },
            Err(reason) => ClearRec {
                ok: false,
                reason: Some(reason),
                placeholder_dropped: false,
            },
        }
    }

    fn paste_no_enter(&self, ctx: &ChannelContext, term: &str, text: &str) -> Result<(), String> {
        if ctx.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let transport = self.transport(ctx);
        let out = transport.paste_no_enter(term, text);
        if out.ok {
            Ok(())
        } else {
            Err(out
                .error
                .or(out.reason)
                .unwrap_or_else(|| "paste_failed".to_string()))
        }
    }

    fn paste_mail(&self, ctx: &ChannelContext, term: &str, engine: &str, text: &str) -> PasteRec {
        let spec = match spec_of(engine) {
            Ok(s) => s,
            Err(e) => {
                return PasteRec {
                    ok: false,
                    phase: Some("precheck".to_string()),
                    reason: Some(e),
                    verified_via: None,
                    anchor: None,
                };
            }
        };
        let transport = self.transport(ctx);
        let deps = screen_step::make_input_deps(&transport);
        let r = input_lib::action_paste(&deps, term, engine, &spec, text);
        if !r.ok && r.phase.as_deref() == Some("pasted") {
            let mut parts = Vec::new();
            if let Some(v) = r.verify.as_ref() {
                parts.push(format!(
                    "via={} reason={} expected={} actual={}",
                    v.via.as_deref().unwrap_or(""),
                    v.reason.as_deref().unwrap_or(""),
                    v.expected.as_deref().unwrap_or(""),
                    v.actual.as_deref().unwrap_or("")
                ));
            }
            if let Some(w) = r.why.as_deref().filter(|s| !s.is_empty()) {
                parts.push(format!("why={w}"));
            }
            if let Some(d) = r.detail.as_deref().filter(|s| !s.is_empty()) {
                parts.push(format!("detail={d}"));
            }
            let detail = parts.join(" ");
            self.log_verify_failure(
                ctx,
                "paste",
                r.reason.as_deref().unwrap_or("paste_failed"),
                &detail,
            );
        }
        PasteRec {
            ok: r.ok,
            phase: r.phase,
            reason: r.reason,
            verified_via: r.verified_via,
            anchor: r.anchor,
        }
    }

    fn submit(
        &self,
        ctx: &ChannelContext,
        term: &str,
        engine: &str,
        expect_text: &str,
        anchor: Option<PasteAnchor>,
    ) -> SubmitRec {
        let spec = match spec_of(engine) {
            Ok(s) => s,
            Err(e) => {
                return SubmitRec {
                    ok: false,
                    queued: false,
                    uncertain: false,
                    reason: Some(e),
                };
            }
        };
        let transport = self.transport(ctx);
        let deps = screen_step::make_input_deps(&transport);
        // `action_submit` re-verifies the payload and re-checks terminal
        // status (auth card / dialog => hold) right before pressing Enter.
        let r = input_lib::action_submit(
            &deps,
            term,
            engine,
            &spec,
            Some(expect_text),
            anchor.as_ref(),
        );
        if !r.ok && r.verify.is_some() {
            let detail = r
                .verify
                .as_ref()
                .map(|v| {
                    format!(
                        "via={} reason={} expected={} actual={}",
                        v.via.as_deref().unwrap_or(""),
                        v.reason.as_deref().unwrap_or(""),
                        v.expected.as_deref().unwrap_or(""),
                        v.actual.as_deref().unwrap_or("")
                    )
                })
                .unwrap_or_default();
            let reason = r
                .why
                .clone()
                .or_else(|| r.reason.clone())
                .unwrap_or_else(|| "submit_failed".to_string());
            self.log_verify_failure(ctx, "submit", &reason, &detail);
        }
        SubmitRec {
            ok: r.ok,
            queued: r.queued,
            uncertain: r.uncertain,
            reason: r.reason.or_else(|| r.why.clone()),
        }
    }

    fn send_keys(&self, ctx: &ChannelContext, term: &str, keys: &[&str]) -> bool {
        if ctx.is_cancelled() {
            return false;
        }
        let transport = self.transport(ctx);
        let owned: Vec<String> = keys.iter().map(|k| (*k).to_string()).collect();
        screen_step::send_keys_via(&transport, term, &owned).is_ok()
    }

    #[allow(clippy::too_many_arguments)]
    fn stash_draft(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        text: &str,
        mail_id: &str,
        engine: &str,
        confirmed: bool,
    ) -> Option<String> {
        let root = self.root_of(ctx)?;
        crate::steps::stash::stash_draft(
            &root,
            role,
            if term.is_empty() { None } else { Some(term) },
            text,
            if mail_id.is_empty() {
                None
            } else {
                Some(mail_id)
            },
            if engine.is_empty() {
                None
            } else {
                Some(engine)
            },
            now_ms_default(),
            Some(confirmed),
        )
    }

    fn restore_drafts(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) -> Result<(), String> {
        self.restore_drafts_with_window(ctx, role, term, engine, stashes, now_ms_default(), None)
    }

    fn restore_drafts_with_window(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
        lock_start_ms: i64,
        evidence_start_ms: Option<i64>,
    ) -> Result<(), String> {
        if stashes.is_empty() {
            return Ok(());
        }
        let root = self
            .root_of(ctx)
            .ok_or_else(|| "missing_project_root".to_string())?;
        let records = self
            .stash_records(ctx, role, term, engine, stashes)
            .ok_or_else(|| "missing_project_root".to_string())?;
        let deps = self.stash_deps(ctx);
        let result = crate::steps::stash::restore_stashes(
            deps.as_ref(),
            &root,
            role,
            term,
            engine,
            &records,
            lock_start_ms,
            evidence_start_ms,
        );
        if result
            .carded
            .iter()
            .any(|id| records.iter().any(|r| &r.stash_id == id))
        {
            return Err("restore_carded".to_string());
        }
        let all_deleted_or_folded = records.iter().all(|r| {
            crate::steps::stash::read_stash(&root, role, &r.stash_id).is_none()
                || result.folded_kept.iter().any(|id| id == &r.stash_id)
        });
        if all_deleted_or_folded {
            return Ok(());
        }
        // Fallback screen check when restore kept files for sweep.
        let joined = records
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if let Ok(rec) = self.read_screen_pair(ctx, term, engine)
            && rec.state == "draft"
            && comparable(&rec.draft_text) == comparable(&joined)
        {
            return Ok(());
        }
        Err("restore_failed".to_string())
    }

    fn emergency_restore(
        &self,
        ctx: &ChannelContext,
        role: &str,
        term: &str,
        engine: &str,
        stashes: &[StashEntry],
    ) {
        if stashes.is_empty() {
            return;
        }
        let Some(root) = self.root_of(ctx) else {
            return;
        };
        let Some(records) = self.stash_records(ctx, role, term, engine, stashes) else {
            return;
        };
        let deps = self.stash_deps(ctx);
        // m1b `emergency_restore` internally runs
        // `preserve_unconfirmed_placeholder_stashes` first (unconfirmed
        // placeholders are carded, never pasted back).
        crate::steps::stash::emergency_restore(deps.as_ref(), &root, role, term, engine, &records);
    }

    fn update_stash_meta(&self, ctx: &ChannelContext, role: &str, stash_id: &str, patch: &Value) {
        let Some(root) = self.root_of(ctx) else {
            return;
        };
        let patch_map = match patch {
            Value::Object(m) => m.clone(),
            _ => Map::new(),
        };
        let _ = crate::steps::stash::update_stash_meta(&root, role, stash_id, &patch_map);
    }

    fn is_circuit_open(&self, _ctx: &ChannelContext, term: &str) -> bool {
        (self.hooks.circuit_open)(term)
    }
}

// ---------------------------------------------------------------------------
// Pane lock session + batch state machine (deliverBatchPty)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct TerminalInfoLite {
    pub present: bool,
    pub state: String,
    pub blocked: bool,
    pub labels: Map<String, Value>,
}

/// Primitives of `steps/lock.mjs` + gate, injected for the pane-lock session.
pub trait PaneLockBackend: Send + Sync {
    fn terminal_info(&self, ctx: &ChannelContext, term: &str) -> Option<TerminalInfoLite>;
    fn acquire_deliver_lock(&self, ctx: &ChannelContext, role: &str) -> Result<String, String>;
    fn release_deliver_lock(&self, ctx: &ChannelContext, role: &str, token: Option<&str>);
    /// Fallible deliver-lock release (`C1469` §三.2); defaults to `release_deliver_lock` + `Ok(())`
    /// for test doubles, while [`M1bPaneLockBackend`] surfaces real release errors so
    /// dispatcher retry-once actually works in production.
    fn try_release_deliver_lock(
        &self,
        ctx: &ChannelContext,
        role: &str,
        token: Option<&str>,
    ) -> Result<(), String> {
        self.release_deliver_lock(ctx, role, token);
        Ok(())
    }
    fn renew_deliver_lock(
        &self,
        ctx: &ChannelContext,
        role: &str,
        token: Option<&str>,
        last_renew_ms: &mut i64,
        now_ms: i64,
    );
    fn acquire_pty_lock(
        &self,
        ctx: &ChannelContext,
        term: &str,
        reason: &str,
        message: &str,
        ttl_ms: i64,
    ) -> bool;
    fn release_pty_lock(&self, ctx: &ChannelContext, term: &str);
    fn clear_ttl_label(&self, ctx: &ChannelContext, term: &str);
    fn set_phase_labels(&self, ctx: &ChannelContext, term: &str, phase: &str, until_ms: i64);
    fn gate_set_phase(&self, term: &str, phase: &str, until_ms: i64);
    fn saw_typed_input(&self, term: &str, window_ms: i64) -> bool;
    fn is_circuit_open(&self, ctx: &ChannelContext, term: &str) -> bool;
    /// JS `rotatingStateSafe` → "rotating" | "rotating_blocked" | None.
    fn rotating_state(
        &self,
        ctx: &ChannelContext,
        role: &str,
        labels: &Map<String, Value>,
    ) -> Option<String>;
}

/// Default `PaneLockBackend`: a thin adapter over `m1b` `steps::lock`
/// (deliver-lock file with mutex + stale steal, PTY-lock / phase labels
/// through the runner) plus the required [`MailRuntimeHooks`] gate
/// callbacks. No duplicate lock-file or `hc label` code lives here.
pub struct M1bPaneLockBackend {
    hooks: MailRuntimeHooks,
}

impl M1bPaneLockBackend {
    pub fn new(hooks: MailRuntimeHooks) -> Self {
        Self { hooks }
    }

    fn runner_of(ctx: &ChannelContext) -> Arc<dyn HcRunner> {
        match &ctx.hc_runner {
            Some(hook) => hook.0.clone(),
            None => Arc::new(crate::pty_lock::RealHcRunner),
        }
    }
}

impl PaneLockBackend for M1bPaneLockBackend {
    fn terminal_info(&self, ctx: &ChannelContext, term: &str) -> Option<TerminalInfoLite> {
        let got = ctx.hc_get(term);
        let t = got.terminal?;
        let blocked = t
            .status
            .as_ref()
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            == Some("blocked");
        Some(TerminalInfoLite {
            present: true,
            state: t.state.unwrap_or_default(),
            blocked,
            labels: t.labels,
        })
    }

    fn acquire_deliver_lock(&self, ctx: &ChannelContext, role: &str) -> Result<String, String> {
        let root =
            project_root_of(ctx, &ctx.params).ok_or_else(|| "lock_root_unavailable".to_string())?;
        let res = lock_step::acquire_deliver_lock(
            &root,
            role,
            now_ms_default(),
            std::process::id(),
            &lock_step::AcquireDeliverOpts::default(),
        );
        if res.ok {
            Ok(res.token.unwrap_or_default())
        } else {
            Err(res.error.unwrap_or_else(|| "lock_busy".to_string()))
        }
    }

    fn release_deliver_lock(&self, ctx: &ChannelContext, role: &str, token: Option<&str>) {
        let _ = self.try_release_deliver_lock(ctx, role, token);
    }

    fn try_release_deliver_lock(
        &self,
        ctx: &ChannelContext,
        role: &str,
        token: Option<&str>,
    ) -> Result<(), String> {
        let Some(root) = project_root_of(ctx, &ctx.params) else {
            return Err("lock_root_unavailable".to_string());
        };
        let res = lock_step::release_deliver_lock(
            &root,
            role,
            std::process::id(),
            token,
            lock_step::DELIVER_LOCK_MUTEX_TIMEOUT_MS,
        );
        if res.ok {
            Ok(())
        } else {
            Err(res.error.unwrap_or_else(|| "lock_release_failed".to_string()))
        }
    }

    fn renew_deliver_lock(
        &self,
        ctx: &ChannelContext,
        role: &str,
        token: Option<&str>,
        last_renew_ms: &mut i64,
        now_ms: i64,
    ) {
        let Some(root) = project_root_of(ctx, &ctx.params) else {
            return;
        };
        let runner = Self::runner_of(ctx);
        let mut state = lock_step::RenewState {
            last_renew_ms: *last_renew_ms,
            token: token.map(str::to_string),
        };
        // `renew_locks` advances `state.last_renew_ms` only when the lock
        // file still matches our pid (+token): that advance is the
        // confirmation `PaneLockSession::renew` gates the PTY refresh on.
        let matched = lock_step::renew_locks(
            runner.as_ref(),
            &root,
            role,
            &mut state,
            None,
            None,
            now_ms,
            std::process::id(),
        );
        if matched {
            *last_renew_ms = state.last_renew_ms;
        }
    }

    fn acquire_pty_lock(
        &self,
        ctx: &ChannelContext,
        term: &str,
        reason: &str,
        message: &str,
        ttl_ms: i64,
    ) -> bool {
        let runner = Self::runner_of(ctx);
        let res = lock_step::acquire_pty_lock_labels(
            runner.as_ref(),
            term,
            reason,
            message,
            if ttl_ms > 0 {
                Some(ttl_ms as u64)
            } else {
                None
            },
            now_ms_default(),
        );
        res.ok
    }

    fn release_pty_lock(&self, ctx: &ChannelContext, term: &str) {
        let runner = Self::runner_of(ctx);
        let _ = lock_step::release_pty_lock_labels(runner.as_ref(), term);
    }

    fn clear_ttl_label(&self, ctx: &ChannelContext, term: &str) {
        let runner = Self::runner_of(ctx);
        let _ = lock_step::clear_ttl_label(runner.as_ref(), term);
    }

    fn set_phase_labels(&self, ctx: &ChannelContext, term: &str, phase: &str, until_ms: i64) {
        let runner = Self::runner_of(ctx);
        let _ = lock_step::set_mail_phase_labels(runner.as_ref(), term, phase, until_ms);
    }

    fn gate_set_phase(&self, term: &str, phase: &str, until_ms: i64) {
        // The live gate is owned by `m1e` and wired in explicitly through
        // the required `gate_set_phase` hook (C1441 §一.4) — no dead
        // in-memory mirror HashMap lives in this backend.
        (self.hooks.gate_set_phase)(term, phase, until_ms)
    }

    fn saw_typed_input(&self, term: &str, window_ms: i64) -> bool {
        (self.hooks.saw_typed_input)(term, window_ms)
    }

    fn is_circuit_open(&self, _ctx: &ChannelContext, term: &str) -> bool {
        (self.hooks.circuit_open)(term)
    }

    fn rotating_state(
        &self,
        ctx: &ChannelContext,
        role: &str,
        labels: &Map<String, Value>,
    ) -> Option<String> {
        let root = project_root_of(ctx, &ctx.params).unwrap_or_default();
        (self.hooks.rotating_state)(&root, role, labels)
    }
}

/// JS `createPaneLockSession` (state machine over an injected backend).
pub struct PaneLockSession<'a, B: PaneLockBackend> {
    backend: &'a B,
    role: String,
    term: String,
    reason: String,
    message: String,
    system_only: bool,
    deliver_token: Option<String>,
    deliver_last_renew: i64,
    mail_phase: Option<String>,
    unlocked: bool,
    pty_lock_held: bool,
    pub lock_start_ms: i64,
    /// `ChannelContext` clone captured in `claim` so `Drop` can release
    /// the locks on any panic / early return (C1441 §一.2).
    drop_ctx: Option<ChannelContext>,
}

impl<'a, B: PaneLockBackend> PaneLockSession<'a, B> {
    pub fn new(
        backend: &'a B,
        role: &str,
        term: &str,
        reason: &str,
        message: &str,
        system_only: bool,
    ) -> Self {
        Self {
            backend,
            role: role.to_string(),
            term: term.to_string(),
            reason: reason.to_string(),
            message: message.to_string(),
            system_only,
            deliver_token: None,
            deliver_last_renew: 0,
            mail_phase: None,
            unlocked: false,
            pty_lock_held: false,
            lock_start_ms: 0,
            drop_ctx: None,
        }
    }

    pub fn renew(&mut self, ctx: &ChannelContext) {
        // C1441 §一.5 (mirrors JS `renewLocks`): only when a deliver lock
        // was claimed, only when due (`LOCK_RENEW_MS`), and only refresh
        // the PTY lock when `renew_deliver_lock` confirms we still own
        // the deliver lock — signalled by it advancing
        // `deliver_last_renew` (m1b `renew_locks` writes `lastRenew=now`
        // solely on a pid+token match; see `M1bPaneLockBackend`).
        if self.deliver_token.is_none() {
            return;
        }
        let now = now_ms_default();
        if now - self.deliver_last_renew < LOCK_RENEW_MS {
            return;
        }
        let before = self.deliver_last_renew;
        self.backend.renew_deliver_lock(
            ctx,
            &self.role,
            self.deliver_token.as_deref(),
            &mut self.deliver_last_renew,
            now,
        );
        if self.deliver_last_renew <= before {
            return; // not ours any more (or not due in the backend): no refresh
        }
        self.deliver_last_renew = now;
        if self.pty_lock_held {
            self.backend.acquire_pty_lock(
                ctx,
                &self.term,
                &self.reason,
                &self.message,
                DELIVER_LOCK_TTL_MS,
            );
        }
    }

    /// JS `observe`: terminal live + not blocked + not rotating + no foreign PTY lock.
    pub fn observe(
        &self,
        ctx: &ChannelContext,
        check_foreign_pty_lock: bool,
    ) -> Result<TerminalInfoLite, String> {
        let g = self.backend.terminal_info(ctx, &self.term);
        if self.backend.is_circuit_open(ctx, &self.term) {
            return Err("circuit_open".to_string());
        }
        // Strictly `"live"` only (pty.mjs observe): any other state —
        // including missing/empty — aborts as `terminal_absent`.
        let g = match g {
            Some(g) if g.present && g.state == "live" => g,
            _ => return Err("terminal_absent".to_string()),
        };
        if g.blocked {
            return Err("blocked".to_string());
        }
        if !self.system_only
            && let Some(rot) = self.backend.rotating_state(ctx, &self.role, &g.labels)
            && !rot.trim().is_empty()
        {
            return Err(rot);
        }
        if check_foreign_pty_lock
            && parse_pty_lock_from_labels(&g.labels, now_ms_default()).is_some()
        {
            return Err("lock_busy".to_string());
        }
        Ok(g)
    }

    pub fn claim(&mut self, ctx: &ChannelContext) -> Result<(), String> {
        // Captured first so `Drop` can unlock even if acquisition panics
        // after the token lands (`ChannelContext` is `Clone`).
        self.drop_ctx = Some(ctx.clone());
        let token = self.backend.acquire_deliver_lock(ctx, &self.role)?;
        self.deliver_last_renew = now_ms_default();
        self.deliver_token = Some(token);
        Ok(())
    }

    pub fn set_preview_phase(&mut self, ctx: &ChannelContext, until_ms: i64) {
        self.mail_phase = Some("preview".to_string());
        self.backend.gate_set_phase(&self.term, "preview", until_ms);
        self.backend
            .set_phase_labels(ctx, &self.term, "preview", until_ms);
    }

    pub fn lock_pty(&mut self, ctx: &ChannelContext) -> Result<i64, String> {
        let ok = self.backend.acquire_pty_lock(
            ctx,
            &self.term,
            &self.reason.clone(),
            &self.message.clone(),
            DELIVER_LOCK_TTL_MS,
        );
        if !ok {
            let why = if self.backend.is_circuit_open(ctx, &self.term) {
                "circuit_open"
            } else {
                "lock_failed"
            };
            return Err(why.to_string());
        }
        self.pty_lock_held = true;
        self.lock_start_ms = now_ms_default();
        let until = self.lock_start_ms + DELIVER_LOCK_TTL_MS;
        self.mail_phase = Some("locked".to_string());
        self.backend.gate_set_phase(&self.term, "locked", until);
        self.backend
            .set_phase_labels(ctx, &self.term, "locked", until);
        Ok(self.lock_start_ms)
    }

    pub fn try_unlock(
        &mut self,
        ctx: &ChannelContext,
        keep_manual_clear: bool,
    ) -> Result<(), String> {
        if self.unlocked {
            return Ok(());
        }
        if self.deliver_token.is_none() {
            self.unlocked = true;
            return Ok(()); // never claimed: never touch labels/gate (foreign-lock safety)
        }
        let skip_remote = self.backend.is_circuit_open(ctx, &self.term);
        if keep_manual_clear {
            self.mail_phase = Some("manual_clear".to_string());
            self.backend
                .gate_set_phase(&self.term, "manual_clear", now_ms_default());
            if !skip_remote {
                self.backend
                    .set_phase_labels(ctx, &self.term, "manual_clear", now_ms_default());
            }
        } else if self.mail_phase.is_some() {
            self.mail_phase = None;
            self.backend.gate_set_phase(&self.term, "", 0);
            if !skip_remote {
                self.backend.set_phase_labels(ctx, &self.term, "", 0);
            }
        }
        if self.pty_lock_held && !skip_remote {
            self.backend.clear_ttl_label(ctx, &self.term);
            self.backend.release_pty_lock(ctx, &self.term);
            self.pty_lock_held = false;
        }
        let res = self.backend.try_release_deliver_lock(
            ctx,
            &self.role,
            self.deliver_token.as_deref(),
        );
        if res.is_ok() {
            self.unlocked = true;
        }
        res
    }

    pub fn unlock(&mut self, ctx: &ChannelContext, keep_manual_clear: bool) {
        let _ = self.try_unlock(ctx, keep_manual_clear);
    }

    /// C1469 §一.2: disarm `Drop` without releasing the remote/deliver lock
    /// when a timed-out worker thread is still stuck past the cancellation
    /// grace period, so the lock stays held until TTL.
    pub fn abandon(&mut self) {
        self.unlocked = true;
        self.drop_ctx = None;
    }
}

impl<B: PaneLockBackend> Drop for PaneLockSession<'_, B> {
    /// C1441 §一.2: any panic or early return that drops a claimed session
    /// without `unlock` still releases the deliver lock, the PTY lock and
    /// clears the gate phase (`""`, 0). `unlock`'s own `unlocked` guard
    /// prevents double-unlock on the normal path; a backend panic during
    /// this best-effort cleanup is swallowed so `Drop` never aborts from
    /// an already-unwinding stack.
    fn drop(&mut self) {
        if !self.unlocked
            && self.deliver_token.is_some()
            && let Some(ctx) = self.drop_ctx.take()
        {
            let this: &mut Self = self;
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                this.unlock(&ctx, false);
            }));
        }
    }
}

// ---------------------------------------------------------------------------
// PtyChannel (MailChannel::deliver = JS pty.mjs deliver)
// ---------------------------------------------------------------------------

/// pty channel (`scripts/mail/channels/pty.mjs`).
pub struct PtyChannel {
    terminal: Arc<dyn PtyTerminal>,
}

impl PtyChannel {
    /// Default `m1b`-backed channel. The [`MailRuntimeHooks`] are
    /// REQUIRED (C1434 §一.3) — there is intentionally no `Default` /
    /// no-arg constructor silently stubbing the circuit / gate /
    /// roster / log callbacks.
    pub fn new(runtime: MailRuntimeHooks) -> Self {
        Self::with_terminal(Arc::new(M1bPtyTerminal::new(runtime)))
    }

    /// Test-injection constructor (fake terminals in unit tests).
    pub fn with_terminal(terminal: Arc<dyn PtyTerminal>) -> Self {
        Self { terminal }
    }
}

impl MailChannel for PtyChannel {
    fn meta(&self) -> ChannelMeta {
        ChannelMeta {
            name: "pty",
            needs: &["screen", "stash", "slashProbe"],
        }
    }

    fn validate_params(&self, params: &Map<String, Value>) -> Result<(), String> {
        PtyParams::validate(params)
    }

    fn probe(&self, ctx: &ChannelContext) -> ChannelProbe {
        let p = PtyParams::from_params(&ctx.params);
        if !p.enabled {
            return ChannelProbe::unavailable("disabled");
        }
        let term = term_of(ctx);
        if term.is_empty() {
            return ChannelProbe::unavailable("no_input_box");
        }
        match self.terminal.read_screen_pair(ctx, &term, &ctx.engine) {
            Err(e) => {
                let reason = sanitize_reason_code(&e);
                ChannelProbe {
                    available: false,
                    reason: Some(reason),
                    details: None,
                }
            }
            Ok(rec) => {
                if ["ready", "draft", "placeholder"].contains(&rec.state.as_str()) {
                    ChannelProbe {
                        available: true,
                        reason: None,
                        details: Some(json!({"state": rec.state})),
                    }
                } else {
                    ChannelProbe {
                        available: false,
                        reason: Some(if rec.state == "busy" { "temporarily_busy" } else { "no_input_box" }.to_string()),
                        details: Some(json!({"state": rec.state})),
                    }
                }
            }
        }
    }

    fn deliver(&self, ctx: &ChannelContext) -> ChannelOutcome {
        let terminal = &self.terminal;
        let fail = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "pty".to_string(),
            delivered: false,
            uncertain: false,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };
        let uncertain = |reason: &str, details: Option<Value>| ChannelOutcome {
            ok: false,
            channel: "pty".to_string(),
            delivered: false,
            uncertain: true,
            reason: Some(reason.to_string()),
            ack: None,
            details,
        };

        let p = PtyParams::from_params(&ctx.params);
        if !p.enabled {
            return fail("disabled", None);
        }
        let kind = payload_kind(ctx);
        if kind != "mail-notify" && kind != "raw-command" {
            return fail(&format!("unsupported_payload_kind:{kind}"), None);
        }
        if ctx.payload.is_empty() {
            return fail("empty_text", None);
        }
        let term = term_of(ctx);
        let engine = ctx.engine.clone();
        // C1434 §二.6 / C1441 §一.6: ONE fail-closed mailbox name, derived
        // once via `seat_key_of` and used verbatim for stash, every
        // stash-meta patch, emergency/normal restore, and (via
        // `M1bPtyTerminal::log_verify_failure`) verification/audit logs —
        // never a shared `"default"`, never a split `role_of` derivation.
        let role = match seat_key_of(ctx) {
            Ok(k) => k,
            Err(e) => return fail(&e, None),
        };
        let raw = kind == "raw-command";
        let submit = if raw {
            ctx.extra.get("submit") == Some(&Value::Bool(true))
                || ctx.extra.get("mode").and_then(Value::as_str) == Some("type")
        } else {
            true
        };

        if raw {
            // R1-2: raw commands bypass the notify input-box state machine.
            if ctx.is_cancelled() {
                return fail("cancelled", None);
            }
            if let Err(e) = terminal.paste_no_enter(ctx, &term, &ctx.payload) {
                return fail(&sanitize_reason_code(&e), None);
            }
            if !submit {
                return ChannelOutcome::delivered(
                    "pty",
                    Some(json!({"phase": "pasted", "rawCommand": true})),
                );
            }
            sleep_ms(150);
            let make_scrub_ctx = |base: &ChannelContext| {
                let mut s = base.clone();
                s.cancel = None;
                s.deadline = Some(
                    std::time::Instant::now()
                        + std::time::Duration::from_millis(CANCEL_SCRUB_TIMEOUT_MS),
                );
                s
            };
            if ctx.is_cancelled() {
                let scrub_ctx = make_scrub_ctx(ctx);
                let scrub = terminal.clear_input(&scrub_ctx, &term, &engine, true);
                if !scrub.ok {
                    return uncertain(
                        &sanitize_reason_code(&format!(
                            "cancel_scrub_{}",
                            scrub.reason.unwrap_or_else(|| "failed".to_string())
                        )),
                        None,
                    );
                }
                return fail("cancelled", None);
            }
            if !terminal.send_keys(ctx, &term, &["enter"]) {
                if ctx.is_cancelled() {
                    let scrub_ctx = make_scrub_ctx(ctx);
                    let scrub = terminal.clear_input(&scrub_ctx, &term, &engine, true);
                    if !scrub.ok {
                        return uncertain(
                            &sanitize_reason_code(&format!(
                                "cancel_scrub_{}",
                                scrub.reason.unwrap_or_else(|| "failed".to_string())
                            )),
                            None,
                        );
                    }
                    return fail("cancelled", None);
                }
                if terminal.is_circuit_open(ctx, &term) {
                    return fail("circuit_open", None);
                }
                return uncertain("submit_uncertain", None);
            }
            let trimmed = ctx.payload.trim();
            if trimmed.starts_with('/') {
                sleep_ms(250);
                if !ctx.is_cancelled()
                    && let Some(screen) = terminal.read_screen_text(ctx, &term)
                {
                    // Mirror JS `pty.mjs`: `[❯>›]\s*<escaped>(?:\s*│)?\s*$`
                    // per screen line, so boxed prompts (`│ ❯ /new`,
                    // `│ ❯ /new │`) still trigger the second Enter.
                    let hit = regex::Regex::new(&format!(
                        r"[❯>›]\s*{}(?:\s*│)?\s*$",
                        regex::escape(trimmed)
                    ))
                    .map(|re| screen.lines().any(|line| re.is_match(line)))
                    .unwrap_or(false);
                    if hit && !ctx.is_cancelled() {
                        let _ = terminal.send_keys(ctx, &term, &["enter"]);
                    }
                }
            }
            return ChannelOutcome::delivered(
                "pty",
                Some(json!({"rawCommand": true, "submitted": true})),
            );
        }

        let (_fold_chars, fold_markers) = fold_params(ctx);

        // C956: existing draft → stash (disk first) → clear → paste → submit → restore.
        let mut stashed: Option<StashEntry> = None;
        let guard = terminal.locate(ctx, &term, &engine);
        if guard.ok && guard.state == "draft" {
            if is_courier_notify_residue(&guard.text) {
                if ctx.is_cancelled() {
                    return fail("cancelled", None);
                }
                // Residue of our own earlier notify: clear without stashing.
                let cleared = terminal.clear_input(ctx, &term, &engine, false);
                if !cleared.ok {
                    return fail(
                        &sanitize_reason_code(&format!(
                            "residue_clear_{}",
                            cleared.reason.unwrap_or_else(|| "failed".to_string())
                        )),
                        None,
                    );
                }
            } else if matches_fold_markers(&fold_markers, &guard.text) {
                // Folded draft cannot be recovered byte-for-byte: abort untouched.
                return fail("draft_unrecoverable", Some(json!({"state": "draft"})));
            } else {
                if ctx.is_cancelled() {
                    return fail("cancelled", None);
                }
                let mail_id = crate::channels::watch::letter_id_of(ctx).unwrap_or_default();
                let stash_id = match terminal.stash_draft(
                    ctx,
                    &role,
                    &term,
                    &guard.text,
                    &mail_id,
                    &engine,
                    true,
                ) {
                    Some(id) => id,
                    None => return fail("stash_failed", None), // zero clear keys sent
                };
                if ctx.is_cancelled() {
                    return fail("cancelled", Some(json!({"stashId": stash_id})));
                }
                let cleared = terminal.clear_input(ctx, &term, &engine, false);
                if !cleared.ok {
                    // JS: stash stays pending_restore for the sweep; the box was
                    // never successfully cleared, so no emergency paste is tried.
                    terminal.update_stash_meta(
                        ctx,
                        &role,
                        &stash_id,
                        &json!({"state": "pending_restore"}),
                    );
                    return fail(
                        &sanitize_reason_code(&format!(
                            "stash_clear_{}",
                            cleared.reason.unwrap_or_else(|| "failed".to_string())
                        )),
                        Some(json!({"stashId": stash_id})),
                    );
                }
                stashed = Some(StashEntry {
                    stash_id,
                    text: guard.text.clone(),
                    typed: true,
                    mode: "plain".to_string(),
                    confirmed_draft: true,
                });
            }
        }

        let make_scrub_ctx = |base: &ChannelContext| {
            let mut s = base.clone();
            s.cancel = None;
            s.deadline = Some(
                std::time::Instant::now()
                    + std::time::Duration::from_millis(CANCEL_SCRUB_TIMEOUT_MS),
            );
            s
        };
        let emergency_with =
            |c: &ChannelContext, terminal: &dyn PtyTerminal, stashed: &Option<StashEntry>| {
                if let Some(e) = stashed {
                    terminal.emergency_restore(c, &role, &term, &engine, std::slice::from_ref(e));
                }
            };
        let emergency = |terminal: &dyn PtyTerminal, stashed: &Option<StashEntry>| {
            emergency_with(ctx, terminal, stashed);
        };

        if ctx.is_cancelled() {
            let scrub_ctx = make_scrub_ctx(ctx);
            emergency_with(&scrub_ctx, &**terminal, &stashed);
            return fail("cancelled", None);
        }
        let pasted = terminal.paste_mail(ctx, &term, &engine, &ctx.payload);
        if !pasted.ok {
            let reason = pasted
                .reason
                .clone()
                .unwrap_or_else(|| "paste_failed".to_string());
            if reason == "circuit_open" || terminal.is_circuit_open(ctx, &term) {
                return fail(
                    "circuit_open",
                    Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
                );
            }
            if pasted.phase.as_deref() != Some("pasted") {
                // Paste primitive never ran: box holds only human content.
                emergency(&**terminal, &stashed);
                return fail(
                    &sanitize_reason_code(&reason),
                    Some(json!({"phase": "precheck"})),
                );
            }
            // Half-pasted: scrub first; scrub failure is uncertain (never re-deliver).
            let scrub = terminal.clear_input(ctx, &term, &engine, true);
            if !scrub.ok {
                if let Some(e) = &stashed {
                    terminal.update_stash_meta(
                        ctx,
                        &role,
                        &e.stash_id,
                        &json!({"state": "pending_restore"}),
                    );
                }
                return uncertain(
                    &sanitize_reason_code(&format!(
                        "paste_scrub_{}",
                        scrub.reason.unwrap_or_else(|| "failed".to_string())
                    )),
                    Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
                );
            }
            emergency(&**terminal, &stashed);
            return fail(
                &sanitize_reason_code(&reason),
                Some(json!({"phase": "pasted"})),
            );
        }

        // Re-check the circuit and cancellation right before pressing Enter;
        // the default backend's `action_submit` additionally re-verifies
        // terminal status (auth card / dialog) immediately before Enter (§二.2).
        if ctx.is_cancelled() {
            let scrub_ctx = make_scrub_ctx(ctx);
            let scrub = terminal.clear_input(&scrub_ctx, &term, &engine, true);
            if !scrub.ok {
                if let Some(e) = &stashed {
                    terminal.update_stash_meta(
                        ctx,
                        &role,
                        &e.stash_id,
                        &json!({"state": "pending_restore"}),
                    );
                }
                return uncertain(
                    &sanitize_reason_code(&format!(
                        "cancel_scrub_{}",
                        scrub.reason.unwrap_or_else(|| "failed".to_string())
                    )),
                    Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
                );
            }
            emergency_with(&scrub_ctx, &**terminal, &stashed);
            return fail("cancelled", None);
        }
        if terminal.is_circuit_open(ctx, &term) {
            return fail(
                "circuit_open",
                Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
            );
        }
        let submitted = terminal.submit(ctx, &term, &engine, &ctx.payload, pasted.anchor);
        if submitted.ok {
            let mut details = json!({"queued": submitted.queued});
            if let Some(e) = &stashed {
                details["draftStashed"] = json!(true);
                match terminal.restore_drafts(ctx, &role, &term, &engine, std::slice::from_ref(e)) {
                    Ok(()) => {
                        details["draftRestored"] = json!(true);
                    }
                    Err(rerr) => {
                        // Match JS pty.mjs:198-203 & C1430: the notification IS
                        // already submitted, so return `delivered` (`queued`) to
                        // prevent a second delivery on fall-through, while keeping
                        // `restoreError` and `stashId` visible (never swallowed).
                        details["draftRestored"] = json!(false);
                        details["restoreError"] = json!(rerr);
                        details["stashId"] = json!(e.stash_id);
                        return ChannelOutcome::delivered("pty", Some(details));
                    }
                }
            }
            return ChannelOutcome::delivered("pty", Some(details));
        }
        if submitted.uncertain {
            if let Some(e) = &stashed {
                terminal.update_stash_meta(
                    ctx,
                    &role,
                    &e.stash_id,
                    &json!({"state": "pending_restore"}),
                );
            }
            return uncertain(
                "submit_uncertain",
                Some(
                    json!({"reason": submitted.reason.clone(), "stashId": stashed.as_ref().map(|e| e.stash_id.clone())}),
                ),
            );
        }
        if submitted.reason.as_deref() == Some("cancelled") {
            let scrub_ctx = make_scrub_ctx(ctx);
            let scrub = terminal.clear_input(&scrub_ctx, &term, &engine, true);
            if !scrub.ok {
                if let Some(e) = &stashed {
                    terminal.update_stash_meta(
                        ctx,
                        &role,
                        &e.stash_id,
                        &json!({"state": "pending_restore"}),
                    );
                }
                return uncertain(
                    &sanitize_reason_code(&format!(
                        "cancel_scrub_{}",
                        scrub.reason.unwrap_or_else(|| "failed".to_string())
                    )),
                    Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
                );
            }
            emergency_with(&scrub_ctx, &**terminal, &stashed);
            return fail("cancelled", None);
        }
        if submitted.reason.as_deref() == Some("circuit_open")
            || terminal.is_circuit_open(ctx, &term)
        {
            return fail("circuit_open", None);
        }
        let scrub = terminal.clear_input(ctx, &term, &engine, true);
        if !scrub.ok {
            if let Some(e) = &stashed {
                terminal.update_stash_meta(
                    ctx,
                    &role,
                    &e.stash_id,
                    &json!({"state": "pending_restore"}),
                );
            }
            return uncertain(
                &sanitize_reason_code(&format!(
                    "submit_scrub_{}",
                    scrub.reason.unwrap_or_else(|| "failed".to_string())
                )),
                Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
            );
        }
        emergency(&**terminal, &stashed);
        fail(
            &sanitize_reason_code(&format!(
                "submit_{}",
                submitted
                    .reason
                    .clone()
                    .unwrap_or_else(|| "failed".to_string())
            )),
            Some(json!({"stashId": stashed.as_ref().map(|e| e.stash_id.clone())})),
        )
    }

    // JS exports no `idle` for pty: trait default (`None`) applies.

    fn inject(&self, ctx: &ChannelContext) -> Result<Option<Value>, String> {
        let _ = ctx;
        // JS inject: pty never alters launch argv/env/files.
        Ok(Some(json!({"argv": [], "env": {}, "files": []})))
    }
}
