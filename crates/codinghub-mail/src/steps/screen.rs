//! `m1b`: 1:1 port of `scripts/mail/steps/screen.mjs` — screen reads,
//! history checks, text normalization, and clear/paste/submit step wrappers
//! (Stage 092 S1a). Reuses `scripts/input/*` plain reads; no Ovis/styled
//! screens here.
//!
//! JS wires `ctx` (hc runner, circuit breaker from `steps/identity`, sleep,
//! clock, paste) through `makeInputDeps`. Rust mirrors that seam with the
//! [`ScreenTransport`] trait: [`RealScreenTransport`] runs the real `hc`
//! binary and framed paste today, and `m1e` injects its circuit-breaker
//! `is_circuit_open` closure when it lands (see integration notes).
//!
//! JS exports mirrored:
//! - `readScreenPair` → [`read_screen_pair`]
//! - `readHistory` → [`read_history`]
//! - `historyMarkerAboveComposer` → [`history_marker_above_composer`]
//! - `historyMarkerOutsideScreen` → [`history_marker_outside_screen`]
//! - `normalizeText` → [`normalize_text`]
//! - `stableText` → [`stable_text`]
//! - `HISTORY_MATCH_ENGINES` → [`history_match_engines`]
//! - `historyHasCompleteUserBlock` → [`history_has_complete_user_block`]
//! - `makeInputDeps` → [`make_input_deps`] / [`InputDepsAdapter`]
//! - `rawGetAsync` → [`raw_get`]
//! - `readPlainTextAsync` → [`read_plain_text`]
//! - `sendKeysVia` → [`send_keys_via`]
//! - `waitWithRenew` → [`wait_with_renew`]
//! - `clearInput` → [`clear_input`]
//! - `pasteDraftVerified` → [`paste_draft_verified`]

use crate::hc::{self, HcResult};
use crate::input::herdr::{KeysOutcome, ReadScreenOutcome};
use crate::input::lib::{self, InputSpec, InputTransport};
use crate::pty_lock::{self, PasteOutcome};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};

/// Block owner tag for skeleton tracking.
pub const BLOCK: &str = "m1b";

/// Source JS module mirrored by this file.
pub const JS_SOURCE: &str = "scripts/mail/steps/screen.mjs";

/// `courierAbort` reason codes returned by [`clear_input`] (`Err` payloads).
pub const ABORT_CIRCUIT_OPEN: &str = "circuit_open";
/// `clear_input` abort: terminal absent/read failed.
pub const ABORT_TERMINAL_ABSENT: &str = "terminal_absent";
/// `clear_input` abort: clear keys could not empty the box (CLEAR_FAILED).
pub const ABORT_MANUAL_CLEAR: &str = "manual_clear";
/// `clear_input` abort: a dialog appeared mid-clear.
pub const ABORT_BLOCKED: &str = "blocked";
/// `clear_input` abort: input box unrecognizable.
pub const ABORT_NO_INPUT_BOX: &str = "no_input_box";
/// `clear_input` abort: temporary UI overlay (e.g. agy rating bar).
pub const ABORT_TEMPORARILY_BUSY: &str = "temporarily_busy";

/// Transport seam for the screen steps (JS `ctx` surface used here).
pub trait ScreenTransport: Send + Sync {
    /// Runs `hc <args>` with a bounded timeout (JS `runHcAsync`).
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> HcResult;
    /// Whether the per-terminal circuit breaker is open (JS
    /// `isTerminalCircuitOpen`). Required: every transport must state its
    /// breaker behaviour explicitly (no silent default-closed).
    fn is_circuit_open(&self, term: &str) -> bool;
    /// Sleep (poll/settle delays).
    fn sleep_ms(&self, ms: u64);
    /// Clock (ms since epoch).
    fn now_ms(&self) -> i64;
    /// Bracketed paste without Enter.
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome;
    /// Cooperative cancellation check forwarded to `InputTransport` so `hc`
    /// write primitives abort immediately before sending keys/paste.
    fn is_cancelled(&self) -> bool {
        false
    }
}

/// Circuit-breaker predicate injected by `m1e` identity.
pub type CircuitOpenFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Real transport: real `hc` subprocess + framed paste; the circuit check
/// is an injected closure (real breaker lands with `m1e` identity).
pub struct RealScreenTransport {
    /// Circuit-breaker predicate.
    pub circuit_open: CircuitOpenFn,
}

impl RealScreenTransport {
    /// Wires the real transport with an explicit circuit-breaker predicate.
    pub fn new(circuit_open: CircuitOpenFn) -> Self {
        Self { circuit_open }
    }
}

impl ScreenTransport for RealScreenTransport {
    fn run_hc(&self, args: &[String], timeout_ms: u64) -> HcResult {
        hc::hc(args, timeout_ms)
    }
    fn is_circuit_open(&self, term: &str) -> bool {
        (self.circuit_open)(term)
    }
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    fn now_ms(&self) -> i64 {
        hc::now_ms()
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        pty_lock::paste_text_no_enter_sync(term, text, &pty_lock::PasteOpts::default())
    }
}

/// `send_keys_via` outcome (JS `{ status, error, circuitOpen? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct SendKeysOutcome {
    /// Exit status.
    pub status: i32,
    /// Error message (`None` on success).
    pub error: Option<String>,
    /// Whether the circuit breaker short-circuited the call.
    pub circuit_open: bool,
}

impl SendKeysOutcome {
    /// Whether keys landed.
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.status == 0
    }
}

/// `hc keys` through the step transport (JS `sendKeysVia`): a non-zero exit
/// is a failure — clear/submit must never treat "keys not sent" as success.
pub fn send_keys_via(
    transport: &dyn ScreenTransport,
    term: &str,
    keys: &[String],
) -> SendKeysOutcome {
    let keys: Vec<String> = keys.iter().filter(|k| !k.is_empty()).cloned().collect();
    if keys.is_empty() {
        return SendKeysOutcome {
            status: 0,
            error: None,
            circuit_open: false,
        };
    }
    if transport.is_circuit_open(term) {
        return SendKeysOutcome {
            status: 1,
            error: Some("circuit_open".into()),
            circuit_open: true,
        };
    }
    let mut args = vec!["keys".to_string(), term.to_string()];
    args.extend(keys);
    let r = transport.run_hc(&args, 15_000);
    let error = r.error.clone().or_else(|| {
        if r.status == 0 {
            None
        } else {
            Some(format!("hc keys 退出 {}", r.status))
        }
    });
    SendKeysOutcome {
        status: r.status,
        error,
        circuit_open: false,
    }
}

/// Plain-text read outcome (JS `readPlainTextAsync` shape).
#[derive(Debug, Clone, PartialEq)]
pub struct ReadPlainOutcome {
    /// Screen text.
    pub text: String,
    /// `complete !== false`.
    pub complete: bool,
    /// Read mode when reported.
    pub how: Option<Value>,
    /// Read failure reason when reported.
    pub why: Option<Value>,
    /// `read_failed` / `circuit_open` when failed.
    pub error: Option<String>,
    /// Whether the circuit breaker short-circuited the call.
    pub circuit_open: bool,
}

/// Plain `hc read --json` (JS `readPlainTextAsync`): keeps
/// `complete`/`how`/`why` for fail-safe callers; non-JSON output falls back
/// to the raw stdout text as a complete screen (JS behavior).
pub fn read_plain_text(transport: &dyn ScreenTransport, term: &str) -> ReadPlainOutcome {
    if transport.is_circuit_open(term) {
        return ReadPlainOutcome {
            text: String::new(),
            complete: false,
            how: None,
            why: None,
            error: Some("circuit_open".into()),
            circuit_open: true,
        };
    }
    let r = transport.run_hc(
        &["read".to_string(), term.to_string(), "--json".to_string()],
        10_000,
    );
    if r.error.is_some() || r.status != 0 {
        return ReadPlainOutcome {
            text: String::new(),
            complete: false,
            how: None,
            why: None,
            error: Some("read_failed".into()),
            circuit_open: false,
        };
    }
    match serde_json::from_str::<Value>(&r.out) {
        Ok(j) => {
            if j.get("error").is_some_and(|e| !e.is_null()) {
                return ReadPlainOutcome {
                    text: String::new(),
                    complete: false,
                    how: None,
                    why: None,
                    error: Some("read_failed".into()),
                    circuit_open: false,
                };
            }
            let text = j
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| r.out.clone());
            ReadPlainOutcome {
                text,
                complete: j.get("complete").and_then(Value::as_bool) != Some(false),
                how: j.get("how").cloned().filter(|v| !v.is_null()),
                why: j.get("why").cloned().filter(|v| !v.is_null()),
                error: None,
                circuit_open: false,
            }
        }
        Err(_) => ReadPlainOutcome {
            text: r.out.clone(),
            complete: true,
            how: None,
            why: None,
            error: None,
            circuit_open: false,
        },
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// Raw `hc get` JSON (JS `rawGetAsync`): keeps top-level `turn`; failures
/// are `{"error": ...}` objects (`circuitOpen` flagged for the adapter).
pub fn raw_get(transport: &dyn ScreenTransport, term: &str) -> Value {
    if transport.is_circuit_open(term) {
        return serde_json::json!({ "error": "circuit_open", "circuitOpen": true });
    }
    let r = transport.run_hc(&["get".to_string(), term.to_string()], 15_000);
    if r.error.is_some() || r.status != 0 {
        let msg = if !r.err.is_empty() {
            r.err.clone()
        } else if let Some(e) = &r.error {
            e.clone()
        } else {
            "hc get 失败".to_string()
        };
        return serde_json::json!({ "error": msg });
    }
    match serde_json::from_str::<Value>(&r.out) {
        Ok(j) => {
            if let Some(err) = j.get("error").filter(|e| !e.is_null()) {
                let msg = err
                    .get("message")
                    .filter(|m| !m.is_null())
                    .map(js_string)
                    .unwrap_or_else(|| "hc get 错误".to_string());
                serde_json::json!({ "error": msg })
            } else {
                j
            }
        }
        Err(e) => serde_json::json!({ "error": e.to_string() }),
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `makeInputDeps` adapter (JS): routes input actions through the step
/// transport with resolved-address reuse and circuit-hit tracking.
pub struct InputDepsAdapter<'a> {
    transport: &'a dyn ScreenTransport,
    resolved: Mutex<Option<String>>,
    hit_circuit: Mutex<bool>,
}

impl<'a> InputDepsAdapter<'a> {
    /// Wraps a step transport.
    pub fn new(transport: &'a dyn ScreenTransport) -> Self {
        Self {
            transport,
            resolved: Mutex::new(None),
            hit_circuit: Mutex::new(false),
        }
    }

    /// Resolved terminal address learned from `hc get`, when any.
    pub fn resolved_term(&self) -> Option<String> {
        lock(&self.resolved).clone()
    }

    /// Whether any wrapped call hit the circuit breaker.
    pub fn hit_circuit_open(&self) -> bool {
        *lock(&self.hit_circuit)
    }

    fn mark_circuit(&self) {
        *lock(&self.hit_circuit) = true;
    }
}

/// Builds an [`InputDepsAdapter`] (JS `makeInputDeps`).
pub fn make_input_deps<'a>(transport: &'a dyn ScreenTransport) -> InputDepsAdapter<'a> {
    InputDepsAdapter::new(transport)
}

impl InputTransport for InputDepsAdapter<'_> {
    fn get_terminal(&self, term: &str) -> Value {
        let g = raw_get(self.transport, term);
        if g.get("circuitOpen").and_then(Value::as_bool) == Some(true) {
            self.mark_circuit();
            return g;
        }
        if g.get("error").is_none_or(|e| e.is_null())
            && let Some(addr) = g.get("address").and_then(Value::as_str)
        {
            let addr = addr.trim().to_string();
            if !addr.is_empty() {
                if self.transport.is_circuit_open(&addr) {
                    self.mark_circuit();
                    return serde_json::json!({
                        "error": "circuit_open", "circuitOpen": true,
                    });
                }
                *lock(&self.resolved) = Some(addr);
            }
        }
        g
    }
    fn read_screen(&self, term: &str) -> ReadScreenOutcome {
        let target = self.resolved_term().unwrap_or_else(|| term.to_string());
        let r = read_plain_text(self.transport, &target);
        if r.circuit_open || self.transport.is_circuit_open(&target) {
            self.mark_circuit();
        }
        ReadScreenOutcome {
            text: r.text,
            complete: r.complete,
            how: r.how,
            why: r.why,
            error: r.error,
        }
    }
    fn send_keys(&self, term: &str, keys: &[String]) -> KeysOutcome {
        let target = self.resolved_term().unwrap_or_else(|| term.to_string());
        let r = send_keys_via(self.transport, &target, keys);
        if r.circuit_open || self.transport.is_circuit_open(&target) {
            self.mark_circuit();
        }
        KeysOutcome {
            status: r.status,
            error: r.error,
        }
    }
    fn paste_no_enter(&self, term: &str, text: &str) -> PasteOutcome {
        let target = self.resolved_term().unwrap_or_else(|| term.to_string());
        self.transport.paste_no_enter(&target, text)
    }
    fn sleep_ms(&self, ms: u64) {
        self.transport.sleep_ms(ms);
    }
    fn now_ms(&self) -> i64 {
        self.transport.now_ms()
    }
    fn is_cancelled(&self) -> bool {
        self.transport.is_cancelled()
    }
}

/// Screen-pair recognition record (JS `rec`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenRec {
    /// `ready|draft|placeholder|covered|unknown|gone`.
    pub state: String,
    /// Draft/placeholder candidate text.
    pub draft_text: String,
    /// `true` only for located drafts (clear-verified later; JS semantics).
    pub typed: bool,
    /// Always `plain` on this path.
    pub mode: String,
}

/// `readScreenPair` result (JS `{ error?, plain, ansi, rec, why? }`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenPair {
    /// `circuit_open` / `read_failed` when the pair could not be read.
    pub error: Option<String>,
    /// Located box text (empty on failure paths that carry no `error`).
    pub plain: String,
    /// Always `None` on the plain path (kept for shape parity).
    pub ansi: Option<String>,
    /// Recognition record.
    pub rec: ScreenRec,
    /// Failure reason on non-error failure paths.
    pub why: Option<String>,
}

fn unknown_pair(error: Option<String>, why: Option<String>) -> ScreenPair {
    ScreenPair {
        error,
        plain: String::new(),
        ansi: None,
        rec: ScreenRec {
            state: "unknown".into(),
            draft_text: String::new(),
            typed: false,
            mode: "plain".into(),
        },
        why,
    }
}

/// Screen + locate (JS `readScreenPair`): plain `hc read --json` through
/// `actionLocate`; hold/ambiguous/incomplete reads stay unrecognized
/// (`unknown`/`gone`) so callers fail closed with `no_input_box`.
pub fn read_screen_pair(transport: &dyn ScreenTransport, term: &str, engine: &str) -> ScreenPair {
    let spec = lib::get_input_spec(engine);
    read_screen_pair_with_spec(transport, term, engine, &spec)
}

/// [`read_screen_pair`] with an explicit spec.
pub fn read_screen_pair_with_spec(
    transport: &dyn ScreenTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
) -> ScreenPair {
    if transport.is_circuit_open(term) {
        return unknown_pair(Some("circuit_open".into()), Some("circuit_open".into()));
    }
    let deps = make_input_deps(transport);
    let loc = lib::action_locate(&deps, term, engine, spec);
    if !loc.ok {
        let eff = deps.resolved_term().unwrap_or_else(|| term.to_string());
        let reason = loc.reason.clone().unwrap_or_default();
        if reason == "circuit_open" || deps.hit_circuit_open() || transport.is_circuit_open(&eff) {
            return unknown_pair(Some("circuit_open".into()), Some("circuit_open".into()));
        }
        if reason == "read_failed" {
            return unknown_pair(Some("read_failed".into()), None);
        }
        let state = if reason == "terminal_absent" || reason == "terminal_not_live" {
            "gone"
        } else if reason == "temporarily_busy" {
            "busy"
        } else {
            "unknown"
        };
        return ScreenPair {
            error: None,
            plain: String::new(),
            ansi: None,
            rec: ScreenRec {
                state: state.into(),
                draft_text: String::new(),
                typed: false,
                mode: "plain".into(),
            },
            why: Some(reason),
        };
    }
    let state = loc.state.clone().unwrap_or_else(|| "unknown".into());
    let draft_text = if state == "draft" || state == "placeholder" {
        loc.text.clone()
    } else {
        String::new()
    };
    ScreenPair {
        error: None,
        plain: loc.text,
        ansi: None,
        rec: ScreenRec {
            typed: state == "draft",
            state,
            draft_text,
            mode: "plain".into(),
        },
        why: None,
    }
}

/// Reads screen + 400 lines of history (`hc read --lines 400 --json`);
/// `None` on any failure (JS `readHistory`).
pub fn read_history(transport: &dyn ScreenTransport, term: &str) -> Option<String> {
    if transport.is_circuit_open(term) {
        return None;
    }
    let r = transport.run_hc(
        &[
            "read".to_string(),
            term.to_string(),
            "--lines".to_string(),
            "400".to_string(),
            "--json".to_string(),
        ],
        10_000,
    );
    if r.error.is_some() || r.status != 0 {
        return None;
    }
    match serde_json::from_str::<Value>(&r.out) {
        Ok(j) => {
            if j.get("error").is_some_and(|e| !e.is_null()) {
                None
            } else {
                Some(
                    j.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| r.out.clone()),
                )
            }
        }
        Err(_) => Some(r.out.clone()),
    }
}

fn history_marker_above_with_spec(history_text: &str, spec: &InputSpec, marker: &str) -> bool {
    let text = hc::strip_ansi(history_text);
    if !text.contains(marker) {
        return false;
    }
    let Some(prompt_re) = lib::build_prompt_regex(spec) else {
        return false;
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let mut input_idx: i64 = -1;
    for (i, line) in lines.iter().enumerate().rev() {
        if prompt_re.is_match(line) {
            input_idx = i as i64;
            break;
        }
    }
    if input_idx < 0 {
        return false;
    }
    lines[..input_idx as usize]
        .iter()
        .any(|line| line.contains(marker))
}

/// Marker evidence strictly above the last prompt line (JS
/// `historyMarkerAboveComposer`): history includes the live composer, so
/// in-box markers must never count as delivered evidence.
pub fn history_marker_above_composer(history_text: &str, engine: &str, marker: &str) -> bool {
    let spec = lib::get_input_spec(engine);
    history_marker_above_with_spec(history_text, &spec, marker)
}

fn history_marker_outside_with_spec(
    history_text: &str,
    screen_text: Option<&str>,
    spec: &InputSpec,
    marker: &str,
) -> bool {
    let Some(screen) = screen_text else {
        return false;
    };
    if screen.contains(marker) {
        return false;
    }
    history_marker_above_with_spec(history_text, spec, marker)
}

/// Delivery evidence must satisfy all of: current screen read OK, marker
/// absent from the current screen, marker above the last prompt in history
/// (JS `historyMarkerOutsideScreen`, C105 B1). Any miss fails closed.
pub fn history_marker_outside_screen(
    history_text: &str,
    screen_text: Option<&str>,
    engine: &str,
    marker: &str,
) -> bool {
    let spec = lib::get_input_spec(engine);
    history_marker_outside_with_spec(history_text, screen_text, &spec, marker)
}

/// RESTORE comparison normalization (JS `normalizeText`): per-line trimEnd,
/// all whitespace runs collapsed to one space, trimmed.
pub fn normalize_text(s: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out.trim().to_string()
}

/// Pre-lock stable-view (JS `stableText`): CR removed and per-line trailing
/// blanks trimmed, but internal whitespace preserved (`a b` → `a  b` is a
/// change). Restore/stash signals keep using [`normalize_text`].
pub fn stable_text(s: &str) -> String {
    s.replace('\r', "")
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}

fn history_match_engines_cached() -> &'static BTreeSet<String> {
    static SET: OnceLock<BTreeSet<String>> = OnceLock::new();
    SET.get_or_init(|| {
        let mut out = BTreeSet::new();
        for id in lib::engines() {
            if lib::engine_glyphs(&id).iter().any(|g| g == "›") {
                out.insert(id);
            }
        }
        out
    })
}

/// Engines eligible for history-match deletion signals (JS
/// `HISTORY_MATCH_ENGINES`): only engines whose configured prompt glyphs
/// include the exclusive user glyph `›`; computed from `engines.json`.
pub fn history_match_engines() -> &'static BTreeSet<String> {
    history_match_engines_cached()
}

fn history_has_complete_with_spec(
    history_text: &str,
    engine: &str,
    spec: &InputSpec,
    stash_text: &str,
) -> bool {
    let want = normalize_text(stash_text);
    if want.is_empty() {
        return false;
    }
    if !history_match_engines().contains(engine) {
        return false;
    }
    let Some(prompt_re) = lib::build_prompt_regex(spec) else {
        return false;
    };
    let text = hc::strip_ansi(history_text);
    let lines: Vec<&str> = text.split('\n').collect();
    let mut input_idx: i64 = -1;
    for (i, line) in lines.iter().enumerate().rev() {
        if prompt_re.is_match(line) {
            input_idx = i as i64;
            break;
        }
    }
    if input_idx <= 0 {
        return false;
    }
    let mut blocks: Vec<String> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for line in &lines[..input_idx as usize] {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(cur.join("\n"));
                cur = Vec::new();
            }
        } else {
            cur.push(line);
        }
    }
    if !cur.is_empty() {
        blocks.push(cur.join("\n"));
    }
    blocks.iter().any(|block| {
        let block_lines: Vec<&str> = block.split('\n').collect();
        let first = block_lines.first().copied().unwrap_or("");
        if !prompt_re.is_match(first) {
            return false;
        }
        let stripped_first = prompt_re.replace(first, "").into_owned();
        let mut parts = vec![stripped_first];
        parts.extend(block_lines.iter().skip(1).map(|s| (*s).to_string()));
        normalize_text(&parts.join("\n")) == want
    })
}

/// Whether history holds the complete sent user block (JS
/// `historyHasCompleteUserBlock`): blank-separated blocks above the live
/// prompt, first line a real user prompt, normalized full equality only.
pub fn history_has_complete_user_block(history_text: &str, engine: &str, stash_text: &str) -> bool {
    let spec = lib::get_input_spec(engine);
    history_has_complete_with_spec(history_text, engine, &spec, stash_text)
}

/// Chunked wait renewing an external lease each chunk (JS `waitWithRenew`).
pub fn wait_with_renew(
    transport: &dyn ScreenTransport,
    total_ms: u64,
    chunk_ms: u64,
    renew: &dyn Fn(),
) {
    let chunk = if chunk_ms == 0 { 1 } else { chunk_ms };
    let mut waited = 0u64;
    while waited < total_ms {
        let step = chunk.min(total_ms - waited);
        transport.sleep_ms(step);
        waited += step;
        renew();
    }
}

/// CLEAR step (JS `clearInput`): delegates to `actionClear`; returns
/// `cleared` / `placeholder_dropped`, or an abort reason code as `Err`.
pub fn clear_input(
    transport: &dyn ScreenTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    renew: &dyn Fn(),
) -> Result<String, String> {
    let deps = make_input_deps(transport);
    let r = lib::action_clear(&deps, term, engine, spec, false);
    renew();
    if r.ok && r.placeholder_dropped {
        return Ok("placeholder_dropped".to_string());
    }
    if r.ok {
        return Ok("cleared".to_string());
    }
    let reason = r.reason.clone().unwrap_or_default();
    // JS checks the breaker against the resolved terminal address first.
    let eff_term = deps.resolved_term().unwrap_or_else(|| term.to_string());
    if reason == "circuit_open" || deps.hit_circuit_open() || transport.is_circuit_open(&eff_term) {
        return Err(ABORT_CIRCUIT_OPEN.to_string());
    }
    if reason == "read_failed" || reason == "terminal_absent" {
        return Err(ABORT_TERMINAL_ABSENT.to_string());
    }
    if reason == "cancelled" {
        return Err("cancelled".to_string());
    }
    if reason == "clear_failed" {
        return Err(ABORT_MANUAL_CLEAR.to_string());
    }
    if reason == "blocked" {
        return Err(ABORT_BLOCKED.to_string());
    }
    if reason == "temporarily_busy" {
        return Err(ABORT_TEMPORARILY_BUSY.to_string());
    }
    Err(ABORT_NO_INPUT_BOX.to_string())
}

/// `paste_draft_verified` outcome (JS return shape).
#[derive(Debug, Clone, PartialEq)]
pub struct PasteDraftVerified {
    /// Whether the verified paste succeeded.
    pub ok: bool,
    /// Failure reason (`paste_failed` etc.).
    pub reason: Option<String>,
    /// Failure phase (`precheck`/`pasted`).
    pub phase: Option<String>,
    /// `exact` | `collapsed` on success.
    pub verified_via: Option<String>,
}

/// Verified draft paste-back (JS `pasteDraftVerified`): known full text +
/// pre-paste anchor through `actionPaste` only; `collapsed` keeps the stash
/// for the delete-signal sweep, `exact` deletes it. Failures never guess.
pub fn paste_draft_verified(
    transport: &dyn ScreenTransport,
    term: &str,
    engine: &str,
    spec: &InputSpec,
    text: &str,
) -> PasteDraftVerified {
    let deps = make_input_deps(transport);
    let pasted = lib::action_paste(&deps, term, engine, spec, text);
    if !pasted.ok {
        return PasteDraftVerified {
            ok: false,
            reason: pasted.reason.or_else(|| Some("paste_failed".into())),
            phase: pasted.phase,
            verified_via: None,
        };
    }
    let via = if pasted.verified_via.as_deref() == Some("collapsed") {
        "collapsed"
    } else {
        "exact"
    };
    PasteDraftVerified {
        ok: true,
        reason: None,
        phase: None,
        verified_via: Some(via.into()),
    }
}
