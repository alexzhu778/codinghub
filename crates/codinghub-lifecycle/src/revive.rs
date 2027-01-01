//! 1:1 port of `scripts/revive.mjs` (Stage 185 T832 M2 block 3).
//!
//! JS → Rust mapping (every JS export; the task's 18):
//!
//! | JS (`revive.mjs`) | Rust (`revive`) |
//! |---|---|
//! | `DEFAULT_REVIVE_CORE_STATE_TIMEOUT_MS` | [`DEFAULT_REVIVE_CORE_STATE_TIMEOUT_MS`] |
//! | `reviveCoreStateMode` | [`revive_core_state_mode`] |
//! | `queryCoreSeatStateForRevive` | [`query_core_seat_state_for_revive`] |
//! | `evaluateRecycleCoreGate` | [`evaluate_recycle_core_gate`] |
//! | `selectOwnedCorpseShell` | [`select_owned_corpse_shell`] |
//! | `maybeClearStaleAgyKeyringCache` | [`maybe_clear_stale_agy_keyring_cache`] |
//! | `memberLifecycleState` | [`member_lifecycle_state`] |
//! | `shellSingleQuote` | [`shell_single_quote`] |
//! | `ensureIsolatedScriptHasResumeArg` | [`ensure_isolated_script_has_resume_arg`] |
//! | `resolveIsolatedReviveCommand` | [`resolve_isolated_revive_command`] |
//! | `buildPreservedLabelArgs` | [`build_preserved_label_args`] |
//! | `sendShellCommandClean` | [`send_shell_command_clean`] |
//! | `needsHeal` | [`needs_heal`] |
//! | `acquireReviveLock` | [`acquire_revive_lock`] |
//! | `updateRosterHcTerm` | [`update_roster_hc_term`] |
//! | `waitForEngineReady` | [`wait_for_engine_ready`] |
//! | `healMember` | [`heal_member`] |
//! | `recycleMember` | [`recycle_member`] |
//!
//! Also ported: `isMemberBusyForRecycle` ([`is_member_busy_for_recycle`]),
//! the JS re-exports `nativeFileExists`/`nativeProcessAlive`/`nativeCwd`
//! ([`native_file_exists`]/[`native_process_alive`]/[`native_cwd`],
//! store-type subset over the bundled engines catalog with injected
//! closures in [`HealContext`] taking precedence),
//! `resumeArgv`/`resumeArgvTokens` ([`resume_argv`]/
//! [`resume_argv_tokens`]), `isIdleShell`, and the internal helpers
//! `verifyEngineStartup`, `checkCodexProviderMismatch`,
//! `syncRunSessionDisableFlags`, host-account environment transforms,
//! `refreshSeatEnvAfterRespawn`.
//!
//! All terminal operations go through [`TerminalIo`] (write/start/
//! stop/read) plus the injectable observation/label/keys closures in
//! [`HealContext`] — the JS `hc`/`hcGet` seams. No new trait is
//! introduced. The revive lock is the JS atomic directory lock
//! `<work/status|.runtime>/.revive-<role>.lock/owner.json` with
//! stale takeover. Caller identity is never guessed here; the RPC
//! layer (`seat.revive` in `lib.rs`) gates first.

use codinghub_project::roster::{self, Roster, RosterMember, RosterMemberPatch, SeatEnv};
use codinghub_rpc_types::{CoreRpcError, ReviveLockOwner, RotateSettings};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::seat_env::{self, EngineSpecLite, LabelSetResult};
use crate::traits::{self, TerminalIo, TerminalStartRequest};
use crate::watchdog::TerminalObservation;
use crate::revive_probe::{
    self, BLOCKED_DIR_TRUST_REASON, MissingNativeDisposition,
    collect_files_recursive, expand_home_candidates, find_codex_rollout_in_dir,
    native_probe_homes, safe_sqlite_ident,
};

/// JS `DEFAULT_REVIVE_CORE_STATE_TIMEOUT_MS`.
pub const DEFAULT_REVIVE_CORE_STATE_TIMEOUT_MS: i64 = 800;

/// JS `reviveCoreStateMode(env)`: `"legacy"` only when
/// `CODINGHUB_STATE_FOR_REVIVE` trims/lowercases to `legacy`.
pub fn revive_core_state_mode(env: &HashMap<String, String>) -> &'static str {
    match env.get("CODINGHUB_STATE_FOR_REVIVE") {
        Some(raw) if raw.trim().to_lowercase() == "legacy" => "legacy",
        _ => "core",
    }
}

/// JS `queryCoreSeatStateForRevive(o, ctx)`: legacy mode -> `None`;
/// core mode reads the seat record directly from the required
/// [`SeatStateSource`](crate::traits::SeatStateSource) (core
/// in-memory state, no socket round-trip) or `None` on any failure
/// (fail-closed downstream), mirroring timeout/no-response.
pub fn query_core_seat_state_for_revive(
    member: &RosterMember,
    source: &dyn crate::traits::SeatStateSource,
    project_root: &Path,
    env: &HashMap<String, String>,
    _core_state_timeout_ms: Option<i64>,
) -> Option<Value> {
    if revive_core_state_mode(env) == "legacy" {
        return None;
    }
    let role = member.role.trim();
    let term = member.hc_term.as_deref().unwrap_or("").trim();
    if role.is_empty() && (term.is_empty() || term == "—") {
        return None;
    }
    source
        .get_seat_state(project_root, role)
        .ok()
        .flatten()
        .filter(|v| v.is_object())
}

/// Legacy busy verdict (JS `isMemberBusyForRecycle` return).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyBusy {
    /// Whether the member is busy.
    pub busy: bool,
    /// Why-text (`None` → JS `legacy_idle` at the gate).
    pub why: Option<String>,
}

/// JS `evaluateRecycleCoreGate` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RecycleGateResult {
    /// Whether recycling is allowed.
    pub allow: bool,
    /// Whether the member counts as busy.
    pub busy: bool,
    /// Decision source tag (JS `source`).
    pub source: String,
    /// Human-readable reason (JS `why`).
    pub why: String,
}

/// JS `evaluateRecycleCoreGate(coreSeatState, o, {mode})` (fail-closed):
/// legacy defers to the supplied busy verdict; core allows only
/// `state == "idle"` with a non-degraded probe tier.
pub fn evaluate_recycle_core_gate(
    core_seat_state: Option<&Value>,
    legacy_busy: Option<&LegacyBusy>,
    mode: &str,
) -> RecycleGateResult {
    if mode == "legacy" {
        let b = legacy_busy.cloned().unwrap_or(LegacyBusy {
            busy: false,
            why: None,
        });
        return RecycleGateResult {
            allow: !b.busy,
            busy: b.busy,
            source: "legacy".to_string(),
            why: b.why.unwrap_or_else(|| "legacy_idle".to_string()),
        };
    }
    let Some(state) = core_seat_state.filter(|v| v.is_object()) else {
        return RecycleGateResult {
            allow: false,
            busy: true,
            source: "core_unavailable".to_string(),
            why: "core 无响应（fail-closed）".to_string(),
        };
    };
    let state_name = state.get("state").and_then(Value::as_str);
    if state_name == Some("offline") {
        return RecycleGateResult { allow: true, busy: false, source: "core".to_string(), why: "core state=offline".to_string() };
    }
    if state.get("probeTier").and_then(Value::as_str) == Some("degraded") {
        return RecycleGateResult {
            allow: false,
            busy: true,
            source: "core_degraded".to_string(),
            why: "降级引擎 degraded（fail-closed）".to_string(),
        };
    }
    if state_name == Some("unknown") {
        let reason = state
            .get("unknownReason")
            .and_then(Value::as_str)
            .filter(|r| !r.is_empty());
        let why = match reason {
            Some(r) => format!("core state=unknown:{r}（fail-closed）"),
            None => "core state=unknown（fail-closed）".to_string(),
        };
        return RecycleGateResult {
            allow: false,
            busy: true,
            source: "core_unknown".to_string(),
            why,
        };
    }
    if state_name == Some("idle") {
        return RecycleGateResult {
            allow: true,
            busy: false,
            source: "core".to_string(),
            why: "core state=idle".to_string(),
        };
    }
    let reasons = state
        .get("reasons")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| {
            format!(
                " ({})",
                a.iter()
                    .map(crate::traits::js_to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })
        .unwrap_or_default();
    RecycleGateResult {
        allow: false,
        busy: true,
        source: "core".to_string(),
        why: format!("core state={}{reasons}", state_name.unwrap_or("unknown")),
    }
}

/// JS `isMemberBusyForRecycle(o)` over the observation, with the
/// screen read supplied by `screen_text` (or the terminal gateway).
pub fn is_member_busy_for_recycle(
    obs: &ReviveMemberObs,
    screen_text: Option<&str>,
    terminal_io: &dyn TerminalIo,
) -> LegacyBusy {
    let g = &obs.g;
    if g.error || g.state.as_deref() != Some("live") {
        return LegacyBusy {
            busy: false,
            why: None,
        };
    }
    if g.status_present && g.status_state.as_deref() == Some("working") {
        return LegacyBusy {
            busy: true,
            why: Some("hc status=working".to_string()),
        };
    }
    let engine = obs.member.engine.as_deref().unwrap_or("");
    if !g.status_present
        && let Some(spec) = seat_env::get_engine_spec(engine)
        && !spec.screen_working_patterns.is_empty()
    {
        let raw = match screen_text {
            Some(s) => s.to_string(),
            None => crate::seat_runtime::read_terminal_screen_text(
                obs.member.hc_term.as_deref(),
                Some(terminal_io),
            ),
        };
        if !raw.is_empty() {
            let stripped = crate::watchdog::strip_ansi(&raw);
            let tail: Vec<&str> = stripped
                .split('\n')
                .map(|l| l.trim_end())
                .filter(|l| !l.is_empty())
                .collect();
            let tail_text = tail
                .iter()
                .rev()
                .take(10)
                .rev()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n");
            for pat in &spec.screen_working_patterns {
                if Regex::new(&format!("(?i){pat}"))
                    .map(|re| re.is_match(&tail_text))
                    .unwrap_or(false)
                {
                    return LegacyBusy {
                        busy: true,
                        why: Some("screenRules=working".to_string()),
                    };
                }
            }
        }
    }
    LegacyBusy {
        busy: false,
        why: None,
    }
}

/// JS `shellSingleQuote(s)`.
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// JS `formatResumeTokens(tokens)` (internal in JS): safe tokens bare,
/// everything else single-quoted, space-joined.
pub fn format_resume_tokens(tokens: &[String]) -> String {
    let safe = Regex::new(r"^[A-Za-z0-9_.,=:/@-]+$").expect("static regex");
    tokens
        .iter()
        .map(|t| {
            if safe.is_match(t) {
                t.clone()
            } else {
                shell_single_quote(t)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Member observation + runtime override carriers
// ---------------------------------------------------------------------------

/// Runtime-resolution result subset consumed by revive
/// (JS `resolveResumeRuntimeConfig` / `ctx.resumeRuntime` shapes).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuntimeOverride {
    /// Resolved model.
    pub model: Option<String>,
    /// Resolved effort.
    pub effort: Option<String>,
    /// Extra argv tokens to append (`extraArgs`).
    pub extra_args: Vec<String>,
    /// Whether the omp config must be preserved (`preserveConfigYml`).
    pub preserve_config_yml: bool,
    /// omp config path when preserving.
    pub omp_config_path: Option<String>,
    /// Unreadable reason tag (`reason`).
    pub reason: Option<String>,
}

impl From<&codinghub_engines::ResumeRuntimeResult> for RuntimeOverride {
    fn from(r: &codinghub_engines::ResumeRuntimeResult) -> Self {
        Self {
            model: r.model.clone(),
            effort: r.effort.clone(),
            extra_args: r.extra_args.clone(),
            preserve_config_yml: r.preserve_config_yml,
            omp_config_path: r.omp_config_path.clone(),
            reason: r.reason.clone(),
        }
    }
}

impl RuntimeOverride {
    fn to_engines_result(&self, engine: &str) -> codinghub_engines::ResumeRuntimeResult {
        codinghub_engines::ResumeRuntimeResult {
            ok: true,
            engine: engine.to_string(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            source: None,
            extra_args: self.extra_args.clone(),
            preserve_config_yml: self.preserve_config_yml,
            omp_config_path: self.omp_config_path.clone(),
            reason: self.reason.clone(),
        }
    }
}

/// One member under revive consideration (JS `obs = {...member, g}`).
#[derive(Debug, Clone, Default)]
pub struct ReviveMemberObs {
    /// Roster member row.
    pub member: RosterMember,
    /// Terminal observation (`g`).
    pub g: TerminalObservation,
    /// Core seat-state record when already fetched.
    pub core_seat_state: Option<Value>,
    /// Pre-resolved resume runtime (`obs.resumeRuntime`).
    pub resume_runtime: Option<RuntimeOverride>,
}

impl ReviveMemberObs {
    /// Member role (`obs.role`, falling back to name).
    pub fn role(&self) -> &str {
        if !self.member.role.is_empty() {
            &self.member.role
        } else {
            &self.member.name
        }
    }
    /// Member engine id.
    pub fn engine(&self) -> Option<&str> {
        self.member.engine.as_deref()
    }
    /// Member native session id.
    pub fn native_id(&self) -> Option<&str> {
        self.member.native_id.as_deref()
    }
    /// Member hc terminal id.
    pub fn hc_term(&self) -> Option<&str> {
        self.member.hc_term.as_deref()
    }
}

// ---------------------------------------------------------------------------
// selectOwnedCorpseShell
// ---------------------------------------------------------------------------

/// One terminal row in a corpse scan (JS `hc ls` entries).
#[derive(Debug, Clone, Default)]
pub struct CorpseTerminal {
    /// Terminal name.
    pub name: Option<String>,
    /// Terminal address.
    pub address: Option<String>,
    /// Terminal cwd.
    pub cwd: Option<String>,
    /// Terminal state label.
    pub state: Option<String>,
    /// Foreground argv (joined text form).
    pub fg_argv: String,
    /// Terminal labels.
    pub labels: BTreeMap<String, String>,
}

/// Detail fetch result for one corpse candidate (JS `getTerminal`).
#[derive(Debug, Clone, Default)]
pub struct CorpseTerminalDetail {
    /// Error flag (`gg.error`).
    pub error: bool,
    /// Foreground argv text.
    pub fg_argv: String,
    /// Terminal labels.
    pub labels: BTreeMap<String, String>,
}

/// Selected corpse shell with its authoritative labels attached
/// (JS `{...terminal, labels}`).
#[derive(Debug, Clone)]
pub struct SelectedCorpse {
    /// The picked terminal row.
    pub terminal: CorpseTerminal,
    /// Labels to inherit from the detail fetch.
    pub labels: BTreeMap<String, String>,
}

fn norm_opt(v: Option<&str>) -> String {
    v.map(str::trim).unwrap_or_default().to_string()
}

/// JS `selectOwnedCorpseShell(terminals, seat, opts)` — strict
/// ownership: same cwd + live + idle shell + own name/labels; hard
/// rejects for foreign names, foreign `ovis.tab`, and anonymous
/// shells with no ownership label. Priority 1 (exact own shell)
/// beats priority 2 (label ownership).
pub fn select_owned_corpse_shell(
    terminals: &[CorpseTerminal],
    seat_role: Option<&str>,
    seat_hc_term: Option<&str>,
    cwd: Option<&str>,
    other_terms: &HashSet<String>,
    used_corpses: &HashSet<String>,
    get_terminal: &dyn Fn(&str) -> Option<CorpseTerminalDetail>,
) -> Option<SelectedCorpse> {
    let hc_term = norm_opt(seat_hc_term);
    let role = norm_opt(seat_role);
    if hc_term.is_empty() && role.is_empty() {
        return None;
    }
    let mut candidates: Vec<(CorpseTerminal, BTreeMap<String, String>, bool)> = Vec::new();
    for t in terminals {
        if t.cwd.as_deref() != cwd || t.state.as_deref() != Some("live") {
            continue;
        }
        let address = norm_opt(t.address.as_deref());
        let name = norm_opt(t.name.as_deref());
        if other_terms.contains(&name) || other_terms.contains(&address) {
            continue;
        }
        if used_corpses.contains(&address) {
            continue;
        }
        let key = if !address.is_empty() { &address } else { &name };
        let fetched = get_terminal(key);
        let detail = match fetched {
            Some(d) => d,
            None => CorpseTerminalDetail {
                error: false,
                fg_argv: t.fg_argv.clone(),
                labels: t.labels.clone(),
            },
        };
        if detail.error {
            continue;
        }
        if !seat_env::is_idle_shell(&detail.fg_argv) {
            continue;
        }
        // `hc get` is authoritative for labels: when the fetch
        // succeeded, its label map wins verbatim — empty means
        // empty, never topped up with the list snapshot's stale
        // labels. (The list fallback above only applies when the
        // fetch itself returned nothing.)
        let labels = detail.labels.clone();
        let ovis_tab = norm_opt(labels.get("ovis.tab").map(String::as_str));
        let codinghub_role = norm_opt(labels.get("codinghub.role").map(String::as_str));
        // Hard reject 1: foreign name.
        if !name.is_empty() && name != hc_term && name != role {
            continue;
        }
        // Hard reject 2: ovis.tab points at another seat.
        if !ovis_tab.is_empty() && ovis_tab != role && ovis_tab != hc_term {
            continue;
        }
        // Hard reject 3: anonymous shell (not exact address) with no
        // ownership label hit.
        if name.is_empty()
            && address != hc_term
            && ovis_tab != role
            && ovis_tab != hc_term
            && codinghub_role != role
            && codinghub_role != hc_term
        {
            continue;
        }
        let priority1 = (!name.is_empty() && (name == hc_term || name == role))
            || (!address.is_empty() && address == hc_term);
        let priority2 = (name.is_empty() || name == role || name == hc_term)
            && (ovis_tab == role
                || ovis_tab == hc_term
                || (!codinghub_role.is_empty() && codinghub_role == role));
        if !priority1 && !priority2 {
            continue;
        }
        candidates.push((t.clone(), labels, priority1));
    }
    let picked = candidates
        .iter()
        .find(|(_, _, p1)| *p1)
        .or_else(|| candidates.first())?;
    Some(SelectedCorpse {
        terminal: picked.0.clone(),
        labels: picked.1.clone(),
    })
}

// ---------------------------------------------------------------------------
// maybeClearStaleAgyKeyringCache
// ---------------------------------------------------------------------------

/// Keyring lock probe verdict (JS `true`/`false`/`'unknown'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyringLocked {
    /// Keyring still locked.
    Locked,
    /// Keyring unlocked.
    Unlocked,
    /// Probe unavailable/unknown.
    Unknown,
}

/// Injectable keyring probe (JS `probeLocked`).
pub type ProbeKeyringFn = Arc<dyn Fn() -> KeyringLocked + Send + Sync>;

/// Log sink borrowed form (JS `onLog`).
pub type KeyringLogFn<'a> = dyn Fn(&str, &str) + 'a;

/// JS `maybeClearStaleAgyKeyringCache` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyringClearResult {
    /// Whether the cache marker was cleared.
    pub cleared: bool,
    /// JS `reason` tag.
    pub reason: &'static str,
}

/// JS host agy 0600 file-token presence
/// (`<host>/.gemini/antigravity-cli/antigravity-oauth-token`).
pub fn has_host_agy_file_token(host_home: &Path) -> bool {
    host_home
        .join(".gemini")
        .join("antigravity-cli")
        .join("antigravity-oauth-token")
        .exists()
}

/// Real busctl keyring probe (JS `defaultProbeAgyKeyringLocked`,
/// 1:1): query the login collection's `Locked` property over the
/// session bus; any failure, timeout (2s), or unparsable output is
/// `Unknown` (marker retained — the fail-safe direction).
pub fn default_probe_agy_keyring_locked() -> KeyringLocked {
    use std::process::{Command, Stdio};
    let uid = {
        #[cfg(unix)]
        {
            unsafe { libc::getuid() }
        }
        #[cfg(not(unix))]
        {
            0
        }
    };
    let xdg_runtime = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_default()
        .trim()
        .to_string();
    let xdg = if !xdg_runtime.is_empty() {
        xdg_runtime
    } else if uid != 0 {
        format!("/run/user/{uid}")
    } else {
        String::new()
    };
    let raw_dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .unwrap_or_default()
        .trim().to_string();
    let dbus = if !raw_dbus.is_empty() && raw_dbus != "disabled:" {
        raw_dbus
    } else if !xdg.is_empty() {
        format!("unix:path={xdg}/bus")
    } else {
        String::new()
    };
    let mut cmd = Command::new("busctl");
    cmd.args([
        "--user",
        "get-property",
        "org.freedesktop.secrets",
        "/org/freedesktop/secrets/collection/login",
        "org.freedesktop.Secret.Collection",
        "Locked",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    if !xdg.is_empty() {
        cmd.env("XDG_RUNTIME_DIR", &xdg);
    }
    if !dbus.is_empty() {
        cmd.env("DBUS_SESSION_BUS_ADDRESS", &dbus);
    }
    let Ok(mut child) = cmd.spawn() else {
        return KeyringLocked::Unknown;
    };
    let deadline = std::time::Instant::now() + Duration::from_millis(2000);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return KeyringLocked::Unknown;
                }
                let mut out = String::new();
                if let Some(mut stdout) = child.stdout.take() {
                    use std::io::Read;
                    let _ = stdout.read_to_string(&mut out);
                }
                let trimmed = out.trim();
                if trimmed.ends_with("true") {
                    return KeyringLocked::Locked;
                }
                if trimmed.ends_with("false") {
                    return KeyringLocked::Unlocked;
                }
                return KeyringLocked::Unknown;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return KeyringLocked::Unknown;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return KeyringLocked::Unknown,
        }
    }
}

/// JS `maybeClearStaleAgyKeyringCache(hostHome, {probeLocked, onLog})`:
/// clears the keyring-unavailable cooldown marker only when it exists
/// and the probe unambiguously reports "unlocked". Without an
/// injected probe the real busctl probe above runs (any failure is
/// `Unknown`, marker retained — the fail-safe direction).
pub fn maybe_clear_stale_agy_keyring_cache(
    host_home: Option<&Path>,
    probe_locked: Option<&ProbeKeyringFn>,
    on_log: Option<&KeyringLogFn<'_>>,
) -> KeyringClearResult {
    let host = host_home
        .map(|p| p.to_string_lossy().trim().to_string())
        .unwrap_or_default();
    if host.is_empty() {
        return KeyringClearResult {
            cleared: false,
            reason: "no_host",
        };
    }
    {
        let host_path = Path::new(&host);
        if has_host_agy_file_token(host_path) {
            return KeyringClearResult {
                cleared: false,
                reason: "file_token",
            };
        }
        let cache_file = host_path
            .join(".gemini")
            .join("antigravity-cli")
            .join("cache")
            .join("antigravity-keyring-unavailable");
        if !cache_file.exists() {
            return KeyringClearResult {
                cleared: false,
                reason: "no_marker",
            };
        }
        let locked = match probe_locked {
            Some(probe) => probe(),
            None => default_probe_agy_keyring_locked(),
        };
        match locked {
            KeyringLocked::Locked => KeyringClearResult {
                cleared: false,
                reason: "locked",
            },
            KeyringLocked::Unknown => KeyringClearResult {
                cleared: false,
                reason: "unknown",
            },
            KeyringLocked::Unlocked => {
                if std::fs::remove_file(&cache_file).is_err() && cache_file.exists() {
                    return KeyringClearResult {
                        cleared: false,
                        reason: "error",
                    };
                }
                if let Some(log) = on_log {
                    log("清理过期 agy 钥匙串冷却缓存", &cache_file.to_string_lossy());
                }
                KeyringClearResult {
                    cleared: true,
                    reason: "cleared",
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// memberLifecycleState
// ---------------------------------------------------------------------------

/// JS `memberLifecycleState(root, role, labels)`: rotating two-state
/// via the watchdog block's `is_role_rotating` core (global rotate
/// settings file, `/proc`, wall clock). Any anomaly -> `None`.
pub fn member_lifecycle_state(
    root: Option<&Path>,
    role: Option<&str>,
    labels: &BTreeMap<String, String>,
) -> Option<String> {
    let settings = crate::rotate_config::read_rotate_settings_default();
    member_lifecycle_state_with(
        root,
        role,
        labels,
        &settings,
        traits::now_ms(),
        Path::new("/proc"),
    )
}

/// Effective rotate settings for a revive probe: the caller's
/// explicit settings when given, otherwise the global rotate
/// settings file resolved through `env` (JS `readRotateSettings()`
/// — never a hardcoded default copy).
pub fn effective_rotate_settings(
    explicit: Option<&RotateSettings>,
    env: &HashMap<String, String>,
) -> RotateSettings {
    match explicit {
        Some(s) => s.clone(),
        None => crate::rotate_config::read_rotate_settings(
            &crate::rotate_config::get_rotate_settings_path_with_env(Some(env)),
        ),
    }
}

/// [`member_lifecycle_state`] with injectable settings/clock/proc root.
pub fn member_lifecycle_state_with(
    root: Option<&Path>,
    role: Option<&str>,
    labels: &BTreeMap<String, String>,
    settings: &RotateSettings,
    now_ms: i64,
    proc_root: &Path,
) -> Option<String> {
    let root = root?;
    let role = role.filter(|r| !r.is_empty())?;
    crate::watchdog::is_role_rotating(root, role, labels, settings, now_ms, proc_root)
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// ensureIsolatedScriptHasResumeArg
// ---------------------------------------------------------------------------

struct ResumeArgDescriptor {
    markers: Vec<String>,
    insert_tokens: Vec<String>,
}

fn resume_arg_descriptor_for_engine(engine: &str) -> Option<ResumeArgDescriptor> {
    let spec = seat_env::get_engine_spec(engine)?;
    if let Some(word) = &spec.session_subcommand {
        let word = if word.trim().is_empty() {
            "resume"
        } else {
            word.trim()
        };
        return Some(ResumeArgDescriptor {
            markers: vec![word.to_string()],
            insert_tokens: vec![word.to_string(), "{id}".to_string()],
        });
    }
    if let Some(flag) = &spec.session_flag {
        let mut markers = vec![flag.clone()];
        markers.extend(spec.session_flag_aliases.iter().cloned());
        return Some(ResumeArgDescriptor {
            markers,
            insert_tokens: vec![flag.clone(), "{id}".to_string()],
        });
    }
    // Fallback: token before {id} in the standard resume template.
    let toks = spec.resume_standard.clone()?;
    let idx = toks.iter().position(|t| t.contains("{id}"))?;
    if idx >= 1 {
        let prev = &toks[idx - 1];
        if prev != "{binary}" && prev != "{fullAccessFlags}" && !prev.contains("{id}") {
            if toks[idx] != "{id}" {
                let marker = match toks[idx].split('=').next() {
                    Some(head) if toks[idx].contains('=') => head.to_string(),
                    _ => prev.clone(),
                };
                return Some(ResumeArgDescriptor {
                    markers: vec![marker],
                    insert_tokens: vec![toks[idx].clone()],
                });
            }
            return Some(ResumeArgDescriptor {
                markers: vec![prev.clone()],
                insert_tokens: vec![prev.clone(), "{id}".to_string()],
            });
        }
    }
    None
}

/// Minimal shell word splitter (JS `splitExecLineTokens`).
pub fn split_exec_line_tokens(line: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut has = false;
    for ch in line.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            has = true;
            continue;
        }
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    esc = true;
                } else {
                    cur.push(ch);
                }
                continue;
            }
            _ => {}
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            has = true;
            continue;
        }
        if ch == '\\' {
            esc = true;
            has = true;
            continue;
        }
        if ch.is_whitespace() {
            if !cur.is_empty() || has {
                out.push(std::mem::take(&mut cur));
                has = false;
            }
            continue;
        }
        cur.push(ch);
        has = true;
    }
    if !cur.is_empty() || has {
        out.push(cur);
    }
    out
}

fn io_error_code(e: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => "ENOENT".to_string(),
        ErrorKind::PermissionDenied => "EACCES".to_string(),
        ErrorKind::AlreadyExists => "EEXIST".to_string(),
        _ => {
            if let Some(code) = e.raw_os_error() {
                format!("E{code}")
            } else {
                e.to_string()
            }
        }
    }
}

/// JS `ensureIsolatedScriptHasResumeArg` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsureResumeResult {
    /// Whether the operation succeeded.
    pub ok: bool,
    /// Whether the script was rewritten.
    pub changed: bool,
    /// JS `reason` tag.
    pub reason: String,
}

/// JS `ensureIsolatedScriptHasResumeArg(scriptPath, engine, nativeId)`:
/// appends this engine's session-resume tokens (from the engines
/// catalog, never hard-coded) to the last `exec` line of an isolated
/// `run-session.sh`, atomically at 0600, only when missing.
pub fn ensure_isolated_script_has_resume_arg(
    script_path: &Path,
    engine: Option<&str>,
    native_id: Option<&str>,
) -> EnsureResumeResult {
    let target = script_path.to_string_lossy().trim().to_string();
    if target.is_empty() {
        return EnsureResumeResult {
            ok: false,
            changed: false,
            reason: "no_script_path".into(),
        };
    }
    let engine_id = engine.unwrap_or("").trim();
    if engine_id.is_empty() {
        return EnsureResumeResult {
            ok: false,
            changed: false,
            reason: "no_engine".into(),
        };
    }
    let sid = native_id.unwrap_or("").trim();
    if sid.is_empty() {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "no_native_id".into(),
        };
    }
    let Some(mut descriptor) = resume_arg_descriptor_for_engine(engine_id) else {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "no_session_arg_template".into(),
        };
    };
    for tok in descriptor.insert_tokens.iter_mut() {
        if tok == "{id}" {
            *tok = sid.to_string();
        }
        if tok.contains("{id}") {
            *tok = tok.replace("{id}", sid);
        }
    }
    let text = match std::fs::read_to_string(&target) {
        Ok(t) => t,
        Err(e) => {
            return EnsureResumeResult {
                ok: false,
                changed: false,
                reason: format!("read_failed:{}", io_error_code(&e)),
            };
        }
    };
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let exec_re = Regex::new(r"^\s*exec\s+").expect("static");
    let Some(idx) = lines.iter().rposition(|l| exec_re.is_match(l)) else {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "no_exec_line".into(),
        };
    };
    let exec_line = lines[idx].clone();
    let after_exec = exec_re.replace(&exec_line, "");
    let tokens: Vec<String> = split_exec_line_tokens(&after_exec)
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect();
    let has_resume = tokens.iter().any(|tok| {
        descriptor
            .markers
            .iter()
            .any(|m| tok == m || tok.starts_with(&format!("{m}=")))
    });
    if has_resume {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "already_has_resume".into(),
        };
    }
    let insert_text = if Regex::new(r#"^\s*exec\s+['"]"#)
        .expect("static")
        .is_match(&exec_line)
    {
        descriptor
            .insert_tokens
            .iter()
            .map(|t| shell_single_quote(t))
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        format_resume_tokens(&descriptor.insert_tokens)
    };
    if insert_text.is_empty() {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "no_session_arg_template".into(),
        };
    }
    let had_cr = exec_line.ends_with('\r');
    let core = exec_line
        .trim_end_matches('\r')
        .trim_end_matches([' ', '\t']);
    lines[idx] = format!("{core} {insert_text}{}", if had_cr { "\r" } else { "" });
    let next_text = lines.join("\n");
    if next_text == text {
        return EnsureResumeResult {
            ok: true,
            changed: false,
            reason: "already_has_resume".into(),
        };
    }
    let target_path = PathBuf::from(&target);
    let tmp_path = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        target,
        std::process::id(),
        traits::random_hex(8)
    ));
    let write = (|| -> Result<(), std::io::Error> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut file = opts.open(&tmp_path)?;
            file.write_all(next_text.as_bytes())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp_path, &next_text)?;
        }
        std::fs::rename(&tmp_path, &target_path)
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp_path);
        return EnsureResumeResult {
            ok: false,
            changed: false,
            reason: format!("write_failed:{}", io_error_code(&e)),
        };
    }
    EnsureResumeResult {
        ok: true,
        changed: true,
        reason: "inserted_resume_arg".into(),
    }
}

/// Observation view for isolated-command resolution (JS `obs`).
#[derive(Debug, Clone, Default)]
pub struct IsolatedObs {
    /// Member engine.
    pub engine: Option<String>,
    /// Member native session id.
    pub native_id: Option<String>,
    /// Terminal labels (`obs.g.labels`).
    pub labels: BTreeMap<String, String>,
    /// Terminal argv text (`obs.g.argv`).
    pub argv: String,
    /// Foreground argv text (`obs.g.fgArgv`).
    pub fg_argv: String,
}

/// JS `resolveIsolatedReviveCommand` result.
#[derive(Debug, Clone, PartialEq)]
pub struct IsolatedReviveCommand {
    /// Whether an isolated script was resolved.
    pub isolated: bool,
    /// Script path when isolated.
    pub script_path: Option<PathBuf>,
    /// Instance dir when isolated (label value otherwise, JS-shaped).
    pub instance_dir: Option<String>,
    /// Command to run (fallback verbatim when not isolated).
    pub cmd: Option<String>,
    /// Whether the persisted seat-env row supplied the instance.
    pub from_persisted_seat_env: bool,
}

fn patch_isolated_script_resume_arg(
    script_path: &Path,
    obs: &IsolatedObs,
    seat_env: Option<&SeatEnv>,
) {
    let native_id = obs
        .native_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| seat_env.and_then(|s| clean_opt_str(Some(&s.native_id))));
    let engine = obs
        .engine
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| seat_env.and_then(|s| clean_opt_str(Some(&s.engine))));
    if let (Some(engine), Some(native)) = (engine, native_id) {
        let _ = ensure_isolated_script_has_resume_arg(script_path, Some(&engine), Some(&native));
    }
}

fn clean_opt_str(v: Option<&str>) -> Option<String> {
    seat_env::clean_text(v)
}

/// JS `resolveIsolatedReviveCommand(obs, fallbackCmd, seatEnv)`:
/// label instance dir → argv `run-session.sh` → persisted seat-env
/// (strict engine+native match). Hits patch the script's resume arg
/// first (failure never blocks).
pub fn resolve_isolated_revive_command(
    obs: &IsolatedObs,
    fallback_cmd: Option<String>,
    seat_env: Option<&SeatEnv>,
) -> IsolatedReviveCommand {
    let inst_dir_label = obs
        .labels
        .get("agent_panel.instance_dir")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !inst_dir_label.is_empty() {
        let script_path = PathBuf::from(&inst_dir_label).join("run-session.sh");
        if script_path.exists() {
            patch_isolated_script_resume_arg(&script_path, obs, seat_env);
            return IsolatedReviveCommand {
                isolated: true,
                script_path: Some(script_path.clone()),
                instance_dir: Some(inst_dir_label.clone()),
                cmd: Some(format!(
                    "bash {}",
                    shell_single_quote(&script_path.to_string_lossy())
                )),
                from_persisted_seat_env: false,
            };
        }
    }
    let haystack = format!("{} {}", obs.argv, obs.fg_argv);
    if let Ok(re) = Regex::new(r#"(/[^\s'"]+run-session\.sh)\b"#)
        && let Some(m) = re.captures(&haystack).and_then(|c| c.get(1))
        && Path::new(m.as_str()).exists()
    {
        let script_path = PathBuf::from(m.as_str());
        patch_isolated_script_resume_arg(&script_path, obs, seat_env);
        let instance_dir = script_path
            .parent()
            .map(|p| p.to_string_lossy().to_string());
        return IsolatedReviveCommand {
            isolated: true,
            script_path: Some(script_path.clone()),
            instance_dir,
            cmd: Some(format!("bash {}", shell_single_quote(m.as_str()))),
            from_persisted_seat_env: false,
        };
    }
    if let Some(env) = seat_env
        && env.engine == obs.engine.clone().unwrap_or_default()
        && env.native_id == obs.native_id.clone().unwrap_or_default()
        && let Some(dir) = env.instance_dir.as_ref().filter(|d| !d.trim().is_empty())
    {
        let dir = dir.trim().to_string();
        let script_path = PathBuf::from(&dir).join("run-session.sh");
        if script_path.exists() {
            patch_isolated_script_resume_arg(&script_path, obs, seat_env);
            return IsolatedReviveCommand {
                isolated: true,
                script_path: Some(script_path.clone()),
                instance_dir: Some(dir),
                cmd: Some(format!(
                    "bash {}",
                    shell_single_quote(&script_path.to_string_lossy())
                )),
                from_persisted_seat_env: true,
            };
        }
    }
    IsolatedReviveCommand {
        isolated: false,
        script_path: None,
        instance_dir: if inst_dir_label.is_empty() {
            None
        } else {
            Some(inst_dir_label)
        },
        cmd: fallback_cmd,
        from_persisted_seat_env: false,
    }
}

/// JS `buildPreservedLabelArgs(inherit, origLabels)`: herdr/ovis
/// layout labels from `inherit`, all `agent_panel.*` +
/// `codinghub.agy_home` from both maps, `codinghub.lifecycle` only
/// from the original terminal labels; framed by `herdr.seen=0` …
/// `codinghub.keep=1`.
pub fn build_preserved_labels(
    inherit: Option<&BTreeMap<String, String>>,
    orig_labels: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    if let Some(inherit) = inherit {
        for k in ["herdr.space", "herdr.tab", "ovis.tab", "ovis.workspace"] {
            if let Some(v) = inherit.get(k)
                && !v.is_empty()
            {
                merged.insert(k.to_string(), v.clone());
            }
        }
        for (k, v) in inherit {
            if (k.starts_with("agent_panel.") || k == "codinghub.agy_home") && !v.is_empty() {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in orig_labels {
        if (k.starts_with("agent_panel.")
            || k == "codinghub.lifecycle"
            || k == "codinghub.agy_home")
            && !v.is_empty()
        {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged.insert("herdr.seen".to_string(), "0".to_string());
    merged.insert("codinghub.keep".to_string(), "1".to_string());
    merged
}

pub fn build_preserved_label_args(
    inherit: Option<&BTreeMap<String, String>>,
    orig_labels: &BTreeMap<String, String>,
) -> Vec<String> {
    let merged = build_preserved_labels(inherit, orig_labels);
    let mut args = vec!["--label".to_string(), "herdr.seen=0".to_string()];
    for (k, v) in &merged {
        if k == "herdr.seen" || k == "codinghub.keep" {
            continue;
        }
        args.push("--label".to_string());
        args.push(format!("{k}={v}"));
    }
    args.push("--label".to_string());
    args.push("codinghub.keep=1".to_string());
    args
}

// ---------------------------------------------------------------------------
// sendShellCommandClean (+ PTY reset default)
// ---------------------------------------------------------------------------

/// JS `SHELL_PTY_RESET_PRINTF` (pure-ASCII printf form).
pub const SHELL_PTY_RESET_PRINTF: &str = "\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h";
/// JS `SHELL_PTY_RESET_SEQ` (real ESC bytes, default PTY write path).
pub const SHELL_PTY_RESET_SEQ: &str = "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[=0;1u\x1b[<99u\x1b[>4;0m\x1b[?1049l\x1b[?25h";

/// JS `wrapShellResetCommand(cmd)`.
pub fn wrap_shell_reset_command(cmd: &str) -> String {
    format!(" printf '{SHELL_PTY_RESET_PRINTF}' ; printf '\\033[2J\\033[H' ; {cmd}")
}

/// Injectable PTY reset (JS rotate.mjs `resetShellPty` deps seam).
pub type ResetPtyFn = Arc<dyn Fn(i64) + Send + Sync>;
/// Injectable `hc keys` sender (JS `clearTerminalDraft`/`postResumeKeys`).
pub type SendKeysFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// Injectable sleep (JS `Atomics.wait`); tests pass an instant fn.
pub type SleepFn = Arc<dyn Fn(i64) + Send + Sync>;

/// Default PTY reset (JS `resetShellPty` default path, fail-silent):
/// no-op under the `HC_BIN` test harness; otherwise writes the reset
/// sequence only when `/proc/<pid>/fd/1` is a real PTY, then SIGINTs
/// the shell pid (never the process itself, never pids <= 1) and
/// settles for 120ms (`ROTATE_PTY_SETTLE_MS` overrides). A failed
/// PTY write short-circuits everything: no signal, no settle —
/// exactly like the JS try/catch around write+signal+sleep.
pub fn default_reset_shell_pty(pid: i64, proc_root: &Path, env: &HashMap<String, String>) {
    if pid <= 1 || pid == std::process::id() as i64 {
        return;
    }
    if env.contains_key("HC_BIN") {
        return;
    }
    let write_disabled = env.get("ROTATE_DISABLE_PTY_WRITE").map(String::as_str) == Some("1");
    if !write_disabled {
        let fd1_link = proc_root.join(pid.to_string()).join("fd").join("1");
        let Ok(target) = std::fs::read_link(&fd1_link) else {
            return;
        };
        let target_s = target.to_string_lossy();
        let is_pty = Regex::new(r"^/dev/(pts/\d+|tty|console)")
            .map(|re| re.is_match(&target_s))
            .unwrap_or(false);
        if !is_pty {
            return;
        }
        if std::fs::write(&fd1_link, SHELL_PTY_RESET_SEQ.as_bytes()).is_err() {
            return;
        }
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGINT);
    }
    let settle_ms: i64 = env
        .get("ROTATE_PTY_SETTLE_MS")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map(|v| v.max(0))
        .unwrap_or(120);
    if settle_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(settle_ms as u64));
    }
}

/// Options for [`send_shell_command_clean`] (JS `opts`).
#[derive(Clone, Default)]
pub struct SendShellOptions {
    /// Terminal-resident shell pid for the PTY reset.
    pub shell_pid: Option<i64>,
    /// Skip the draft-clearing `ctrl+c` (JS `opts.skipKeys`).
    pub skip_keys: Option<bool>,
    /// Environment map (`HC_BIN` harness detection).
    pub env: Option<HashMap<String, String>>,
    /// Proc root for the default PTY reset.
    pub proc_root: Option<PathBuf>,
    /// Injected PTY reset (replaces the default entirely).
    pub reset_pty: Option<ResetPtyFn>,
    /// Injected keys sender (draft clear); absent = no keys call.
    pub send_keys: Option<SendKeysFn>,
    /// T855 (Erratum #3): fail-closed when terminal foreground state cannot
    /// be confirmed as an idle bare shell with no live agent process.
    pub require_no_live_agent: bool,
}

enum PaneAgentCheck { IdleShell, Dead, LiveAgent(String), Uncertain(String) }

fn is_idle_bare_shell_argv(fg_argv: &[String]) -> bool {
    let joined = fg_argv.join(" ");
    if joined.trim().is_empty() || seat_env::is_engine_argv(&joined) || !seat_env::is_idle_shell(&joined) {
        return false;
    }
    let mut toks = joined.split_whitespace();
    let Some(first) = toks.next() else { return false };
    let base = first.rsplit('/').next().unwrap_or(first).trim_start_matches('-');
    matches!(base, "sh" | "bash" | "zsh" | "fish")
        && toks.all(|t| t.starts_with('-') && !matches!(t, "-c" | "-lc" | "-cl"))
}

fn check_shell_children(shell_pid: Option<i64>, addr: &str, proc_root: &Path) -> PaneAgentCheck {
    let Some(shell_pid) = shell_pid.filter(|&p| p > 0) else { return PaneAgentCheck::IdleShell };
    if proc_root.exists() {
        let Ok(entries) = std::fs::read_dir(proc_root) else {
            return PaneAgentCheck::Uncertain(format!("无法读取 proc 目录确认窗格 {addr} 无子进程，拒绝发送"));
        };
        if proc_root.join(shell_pid.to_string()).join("stat").exists() {
            for ent in entries.flatten() {
                let Ok(pid) = ent.file_name().to_string_lossy().parse::<i64>() else { continue };
                if pid == shell_pid { continue; }
                let Ok(raw) = std::fs::read_to_string(ent.path().join("stat")) else { continue };
                let Some(c) = raw.rfind(')') else { continue };
                let mut f = raw[c + 1..].split_ascii_whitespace();
                let st = f.next().and_then(|s| s.chars().next()).unwrap_or('?');
                let ppid = f.next().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                if ppid == shell_pid && !matches!(st, 'Z' | 'X' | 'x') {
                    return PaneAgentCheck::LiveAgent(format!("窗格 {addr} shell(pid={shell_pid}) 存在活跃子进程(pid={pid})，拒绝发送"));
                }
            }
        }
    }
    PaneAgentCheck::IdleShell
}

fn inspect_obs_agent_state(obs: Option<&TerminalObservation>, addr: &str, proc_root: &Path) -> PaneAgentCheck {
    let Some(g) = obs else { return PaneAgentCheck::Uncertain(format!("无法确认窗格 {addr} 前台状态（无观测），拒绝发送")) };
    if g.not_found { return PaneAgentCheck::Dead; }
    if g.error { return PaneAgentCheck::Uncertain(format!("无法确认窗格 {addr} 前台状态（读取失败），拒绝发送")); }
    if !matches!(g.state.as_deref(), Some("live" | "running" | "idle")) { return PaneAgentCheck::Dead; }
    if g.status_app.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        return PaneAgentCheck::LiveAgent(format!("窗格 {addr} 存在活跃 agent 状态，拒绝发送"));
    }
    if g.fg_argv.is_empty() { return PaneAgentCheck::Uncertain(format!("窗格 {addr} 缺少前台进程信息，拒绝发送")); }
    let fg = g.fg_argv.join(" ");
    if seat_env::is_engine_argv(&fg) || !is_idle_bare_shell_argv(&g.fg_argv) {
        return PaneAgentCheck::LiveAgent(format!("窗格 {addr} 前台非空闲 shell（{}），拒绝发送", slice_chars(&fg, 40)));
    }
    check_shell_children(g.fg_pid.or(g.pid), addr, proc_root)
}

fn own_pane_guard_outcome(check: PaneAgentCheck, role: &str, term: &str, ctx: &HealContext) -> Option<HealOutcome> {
    match check {
        PaneAgentCheck::LiveAgent(detail) => {
            ctx.log(&format!("{role} 已在线，跳过复活"), &detail);
            Some(HealOutcome { ok: false, reason: "already_live".into(), detail, term: Some(term.to_string()) })
        }
        PaneAgentCheck::Uncertain(detail) => {
            ctx.log(&format!("{role} 窗格状态不明确，拒绝复活"), &detail);
            Some(HealOutcome { ok: false, reason: "uncertain_pane".into(), detail, term: None })
        }
        PaneAgentCheck::IdleShell | PaneAgentCheck::Dead => None,
    }
}

fn probe_fresh_own_pane(ctx: &HealContext, term: &str) -> PaneAgentCheck {
    let to_obs = |snap: &crate::traits::TerminalSnapshot| -> TerminalObservation {
        let mut o = crate::watchdog::observation_from_snapshot(Some(snap));
        if o.state.is_none() { o.state = Some(if snap.live { "live" } else { "dead" }.to_string()); }
        o
    };
    let find_in = |list: &[crate::traits::TerminalSnapshot]| -> Option<crate::traits::TerminalSnapshot> {
        list.iter().find(|s| s.hc_term == term || s.address.as_deref() == Some(term) || s.name.as_deref() == Some(term)).cloned()
    };
    match ctx.terminal_io.get_terminal(term) {
        Ok(Some(snap)) => inspect_obs_agent_state(Some(&to_obs(&snap)), term, &ctx.proc_root),
        Ok(None) => match ctx.terminal_io.list_terminals(&ctx.root) {
            Ok(list) => find_in(&list).map_or(PaneAgentCheck::Dead, |s| inspect_obs_agent_state(Some(&to_obs(&s)), term, &ctx.proc_root)),
            Err(e) => PaneAgentCheck::Uncertain(format!("无法读取终端列表确认 {term} 状态（{}）", e.message)),
        },
        Err(e) => match ctx.terminal_io.list_terminals(&ctx.root) {
            Ok(list) => find_in(&list).map_or_else(
                || PaneAgentCheck::Uncertain(format!("无法确认窗格 {term} 状态（{}）", e.message)),
                |s| inspect_obs_agent_state(Some(&to_obs(&s)), term, &ctx.proc_root),
            ),
            Err(e2) => PaneAgentCheck::Uncertain(format!("无法确认窗格 {term} 状态（{}）", e2.message)),
        },
    }
}

/// T855/C1680 (Erratum #3): confirm pane has NO live agent before PTY reset / launch command.
pub fn confirm_pane_has_no_live_agent(addr: &str, terminal_io: &dyn TerminalIo, proc_root: &Path, fail_closed_on_missing: bool) -> Result<(), String> {
    let snap = match terminal_io.get_terminal(addr) {
        Ok(Some(s)) => s,
        Ok(None) => return if fail_closed_on_missing { Err(format!("无法确认窗格 {addr} 前台状态（无快照），拒绝发送")) } else { Ok(()) },
        Err(e) => return Err(format!("无法确认窗格 {addr} 前台状态（{}），拒绝发送", e.message)),
    };
    let mut obs = crate::watchdog::observation_from_snapshot(Some(&snap));
    if obs.state.is_none() { obs.state = Some(if snap.live { "live" } else { "dead" }.to_string()); }
    match inspect_obs_agent_state(Some(&obs), addr, proc_root) {
        PaneAgentCheck::IdleShell => Ok(()),
        PaneAgentCheck::Dead => Err(format!("窗格 {addr} 非存活态，拒绝发送")),
        PaneAgentCheck::LiveAgent(msg) | PaneAgentCheck::Uncertain(msg) => Err(msg),
    }
}

/// Outcome of a shell-command send (JS `hc(...)` result subset).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSendResult {
    /// Child status (`0` on success).
    pub status: i32,
    /// Captured stdout.
    pub out: String,
    /// Captured stderr / error text.
    pub err: String,
}

/// JS `sendShellCommandClean(addr, cmd, timeoutMs, opts)`: optional
/// PTY reset of the resident shell, draft clear (`hc keys ctrl+c`)
/// unless skipped/`HC_BIN`, then the reset-wrapped command write
/// through [`TerminalIo::write_terminal`] (JS `hc send`). The
/// leading-space rule (keep the command out of shell history) is
/// preserved.
pub fn send_shell_command_clean(
    addr: &str,
    cmd: &str,
    terminal_io: &dyn TerminalIo,
    opts: &SendShellOptions,
) -> ShellSendResult {
    let proc_root = opts.proc_root.as_deref().unwrap_or(Path::new("/proc"));
    if let Err(reason) = confirm_pane_has_no_live_agent(
        addr,
        terminal_io,
        proc_root,
        opts.require_no_live_agent,
    ) {
        return ShellSendResult {
            status: 1,
            out: String::new(),
            err: reason,
        };
    }
    let env = opts
        .env
        .clone()
        .unwrap_or_else(crate::test_guard::process_env);
    if let Some(pid) = opts.shell_pid {
        match &opts.reset_pty {
            Some(reset) => reset(pid),
            None => default_reset_shell_pty(pid, proc_root, &env),
        }
    }
    let skip_keys = opts.skip_keys.unwrap_or_else(|| env.contains_key("HC_BIN"));
    if !skip_keys {
        // Draft-clear `ctrl+c` always precedes the command write:
        // through the injected keys seam when given, otherwise
        // directly through the terminal gateway (JS `hc keys`).
        match &opts.send_keys {
            Some(keys) => keys(addr, "ctrl+c"),
            None => {
                let _ = terminal_io.send_keys(addr, "ctrl+c");
            }
        }
    }
    let text = wrap_shell_reset_command(&format!(" {}", cmd.trim_start()));
    match terminal_io.write_terminal(addr, &text) {
        Ok(()) => ShellSendResult {
            status: 0,
            out: String::new(),
            err: String::new(),
        },
        Err(e) => ShellSendResult {
            status: e.exit_code.max(1),
            out: String::new(),
            err: e.message.clone(),
        },
    }
}

// ---------------------------------------------------------------------------
// needsHeal
// ---------------------------------------------------------------------------

/// Options for [`needs_heal`] (JS `opts`).
#[derive(Clone, Default)]
pub struct NeedsHealOptions {
    /// Environment map (`None` = process env).
    pub env: Option<HashMap<String, String>>,
    /// Pre-fetched core seat state (JS `opts.coreSeatState`).
    pub core_seat_state: Option<Value>,
    /// Rotate settings for the lifecycle probe.
    pub rotate_settings: Option<RotateSettings>,
    /// Clock override (ms) for the lifecycle probe.
    pub now_ms: Option<i64>,
    /// Proc root override for the lifecycle probe.
    pub proc_root: Option<PathBuf>,
}

pub fn bare_shell_proc_age_ms(obs: &ReviveMemberObs, proc_root: &Path) -> Option<u64> {
    let eng = obs.member.engine.as_deref().map(str::trim).unwrap_or("");
    if obs.member.position.eq_ignore_ascii_case("human") || obs.member.name.eq_ignore_ascii_case("human") || eng.is_empty() || matches!(eng, "—" | "-" | "?") { return None; }
    let (sp, fp) = (obs.g.pid.filter(|&p| p > 0).map(|p| p as u32), obs.g.fg_pid.or(obs.g.pid).filter(|&p| p > 0).map(|p| p as u32)?);
    let uptime: f64 = std::fs::read_to_string(proc_root.join("uptime")).ok()?.split_ascii_whitespace().next()?.parse().ok()?;
    let stat = |pid: u32| -> Option<(String, char, u32, u64)> {
        let raw = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
        let (o, c) = (raw.find('(')?, raw.rfind(')')?);
        let mut f = raw[c + 1..].split_ascii_whitespace();
        Some((raw[o + 1..c].to_string(), f.next()?.chars().next()?, f.next()?.parse().ok()?, f.nth(17)?.parse().ok()?))
    };
    let (comm, st, _, fp_ticks) = stat(fp)?;
    if matches!(st, 'Z' | 'X' | 'x') { return None; }
    let cmd: Vec<String> = std::fs::read(proc_root.join(fp.to_string()).join("cmdline")).ok()
        .map(|b| b.split(|&x| x == 0).filter(|s| !s.is_empty()).map(|s| String::from_utf8_lossy(s).into_owned()).collect()).unwrap_or_default();
    let argv = if cmd.is_empty() { obs.g.fg_argv.as_slice() } else { cmd.as_slice() };
    let sh = comm.trim_start_matches('-').to_ascii_lowercase();
    if !matches!(sh.as_str(), "bash" | "zsh" | "sh" | "fish" | "dash" | "ash" | "ksh" | "tcsh" | "csh")
        || argv.iter().skip(1).filter(|t| !t.is_empty()).any(|t| !t.starts_with('-') || matches!(t.as_str(), "-c" | "-lc" | "-cl" | "--command") || (!t.starts_with("--") && t[1..].chars().all(|c| c.is_ascii_alphabetic()) && t[1..].contains('c')))
    { return None; }
    for ent in std::fs::read_dir(proc_root).ok()?.flatten() {
        let Ok(pid) = ent.file_name().to_string_lossy().parse::<u32>() else { continue };
        if let Some((_, cst, ppid, _)) = stat(pid) && !matches!(cst, 'Z' | 'X' | 'x') && (ppid == fp || sp.is_some_and(|s| s != fp && ppid == s && pid != fp)) { return None; }
    }
    let ticks = sp.and_then(stat).map(|x| x.3).unwrap_or(fp_ticks);
    Some(((uptime - (ticks as f64) / 100.0).max(0.0) * 1000.0) as u64)
}

/// JS `needsHeal(obs, root, opts)`.
pub fn needs_heal(obs: &ReviveMemberObs, root: Option<&Path>, opts: &NeedsHealOptions) -> bool {
    if roster::is_member_paused(root, &obs.member) {
        return false;
    }
    let env = opts
        .env
        .clone()
        .unwrap_or_else(crate::test_guard::process_env);
    // rotating seats belong to the watchdog takeover branch; a plain
    // crash-heal must yield (rotating_blocked does NOT block here).
    if let Some(root) = root
        && !obs.g.error
    {
        let settings = effective_rotate_settings(opts.rotate_settings.as_ref(), &env);
        let state = member_lifecycle_state_with(
            Some(root),
            Some(obs.role()),
            &obs.g.labels,
            &settings,
            opts.now_ms.unwrap_or_else(traits::now_ms),
            opts.proc_root.as_deref().unwrap_or(Path::new("/proc")),
        );
        if state.as_deref() == Some("rotating") {
            return false;
        }
    }
    let core = opts
        .core_seat_state
        .as_ref()
        .or(obs.core_seat_state.as_ref())
        .filter(|v| v.is_object());
    if revive_core_state_mode(&env) == "core" {
        if let Some(core) = core {
            let state = core.get("state").and_then(Value::as_str);
            if state == Some("offline") || core.get("terminalLive") == Some(&Value::Bool(false)) {
                return true;
            }
            if core.get("probeTier").and_then(Value::as_str) != Some("degraded")
                && state != Some("unknown")
                && core.get("terminalLive") == Some(&Value::Bool(true))
                && matches!(
                    state,
                    Some("working" | "idle" | "done" | "blocked" | "error")
                )
            {
                return false;
            }
        }
    }
    if obs.g.error || obs.g.state.as_deref() != Some("live") {
        return true;
    }
    let proc_root = opts.proc_root.as_deref().unwrap_or(Path::new("/proc"));
    let now_ms = opts.now_ms.unwrap_or_else(traits::now_ms);
    if core.is_none() && let Some(age_ms) = bare_shell_proc_age_ms(obs, proc_root) {
        return age_ms >= 30_000;
    }
    if !obs.g.status_present {
        if !seat_env::is_engine_argv(&obs.g.fg_argv.join(" ")) {
            return true;
        }
    }
    revive_probe::observe_online_seat_presence(obs, root, &env, proc_root, now_ms);
    false
}

// ---------------------------------------------------------------------------
// acquireReviveLock
// ---------------------------------------------------------------------------

/// Handle for the atomic revive directory lock
/// (JS `acquireReviveLock` return `{acquired, holderPid?, renew, release}`).
#[derive(Debug)]
pub struct ReviveLock {
    /// Whether the lock was acquired.
    pub acquired: bool,
    /// Holder pid when refused (`null` when unknown).
    pub holder_pid: Option<i64>,
    lock_dir: Option<PathBuf>,
    owner_file: Option<PathBuf>,
    pid: i64,
    /// Per-acquisition random ownership token written to `owner.json`;
    /// `renew`/`release`/`Drop` act only while the on-disk token (and
    /// pid) still match this handle, so a taken-over lock is never
    /// renewed or deleted by its previous holder — including another
    /// thread of the same process, which shares the pid.
    token: Option<String>,
    /// `/proc/<pid>/stat` field-22 start time recorded at acquisition
    /// (PID-reuse guard; `None` when unreadable).
    start_time: Option<String>,
    released: bool,
}

/// Reads and parses a revive-lock `owner.json`.
fn read_lock_owner(owner_file: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(owner_file).ok()?;
    serde_json::from_str(&text).ok()
}

/// Recorded `startTime` (string or number form) of a lock owner.
fn lock_owner_start_time(owner: &Value) -> Option<String> {
    match owner.get("startTime") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Process start time (field 22 of `/proc/<pid>/stat`, clock ticks
/// since boot) as a decimal string; mirrors
/// `crate::rotate::lock::proc_start_time`.
fn proc_start_time(pid: i64, proc_root: &Path) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let rp = stat.rfind(')')?;
    let fields: Vec<&str> = stat[rp + 2..].split_whitespace().collect();
    // After comm, tokens start at field 3 (`state`); starttime is
    // field 22 overall -> index 19 here.
    fields.get(19).map(|s| s.trim().to_string())
}

impl ReviveLock {
    /// Whether the on-disk `owner.json` still names this handle as the
    /// owner (pid **and** per-acquisition token must match). A lock
    /// without the token this handle wrote (taken over, or legacy) is
    /// never touched.
    fn still_owns(&self) -> bool {
        let Some(owner_file) = &self.owner_file else {
            return false;
        };
        let Some(cur) = read_lock_owner(owner_file) else {
            return false;
        };
        if cur.get("pid").and_then(Value::as_i64) != Some(self.pid) {
            return false;
        }
        match (&self.token, cur.get("token").and_then(Value::as_str)) {
            (Some(mine), Some(theirs)) => mine == theirs,
            (None, _) => true,
            (Some(_), None) => false,
        }
    }

    /// JS `renew()`: rewrite `owner.json` only while we still own it
    /// (pid and token must still match — a previous holder whose lock
    /// was taken over must not resurrect its ownership).
    pub fn renew(&self) {
        if !self.acquired || self.released {
            return;
        }
        let (Some(owner), Some(lock_dir)) = (&self.owner_file, &self.lock_dir) else {
            return;
        };
        if self.still_owns()
            && let Some(token) = &self.token
        {
            write_owner_atomic(
                lock_dir,
                owner,
                self.pid,
                traits::now_ms(),
                token,
                self.start_time.as_deref(),
            );
        }
    }
    /// JS `release()`: remove the lock directory (idempotent), but
    /// only while the on-disk owner is still this handle — after a
    /// takeover the new holder's lock directory is left untouched.
    pub fn release(&mut self) {
        if self.acquired && self.still_owns()
            && let Some(dir) = &self.lock_dir
        {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.released = true;
    }
    /// RPC owner record (JS `{pid, ts}` in `owner.json`).
    pub fn owner(&self) -> Option<ReviveLockOwner> {
        let text = std::fs::read_to_string(self.owner_file.as_ref()?).ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        Some(ReviveLockOwner {
            pid: v.get("pid").and_then(Value::as_i64).unwrap_or(0),
            ts: v.get("ts").and_then(Value::as_i64).unwrap_or(0),
            extra: Default::default(),
        })
    }
}

impl Drop for ReviveLock {
    fn drop(&mut self) {
        if !self.released && self.acquired {
            self.release();
        }
    }
}

fn write_owner_atomic(
    lock_dir: &Path,
    owner_file: &Path,
    pid: i64,
    ts: i64,
    token: &str,
    start_time: Option<&str>,
) -> bool {
    let tmp = lock_dir.join(format!(
        ".owner.json.tmp-{}-{}-{}",
        pid,
        ts,
        traits::random_hex(8)
    ));
    let mut owner = serde_json::json!({"pid": pid, "ts": ts, "token": token});
    if let Some(start_time) = start_time.filter(|s| !s.trim().is_empty()) {
        owner["startTime"] = Value::String(start_time.trim().to_string());
    }
    let body = owner.to_string();
    if std::fs::write(&tmp, body).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    if std::fs::rename(&tmp, owner_file).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

/// JS `isPidAlive(pid, procRoot)` (engines.mjs): `/proc/<pid>/stat`
/// state char, zombie/dead excluded; ENOENT-class -> false, other
/// read errors fall back to directory existence.
pub fn is_pid_alive(pid: i64, proc_root: &Path) -> bool {
    if pid <= 0 {
        return false;
    }
    let pdir = proc_root.join(pid.to_string());
    match std::fs::read_to_string(pdir.join("stat")) {
        Ok(stat) => {
            let Some(rp) = stat.rfind(')') else {
                return false;
            };
            let ch = stat[rp + 2..].chars().next();
            matches!(ch, Some(c) if c != 'Z' && c != 'X' && c != 'x')
        }
        Err(e) => {
            use std::io::ErrorKind;
            match e.kind() {
                ErrorKind::NotFound => false,
                _ => pdir.exists(),
            }
        }
    }
}

/// JS `acquireReviveLock(root, role, staleMs = 180_000)` with the JS
/// wall clock / own pid / real `/proc`. Missing root or role yields
/// an immediately-acquired no-op lock, exactly like JS. The lock
/// directory is `<root>/work/status/.revive-<role>.lock` when that
/// status dir exists, else `<root>/work/runtime/...`.
pub fn acquire_revive_lock(root: Option<&Path>, role: Option<&str>, stale_ms: i64) -> ReviveLock {
    acquire_revive_lock_with(
        root,
        role,
        stale_ms,
        traits::now_ms(),
        std::process::id() as i64,
        Path::new("/proc"),
    )
}

/// [`acquire_revive_lock`] with injectable clock/pid/proc root (tests
/// drive stale takeover against a fake proc tree).
pub fn acquire_revive_lock_with(
    root: Option<&Path>,
    role: Option<&str>,
    stale_ms: i64,
    now_ms: i64,
    pid: i64,
    proc_root: &Path,
) -> ReviveLock {
    let (Some(root), Some(role)) = (root, role.filter(|r| !r.is_empty())) else {
        return ReviveLock {
            acquired: true,
            holder_pid: None,
            lock_dir: None,
            owner_file: None,
            pid,
            token: None,
            start_time: None,
            released: false,
        };
    };
    let status_dir = {
        let s = root.join("work").join("status");
        if s.exists() {
            s
        } else {
            root.join("work").join("runtime")
        }
    };
    let _ = std::fs::create_dir_all(&status_dir);
    let lock_dir = status_dir.join(format!(".revive-{role}.lock"));
    let owner_file = lock_dir.join("owner.json");
    // Per-acquisition identity: every successful acquire stamps a
    // fresh random token (plus the acquirer's proc start time), so
    // ownership checks never rely on pid alone — another thread of
    // this same process shares the pid but never the token.
    let token = traits::random_hex(32);
    let start_time = proc_start_time(pid, proc_root);
    let try_create = |lock_dir: &Path, owner_file: &Path| -> bool {
        if std::fs::create_dir(lock_dir).is_err() {
            return false;
        }
        write_owner_atomic(
            lock_dir,
            owner_file,
            pid,
            now_ms,
            &token,
            start_time.as_deref(),
        )
    };
    // Inspect the incumbent owner. The winner of a create race writes
    // `owner.json` a moment after creating the directory, so poll
    // briefly for it to appear before treating the lock as broken —
    // otherwise two racing acquirers could both "recover" the lock.
    let inspect_incumbent = |owner_file: &Path| -> Option<Value> {
        for _ in 0..25 {
            if let Some(owner) = read_lock_owner(owner_file) {
                return Some(owner);
            }
            if !lock_dir.exists() {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        read_lock_owner(owner_file)
    };
    for _attempt in 0..3 {
        if try_create(&lock_dir, &owner_file) {
            return ReviveLock {
                acquired: true,
                holder_pid: None,
                lock_dir: Some(lock_dir),
                owner_file: Some(owner_file),
                pid,
                token: Some(token.clone()),
                start_time: start_time.clone(),
                released: false,
            };
        }
        // Alive + fresh incumbent -> refuse, whoever holds it. In
        // particular `holder == pid` (another thread/call of this
        // same process) is still a live owner and must not be
        // stolen. The one exception is proven PID reuse: the owner
        // recorded a `startTime` and the live process with that pid
        // now reports a different one, so the recorded holder is
        // gone even though *a* process has the pid. When either
        // start time is unreadable, fall back to the ts/aliveness
        // verdict alone.
        let mut refused: Option<Option<i64>> = None;
        if let Some(owner) = inspect_incumbent(&owner_file) {
            let holder = owner.get("pid").and_then(Value::as_i64).filter(|p| *p != 0);
            let alive = holder.is_some_and(|p| is_pid_alive(p, proc_root));
            let ts = owner.get("ts").and_then(Value::as_i64);
            let fresh = ts.is_some_and(|t| t != 0 && now_ms - t < stale_ms);
            let pid_reused = match (
                lock_owner_start_time(&owner),
                holder.and_then(|p| proc_start_time(p, proc_root)),
            ) {
                (Some(recorded), Some(current)) => recorded != current,
                _ => false,
            };
            if alive && fresh && !pid_reused {
                refused = Some(holder);
            }
        }
        if let Some(holder) = refused {
            return ReviveLock {
                acquired: false,
                holder_pid: holder,
                lock_dir: Some(lock_dir),
                owner_file: Some(owner_file),
                pid,
                token: None,
                start_time: None,
                released: true, // never remove someone else's lock on drop
            };
        }
        // Broken/expired/reused lock: clear and retry (JS); the loop
        // re-inspects if a racer wins the recreated directory first.
        let _ = std::fs::remove_dir_all(&lock_dir);
    }
    ReviveLock {
        acquired: false,
        holder_pid: None,
        lock_dir: Some(lock_dir),
        owner_file: Some(owner_file),
        pid,
        token: None,
        start_time: None,
        released: true,
    }
}

// ---------------------------------------------------------------------------
// updateRosterHcTerm
// ---------------------------------------------------------------------------

/// JS `updateRosterHcTerm(root, role, oldTerm, newTerm, onLog)`:
/// thin wrapper over `updateRosterMember(..., {hcTerm})` with the JS
/// log lines for missed/failed/successful writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RosterWriteOutcome { Ok, CasConflict, Failed }

fn update_roster_hc_term_detailed(root: &Path, role: &str, old_term: Option<&str>, new_term: &str, env: &HashMap<String, String>, on_log: &dyn Fn(&str, &str)) -> RosterWriteOutcome {
    let exp_hc = old_term.map(str::trim).filter(|s| !s.is_empty() && !matches!(*s, "—" | "-")).map(str::to_string);
    let patch = RosterMemberPatch {
        hc_term: Some(new_term.to_string()),
        expected_hc_term: Some(exp_hc),
        ..Default::default()
    };
    match roster::update_roster_member_with_env(root, role, &patch, |_, _| {}, env) {
        Ok(res) => {
            if !res.ok {
                let err = res.error.clone().unwrap_or_default();
                if !res.matched && err.contains("未找到非注释") {
                    on_log(
                        &format!("{role} roster 回写未命中"),
                        &format!("未找到非注释 {role} 行"),
                    );
                    return RosterWriteOutcome::Failed;
                }
                if err.starts_with(roster::ROSTER_CAS_CONFLICT_PREFIX) {
                    on_log(&format!("{role} roster 回写让路"), &err);
                    return RosterWriteOutcome::CasConflict;
                }
                on_log(
                    &format!("{role} roster 回写失败"),
                    if err.is_empty() { "回写失败" } else { &err },
                );
                return RosterWriteOutcome::Failed;
            }
            on_log(
                &format!("{role} roster 映射回写"),
                &format!("hcTerm {} → {new_term}", old_term.unwrap_or("")),
            );
            RosterWriteOutcome::Ok
        }
        Err(e) => {
            on_log(&format!("{role} roster 回写失败"), &e.to_string());
            RosterWriteOutcome::Failed
        }
    }
}

pub fn update_roster_hc_term(
    root: &Path,
    role: &str,
    old_term: Option<&str>,
    new_term: &str,
    env: &HashMap<String, String>,
    on_log: &dyn Fn(&str, &str),
) -> bool {
    update_roster_hc_term_detailed(root, role, old_term, new_term, env, on_log) == RosterWriteOutcome::Ok
}

// ---------------------------------------------------------------------------
// waitForEngineReady
// ---------------------------------------------------------------------------

/// JS `waitForEngineReady` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitReadyResult {
    /// Whether the engine became ready.
    pub ready: bool,
    /// Whether the engine kind skips waiting entirely.
    pub skipped: bool,
    /// Last observed status (`status || 'dead'` on instant failure).
    pub status: Option<String>,
    /// Whether the wait hit its upper bound.
    pub timed_out: bool,
}

/// Options for [`wait_for_engine_ready`] (JS `opts`).
#[derive(Clone, Default)]
pub struct WaitReadyOptions {
    /// Observation provider (JS `opts.getFn`, default `hcGet`).
    pub get_terminal: Option<crate::seat_runtime::GetTerminalFn>,
    /// Terminal gateway fallback when no provider is injected.
    pub terminal_io: Option<Arc<dyn TerminalIo>>,
    /// Project root for the fallback listing.
    pub project_root: Option<PathBuf>,
    /// Injectable sleep (JS `opts.sleepFn`).
    pub sleep_ms: Option<SleepFn>,
    /// Upper bound override (JS `opts.maxMs` / `REVIVE_READY_MAX_MS`).
    pub max_ms: Option<i64>,
    /// Poll interval override (JS `opts.pollMs` / env).
    pub poll_ms: Option<i64>,
    /// Settle sleep after idle/done (JS `opts.settleMs` / env).
    pub settle_ms: Option<i64>,
    /// Environment map for the `REVIVE_READY_*` overrides.
    pub env: Option<HashMap<String, String>>,
}

fn env_number(env: &HashMap<String, String>, key: &str) -> Option<i64> {
    env.get(key)
        .and_then(|raw| crate::traits::js_parse_number_string(raw))
        .filter(|v| v.is_finite())
        .map(|v| v as i64)
}

fn sleep_for(sleep: &Option<SleepFn>, ms: i64) {
    if ms <= 0 {
        return;
    }
    match sleep {
        Some(f) => f(ms),
        None => std::thread::sleep(Duration::from_millis(ms as u64)),
    }
}

/// JS `waitForEngineReady(term, engine, opts)` (synchronous): non-
/// `herdrNative` engines skip; otherwise poll the observation until
/// idle/done (+settle), blocked/dead (instant fail), or timeout.
pub fn wait_for_engine_ready(term: &str, engine: &str, opts: &WaitReadyOptions) -> WaitReadyResult {
    let Some(spec) = seat_env::get_engine_spec(engine) else {
        return WaitReadyResult {
            ready: true,
            skipped: true,
            status: None,
            timed_out: false,
        };
    };
    if spec.kind.as_deref() != Some("herdrNative") {
        return WaitReadyResult {
            ready: true,
            skipped: true,
            status: None,
            timed_out: false,
        };
    }
    let env = opts
        .env
        .clone()
        .unwrap_or_else(crate::test_guard::process_env);
    let max_ms = opts
        .max_ms
        .or_else(|| env_number(&env, "REVIVE_READY_MAX_MS"))
        .unwrap_or(15_000);
    let poll_ms = opts
        .poll_ms
        .or_else(|| env_number(&env, "REVIVE_READY_POLL_MS"))
        .unwrap_or(400);
    let settle_ms = opts
        .settle_ms
        .or_else(|| env_number(&env, "REVIVE_READY_SETTLE_MS"))
        .unwrap_or(500);
    let get = |term: &str| -> Option<TerminalObservation> {
        if let Some(provider) = &opts.get_terminal {
            return provider(term);
        }
        let io = opts.terminal_io.as_ref()?;
        if let Ok(Some(snap)) = io.get_terminal(term) {
            let mut obs = crate::watchdog::observation_from_snapshot(Some(&snap));
            if obs.state.is_none() {
                obs.state = Some(if snap.live {
                    "live".to_string()
                } else {
                    "dead".to_string()
                });
            }
            return Some(obs);
        }
        let root = opts.project_root.as_deref().unwrap_or(Path::new(""));
        io.list_terminals(root).ok()?.into_iter().find_map(|s| {
            if s.hc_term == term
                || s.address.as_deref() == Some(term)
                || s.name.as_deref() == Some(term)
            {
                let mut obs = crate::watchdog::observation_from_snapshot(Some(&s));
                if obs.state.is_none() {
                    obs.state = Some(if s.live {
                        "live".to_string()
                    } else {
                        "dead".to_string()
                    });
                }
                Some(obs)
            } else {
                None
            }
        })
    };
    let started = std::time::Instant::now();
    loop {
        let g = get(term);
        let (error, state, status) = match &g {
            Some(g) => (g.error, g.state.clone(), g.status_state.clone()),
            None => (true, None, None),
        };
        if error || state.as_deref() != Some("live") || status.as_deref() == Some("blocked") {
            return WaitReadyResult {
                ready: false,
                skipped: false,
                status: Some(status.unwrap_or_else(|| "dead".to_string())),
                timed_out: false,
            };
        }
        if matches!(status.as_deref(), Some("idle" | "done")) {
            let st = status.expect("checked");
            sleep_for(&opts.sleep_ms, settle_ms);
            return WaitReadyResult {
                ready: true,
                skipped: false,
                status: Some(st),
                timed_out: false,
            };
        }
        if started.elapsed().as_millis() as i64 >= max_ms {
            return WaitReadyResult {
                ready: false,
                skipped: false,
                status: None,
                timed_out: true,
            };
        }
        sleep_for(&opts.sleep_ms, poll_ms);
    }
}

// ---------------------------------------------------------------------------
// Engine resume/native probes (engines.mjs subset over bundled catalog)
// ---------------------------------------------------------------------------

/// Probe context for native session checks (JS `opts` of
/// `nativeFileExists`/`nativeProcessAlive`).
#[derive(Debug, Clone, Default)]
pub struct NativeProbe {
    /// Isolated claude config dir candidate.
    pub claude_config_dir: Option<PathBuf>,
    /// Codex home candidate.
    pub codex_home: Option<String>,
    /// Kimi home candidate.
    pub kimi_home: Option<String>,
    /// Grok home candidate.
    pub grok_home: Option<String>,
    /// agy home candidate.
    pub agy_home: Option<String>,
    /// Member/roster home candidate.
    pub home: Option<String>,
    /// Host home for `~` expansion candidates.
    pub host_home: Option<PathBuf>,
    /// Proc root.
    pub proc_root: PathBuf,
}

/// Injectable native-file existence probe.
pub type NativeFileExistsFn = Arc<dyn Fn(&str, Option<&str>, &NativeProbe) -> bool + Send + Sync>;
/// Injectable native-process liveness probe.
pub type NativeProcessAliveFn = Arc<dyn Fn(&str, Option<&str>, &NativeProbe) -> bool + Send + Sync>;
/// Injectable native-session cwd resolver.
pub type NativeCwdFn = Arc<dyn Fn(&str, Option<&str>) -> Option<String> + Send + Sync>;

/// JS `piSessionIdFromFile`: `_uuid.jsonl` suffix, else first-line
/// `{type:"session", id}`.
fn pi_session_id_from_file(path: &Path) -> Option<String> {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string())?;
    if let Some(uuid) = name
        .strip_suffix(".jsonl")
        .and_then(|stem| stem.rsplit('_').next())
        && uuid.len() == 36
        && uuid
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-')
        && name.contains('_')
    {
        return Some(uuid.to_string());
    }
    let text = std::fs::read_to_string(path).ok()?;
    let first = text.lines().next()?;
    let head: &str = first.get(..first.len().min(4096)).unwrap_or(first);
    let obj: Value = serde_json::from_str(head.trim()).ok()?;
    if obj.get("type").and_then(Value::as_str) == Some("session")
        && let Some(id) = obj.get("id").and_then(Value::as_str)
        && !id.trim().is_empty()
    {
        return Some(id.trim().to_string());
    }
    None
}

/// JS `collectPiSessions`: one level down — jsonl files directly in
/// the sessions dir or in its immediate subdirectories.
fn collect_pi_sessions(sessions_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(sub) = std::fs::read_dir(&path) {
                for sub_entry in sub.flatten() {
                    let sub_path = sub_entry.path();
                    if sub_path.is_file()
                        && sub_path.extension().is_some_and(|e| e == "jsonl")
                    {
                        out.push(sub_path);
                    }
                }
            }
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
    out
}

/// JS `findKimiSessionDirs`: two levels under the sessions root,
/// second-level directory names containing the native id.
fn find_kimi_session_dirs(sessions_root: &Path, native_id: &str) -> Vec<PathBuf> {
    let mut hits = Vec::new();
    if native_id.is_empty() || native_id == "?" || native_id == "—" {
        return hits;
    }
    let Ok(wds) = std::fs::read_dir(sessions_root) else {
        return hits;
    };
    for wd in wds.flatten() {
        let wdir = wd.path();
        if !wdir.is_dir() {
            continue;
        }
        let Ok(sess) = std::fs::read_dir(&wdir) else {
            continue;
        };
        for sd in sess.flatten() {
            let sd_path = sd.path();
            if sd_path.is_dir()
                && sd.file_name().to_string_lossy().contains(native_id)
            {
                hits.push(sd_path);
            }
        }
    }
    hits
}

/// JS `readKimiIndexRows`: `(sessionId, sessionDir, workDir)` rows
/// from the first existing `session_index.jsonl` candidate.
fn kimi_index_rows(store: &Value, homes: &[PathBuf]) -> Vec<(String, String, Option<String>)> {
    let idx_default = store
        .get("indexFile")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            format!(
                "{}/session_index.jsonl",
                store
                    .get("homeDir")
                    .and_then(Value::as_str)
                    .unwrap_or("~/.kimi-code")
            )
        });
    // Probe homes first (isolated account homes are authoritative
    // for their sessions), then the real-home default.
    let mut candidates: Vec<PathBuf> = Vec::new();
    for home in homes {
        if let Some(p) = roster::expand_tilde(&idx_default, home) {
            let pb = PathBuf::from(p);
            if !candidates.contains(&pb) {
                candidates.push(pb);
            }
        }
    }
    if let Some(p) = roster::expand_tilde(
        &idx_default,
        &crate::test_guard::home_dir_path(None),
    ) {
        let pb = PathBuf::from(p);
        if !candidates.contains(&pb) {
            candidates.push(pb);
        }
    }
    let Some(idx_file) = candidates.iter().find(|p| p.exists()).cloned() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&idx_file) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(j) = serde_json::from_str::<Value>(t) else {
            continue;
        };
        if let (Some(sid), Some(sdir)) = (
            j.get("sessionId").and_then(Value::as_str),
            j.get("sessionDir").and_then(Value::as_str),
        ) {
            rows.push((
                sid.to_string(),
                sdir.to_string(),
                j.get("workDir")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ));
        }
    }
    rows
}

// --- /proc tree helpers (JS snapshotProcTree family) ---

fn proc_basename(tok: &str) -> &str {
    tok.rsplit('/').next().unwrap_or(tok)
}

fn proc_cmdline_tokens(pid: i64, proc_root: &Path) -> Vec<String> {
    if pid <= 0 {
        return Vec::new();
    }
    let Ok(bytes) = std::fs::read(proc_root.join(pid.to_string()).join("cmdline")) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn proc_stat_info(pid: i64, proc_root: &Path) -> Option<(String, Option<i64>)> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let lp = stat.find('(')?;
    let rp = stat.rfind(')')?;
    if rp <= lp {
        return None;
    }
    let comm = stat[lp + 1..rp].to_string();
    let fields: Vec<&str> = stat[rp + 2..].split_whitespace().collect();
    let ppid = fields
        .get(1)
        .and_then(|f| f.parse::<i64>().ok())
        .filter(|p| *p > 0);
    Some((comm, ppid))
}

/// JS `snapshotProcTree`: alive pids > 1 mapped to `(ppid, comm,
/// tokens)`.
fn snapshot_proc_tree(
    proc_root: &Path,
) -> BTreeMap<i64, (Option<i64>, String, Vec<String>)> {
    let mut map = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return map;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Ok(pid) = name.parse::<i64>() else {
            continue;
        };
        if pid <= 1 || !is_pid_alive(pid, proc_root) {
            continue;
        }
        let (comm, ppid) = proc_stat_info(pid, proc_root).unwrap_or_default();
        let tokens = proc_cmdline_tokens(pid, proc_root);
        map.insert(pid, (ppid, comm, tokens));
    }
    map
}

fn is_codex_binary_token(tok: &str) -> bool {
    let b = proc_basename(tok);
    !b.is_empty() && !b.starts_with("codex-pane-launch") && (b == "codex" || b.starts_with("codex-"))
}

fn is_codex_managed_daemon_tokens(tokens: &[String]) -> bool {
    tokens.iter().any(|t| is_codex_binary_token(t))
        && tokens.iter().any(|t| t == "app-server")
        && tokens.iter().any(|t| t == "--managed-daemon")
}

fn is_codex_app_server_tokens(tokens: &[String]) -> bool {
    tokens.first().is_some_and(|t| is_codex_binary_token(t))
        && tokens[1..].iter().any(|t| t == "app-server")
        && !tokens.iter().any(|t| t == "--managed-daemon")
}

fn normalize_unix_socket_uri(raw: &str) -> Option<String> {
    let s = raw.trim();
    let sock = s.strip_prefix("unix://")?;
    (!sock.is_empty()).then(|| format!("unix://{sock}"))
}

fn extract_flag_socket_uri(tokens: &[String], flag: &str) -> Option<String> {
    for (i, t) in tokens.iter().enumerate() {
        if t == flag && i + 1 < tokens.len() {
            if let Some(uri) = normalize_unix_socket_uri(&tokens[i + 1]) {
                return Some(uri);
            }
        } else if let Some(v) = t.strip_prefix(&format!("{flag}="))
            && let Some(uri) = normalize_unix_socket_uri(v)
        {
            return Some(uri);
        }
    }
    None
}

fn is_shell_or_launcher_parent(tokens: &[String], comm: &str) -> bool {
    let c = comm.trim();
    if ["sh", "bash", "zsh", "dash", "fish"].contains(&c) || c.starts_with("codex-pane-laun") {
        return true;
    }
    if tokens.is_empty() {
        return false;
    }
    let b0 = proc_basename(&tokens[0])
        .trim_start_matches('-')
        .to_lowercase();
    if ["sh", "bash", "zsh", "dash", "fish"].contains(&b0.as_str())
        || b0.starts_with("codex-pane-launch")
    {
        return true;
    }
    tokens
        .get(1)
        .is_some_and(|t| proc_basename(t).to_lowercase().starts_with("codex-pane-launch"))
}

/// Whether any fd of `pid` holds the codex session rollout/lock for
/// `native_id` (JS codexProc fd check).
fn fd_holds_codex_session(pid: i64, proc_root: &Path, native_id: &str) -> bool {
    let lock_suffix = format!("thread-writer-locks/{native_id}.lock");
    let Ok(fds) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else {
        return false;
    };
    for fd in fds.flatten() {
        let Ok(target) = std::fs::read_link(fd.path()) else {
            continue;
        };
        let t = target.to_string_lossy();
        if (t.contains(native_id) && t.ends_with(".jsonl"))
            || t.ends_with(&format!("/{lock_suffix}"))
            || t == lock_suffix
        {
            return true;
        }
    }
    false
}

fn normalize_codex_provider(raw: Option<&str>) -> String {
    let s = raw.map(str::trim).unwrap_or("");
    if s.is_empty() || s.eq_ignore_ascii_case("openai") {
        "official".to_string()
    } else {
        s.to_string()
    }
}

fn read_codex_config_provider(config_dir: &Path) -> String {
    let cfg = config_dir.join("config.toml");
    if !cfg.exists() {
        return "official".to_string();
    }
    let Ok(text) = std::fs::read_to_string(&cfg) else {
        return "official".to_string();
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        if let Some(rest) = line.strip_prefix("model_provider") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim();
                let val = if let Some(q) = rest.strip_prefix('"') {
                    q.split('"').next().unwrap_or("")
                } else if let Some(q) = rest.strip_prefix('\'') {
                    q.split('\'').next().unwrap_or("")
                } else {
                    rest.split([' ', '#']).next().unwrap_or("")
                };
                return normalize_codex_provider(Some(val));
            }
        }
    }
    "official".to_string()
}

fn read_codex_rollout_provider(rollout: &Path) -> Option<String> {
    let text = std::fs::read_to_string(rollout).ok()?;
    let first = text.lines().next()?;
    let obj: Value = serde_json::from_str(first).ok()?;
    if obj.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    Some(normalize_codex_provider(
        obj.pointer("/payload/model_provider")
            .and_then(Value::as_str),
    ))
}

/// JS `checkCodexProviderMismatch` (internal): `(ok, reason?, detail?,
/// rolloutProvider?, configProvider?)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexProviderCheck {
    /// Whether the providers agree (or no rollout exists).
    pub ok: bool,
    /// Mismatch reason tag.
    pub reason: Option<String>,
    /// Human-readable detail.
    pub detail: Option<String>,
    /// Provider recorded in the rollout.
    pub rollout_provider: Option<String>,
    /// Provider in the account config.
    pub config_provider: Option<String>,
}

fn check_codex_provider_mismatch(
    engine: Option<&str>,
    native_id: Option<&str>,
    account_home: &str,
    host_home: &Path,
) -> CodexProviderCheck {
    let ok = CodexProviderCheck {
        ok: true,
        reason: None,
        detail: None,
        rollout_provider: None,
        config_provider: None,
    };
    if engine != Some("codex") || account_home.is_empty() {
        return ok;
    }
    let Some(native) = native_id.filter(|n| !n.is_empty()) else {
        return ok;
    };
    let rollout = find_codex_rollout_in_dir(&Path::new(account_home).join("sessions"), native)
        .or_else(|| find_codex_rollout_in_dir(&host_home.join(".codex").join("sessions"), native));
    let Some(rollout) = rollout else {
        return ok;
    };
    let Some(rollout_provider) = read_codex_rollout_provider(&rollout) else {
        return ok;
    };
    let config_provider = read_codex_config_provider(Path::new(account_home));
    if rollout_provider != config_provider {
        return CodexProviderCheck {
            ok: false,
            reason: Some("provider_mismatch".to_string()),
            detail: Some(
                "Codex 席位会话供应商与当前环境配置不一致，停止自动复活，请执行会话重生"
                    .to_string(),
            ),
            rollout_provider: Some(rollout_provider),
            config_provider: Some(config_provider),
        };
    }
    ok
}

/// JS `resumeArgvTokens(engine, nativeId, fullAccess, opts)` over the
/// bundled catalog (template expansion + disable-native flags).
pub fn resume_argv_tokens(
    engine: Option<&str>,
    native_id: Option<&str>,
    full_access: bool,
    disable_native: bool,
) -> Option<Vec<String>> {
    let spec = seat_env::get_engine_spec(engine.unwrap_or(""))?;
    let nid = native_id.unwrap_or("");
    if !Regex::new(r"^[A-Za-z0-9._-]+$")
        .expect("static")
        .is_match(nid)
    {
        return None;
    }
    let tpl = if full_access {
        spec.resume_full_access
            .clone()
            .or_else(|| spec.resume_standard.clone())
    } else {
        spec.resume_standard.clone()
    }?;
    let toks: Vec<String> = tpl.iter().map(|t| t.replace("{id}", nid)).collect();
    if toks.is_empty() {
        return None;
    }
    if disable_native {
        return Some(append_disable_flags(spec, toks));
    }
    Some(toks)
}

/// JS `resumeArgv(engine, nativeId, fullAccess, opts)`: space-joined
/// tokens, disable-flag tokens shell-formatted when applicable.
pub fn resume_argv(
    engine: Option<&str>,
    native_id: Option<&str>,
    full_access: bool,
    disable_native: bool,
) -> Option<String> {
    let toks = resume_argv_tokens(engine, native_id, full_access, disable_native)?;
    if toks.is_empty() {
        return None;
    }
    if disable_native {
        Some(
            toks.iter()
                .map(|t| format_disable_token(t))
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else {
        Some(toks.join(" "))
    }
}

fn format_disable_token(tok: &str) -> String {
    if tok.is_empty() {
        "''".to_string()
    } else if Regex::new(r"^[A-Za-z0-9_.,=:/@-]+$")
        .expect("static")
        .is_match(tok)
    {
        tok.to_string()
    } else {
        shell_single_quote(tok)
    }
}

fn group_flag_units(flags: &[String]) -> Vec<Vec<String>> {
    let mut units = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        let tok = &flags[i];
        if tok.starts_with('-') && !tok.contains('=') {
            let mut unit = vec![tok.clone()];
            if i + 1 < flags.len() {
                unit.push(flags[i + 1].clone());
                i += 1;
            }
            units.push(unit);
        } else {
            units.push(vec![tok.clone()]);
        }
        i += 1;
    }
    units
}

fn match_unit_at(tokens: &[String], idx: usize, unit: &[String]) -> usize {
    if unit.len() == 1 {
        let f = &unit[0];
        if idx < tokens.len() && &tokens[idx] == f {
            return 1;
        }
        if let Some(eq) = f.find('=') {
            let flag = &f[..eq];
            let val = &f[eq + 1..];
            if idx + 1 < tokens.len() && tokens[idx] == flag && tokens[idx + 1] == val {
                return 2;
            }
            if flag == "--disallowedTools"
                && val == "Agent"
                && idx + 2 < tokens.len()
                && tokens[idx + 1] == "Agent"
                && tokens[idx + 2] == "Task"
            {
                return 3;
            }
        }
        return 0;
    }
    if unit.len() == 2 {
        if idx + 1 < tokens.len() && tokens[idx] == unit[0] && tokens[idx + 1] == unit[1] {
            return 2;
        }
        if idx < tokens.len() && tokens[idx] == format!("{}={}", unit[0], unit[1]) {
            return 1;
        }
    }
    0
}

fn has_flag_unit(tokens: &[String], unit: &[String]) -> bool {
    tokens
        .iter()
        .enumerate()
        .any(|(i, _)| match_unit_at(tokens, i, unit) > 0)
}

fn strip_disable_flags(engine: Option<&str>, tokens: &[String]) -> Vec<String> {
    let engines: Vec<String> = match engine {
        Some(e) if e != "*" && !e.is_empty() => vec![e.to_string()],
        _ => seat_env::load_engine_specs().keys().cloned().collect(),
    };
    let mut units: Vec<Vec<String>> = Vec::new();
    for eng in &engines {
        if let Some(spec) = seat_env::get_engine_spec(eng) {
            units.extend(group_flag_units(&spec.disable_native_flags));
        }
    }
    if units.is_empty() {
        return tokens.to_vec();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let mut matched = 0;
        for unit in &units {
            matched = matched.max(match_unit_at(tokens, i, unit));
        }
        if matched > 0 {
            i += matched;
        } else {
            out.push(tokens[i].clone());
            i += 1;
        }
    }
    out
}

fn append_disable_flags(spec: &EngineSpecLite, tokens: Vec<String>) -> Vec<String> {
    let units = group_flag_units(&spec.disable_native_flags);
    let mut out = tokens;
    for unit in units {
        if !has_flag_unit(&out, &unit) {
            out.extend(unit);
        }
    }
    out
}

/// JS `hasEnabledSubcliForMember(roster, memberName)` over the
/// bundled catalog's `canBeSubcli`.
pub fn has_enabled_subcli_for_member(roster: Option<&Roster>, member_name: &str) -> bool {
    let Some(roster) = roster else {
        return false;
    };
    let target = member_name.trim();
    if target.is_empty() {
        return false;
    }
    roster.subclis.iter().any(|row| {
        if row.parent_name.trim() != target {
            return false;
        }
        let status = row.status.trim();
        if status.contains('⏸')
            || status.to_lowercase().contains("pause")
            || status.to_lowercase().contains("hold")
        {
            return false;
        }
        let cli = row.cli.trim();
        if cli.is_empty() || cli == "—" || cli == "-" {
            return false;
        }
        seat_env::get_engine_spec(cli).is_some_and(|s| s.subcli_can_be)
    })
}

/// JS `syncRunSessionDisableFlags(engine, scriptPath, disableNative)`
/// (rotate.mjs): strip this engine's disable flags from the last
/// exec line, re-append when `disableNative`, atomic 0600 rewrite.
pub fn sync_run_session_disable_flags(
    engine: Option<&str>,
    script_path: &Path,
    disable_native: bool,
) -> SyncDisableFlagsResult {
    let text = match std::fs::read_to_string(script_path) {
        Ok(t) => t,
        Err(e) => {
            return SyncDisableFlagsResult {
                ok: false,
                changed: false,
                reason: Some(e.to_string()),
            };
        }
    };
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let exec_re = Regex::new(r"^exec\s+").expect("static");
    let Some(idx) = lines.iter().rposition(|l| exec_re.is_match(l)) else {
        return SyncDisableFlagsResult {
            ok: false,
            changed: false,
            reason: Some("run-session.sh 无 exec 行".to_string()),
        };
    };
    let orig_toks: Vec<String> = split_exec_line_tokens(&lines[idx][5..])
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect();
    let stripped = strip_disable_flags(engine.or(Some("*")), &orig_toks);
    let next_toks = if disable_native {
        match seat_env::get_engine_spec(engine.unwrap_or("")) {
            Some(spec) => append_disable_flags(spec, stripped),
            None => stripped,
        }
    } else {
        stripped
    };
    if next_toks.len() == orig_toks.len()
        && next_toks.iter().zip(orig_toks.iter()).all(|(a, b)| a == b)
    {
        return SyncDisableFlagsResult {
            ok: true,
            changed: false,
            reason: None,
        };
    }
    if next_toks.is_empty() {
        return SyncDisableFlagsResult {
            ok: false,
            changed: false,
            reason: Some("exec 行剥参后为空".to_string()),
        };
    }
    let mut next_lines = lines.clone();
    next_lines[idx] = format!(
        "exec {}",
        next_toks
            .iter()
            .map(|t| shell_single_quote(t))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let next_text = next_lines.join("\n");
    let tmp = PathBuf::from(format!(
        "{}.tmp-{}-{}",
        script_path.to_string_lossy(),
        std::process::id(),
        traits::random_hex(8)
    ));
    let write = (|| -> Result<(), std::io::Error> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut f = opts.open(&tmp)?;
            f.write_all(next_text.as_bytes())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, &next_text)?;
        }
        std::fs::rename(&tmp, script_path)
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp);
        return SyncDisableFlagsResult {
            ok: false,
            changed: false,
            reason: Some(e.to_string()),
        };
    }
    SyncDisableFlagsResult {
        ok: true,
        changed: true,
        reason: None,
    }
}

/// JS `syncRunSessionDisableFlags` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDisableFlagsResult {
    /// Whether the sync succeeded.
    pub ok: bool,
    /// Whether the script changed.
    pub changed: bool,
    /// Failure reason when `ok` is false.
    pub reason: Option<String>,
}

/// JS `nativeFileExists(engine, nativeId, opts)` — store-type subset
/// (claudeJson projects scan, codexRollout filename scan, agyDb
/// `<id>.db` scan across candidate homes, piSessions filename scan,
/// kimiWire `wire.jsonl` scan, sqlite read-only `session_v2` probe
/// for opencode through `codinghub_engines::sqlite_ro`).
pub fn native_file_exists(
    engine: Option<&str>,
    native_id: Option<&str>,
    probe: &NativeProbe,
) -> bool {
    let Some(nid) = native_id.filter(|n| !n.is_empty() && *n != "?" && *n != "—") else {
        return false;
    };
    let Some(spec) = seat_env::get_engine_spec(engine.unwrap_or("")) else {
        return false;
    };
    let Some(store) = &spec.session_store else {
        return false;
    };
    let store_type = store.get("type").and_then(Value::as_str).unwrap_or("");
    let host_home = probe
        .host_home
        .clone()
        .unwrap_or_else(|| crate::test_guard::home_dir_path(None));
    let homes: Vec<PathBuf> = [
        probe.agy_home.clone(),
        probe.kimi_home.clone(),
        probe.home.clone(),
        Some(host_home.to_string_lossy().to_string()),
    ]
    .into_iter()
    .flatten()
    .map(PathBuf::from)
    .collect();
    match store_type {
        "claudeJson" => {
            let mut dirs: Vec<PathBuf> = Vec::new();
            if let Some(cfg) = &probe.claude_config_dir {
                dirs.push(cfg.join("projects"));
            }
            if let Some(pd) = store.get("projectsDir").and_then(Value::as_str) {
                dirs.extend(expand_home_candidates(pd, &homes));
            }
            for pdir in dirs {
                let Ok(projects) = std::fs::read_dir(&pdir) else {
                    continue;
                };
                for proj in projects.flatten() {
                    if proj.path().join(format!("{nid}.jsonl")).exists() {
                        return true;
                    }
                }
            }
            false
        }
        "codexRollout" => {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(ch) = &probe.codex_home {
                candidates.push(PathBuf::from(ch).join("sessions"));
            }
            if let Some(sd) = store.get("sessionsDir").and_then(Value::as_str) {
                candidates.extend(expand_home_candidates(sd, &homes));
            }
            candidates
                .iter()
                .any(|d| find_codex_rollout_in_dir(d, nid).is_some())
        }
        "agyDb" => {
            let Some(cd) = store.get("conversationsDir").and_then(Value::as_str) else {
                return false;
            };
            expand_home_candidates(cd, &homes)
                .iter()
                .any(|d| d.join(format!("{nid}.db")).exists())
        }
        "piSessions" => {
            let Some(sd) = store.get("sessionsDir").and_then(Value::as_str) else {
                return false;
            };
            expand_home_candidates(sd, &homes).iter().any(|d| {
                collect_pi_sessions(d).iter().any(|f| {
                    f.to_string_lossy().contains(nid) || pi_session_id_from_file(f).as_deref() == Some(nid)
                })
            })
        }
        "kimiWire" => {
            let Some(sd) = store.get("sessionsDir").and_then(Value::as_str) else {
                return false;
            };
            expand_home_candidates(sd, &homes).iter().any(|d| {
                find_kimi_session_dirs(d, nid)
                    .iter()
                    .any(|sess| sess.join("agents").join("main").join("wire.jsonl").exists())
            })
        }
        "sqlite" => {
            // JS sqlite branch: open the configured db read-only and
            // probe `<table>` for the id column (plus the static
            // `whereSql` guard when configured).
            let Some(db_raw) = store.get("dbPath").and_then(Value::as_str) else {
                return false;
            };
            let safe_ident = |name: &str| -> Option<String> {
                if !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    Some(format!("\"{name}\""))
                } else {
                    None
                }
            };
            let (Some(tbl), Some(id_col)) = (
                store
                    .get("table")
                    .and_then(Value::as_str)
                    .and_then(safe_ident),
                store
                    .get("idCol")
                    .and_then(Value::as_str)
                    .and_then(safe_ident),
            ) else {
                return false;
            };
            let extra = store
                .get("whereSql")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(" AND ({s})"))
                .unwrap_or_default();
            let sql = format!("SELECT 1 AS ok FROM {tbl} WHERE {id_col} = ?1{extra} LIMIT 1");
            expand_home_candidates(db_raw, &homes).iter().any(|db_path| {
                let Some(conn) =
                    codinghub_engines::sqlite_ro::open_sqlite_readonly(db_path)
                else {
                    return false;
                };
                conn.query_row(&sql, [nid], |row| row.get::<_, i64>(0))
                    .is_ok()
            })
        }
        _ => false,
    }
}

/// JS `nativeProcessAlive(engine, nativeId, opts)` — per-engine
/// liveness classification: claudeSocket pid+socket, codexProc
/// (managed-daemon/launcher excluded, fd + app-server parent
/// rules), procFdDb fd-realpath (agy), sqlitePresence pid rows
/// (zcode), piProc/kimiProc whole-word cmdline + fd. Reads only
/// `probe.proc_root` (fake trees in tests).
pub fn native_process_alive(
    engine: Option<&str>,
    native_id: Option<&str>,
    probe: &NativeProbe,
) -> bool {
    let Some(spec) = seat_env::get_engine_spec(engine.unwrap_or("")) else {
        return false;
    };
    let Some(liveness) = &spec.liveness else {
        return false;
    };
    let ltype = liveness
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("none");
    if ltype == "none" || ltype.is_empty() {
        return false;
    }
    let nid = native_id.unwrap_or("");
    if ltype == "claudeSocket" {
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(cfg) = &probe.claude_config_dir {
            dirs.push(cfg.join("sessions"));
        }
        if let Some(sdir) = spec
            .session_store
            .as_ref()
            .and_then(|s| s.get("sessionsDir"))
            .and_then(Value::as_str)
        {
            let home = probe
                .host_home
                .clone()
                .unwrap_or_else(|| crate::test_guard::home_dir_path(None));
            dirs.extend(expand_home_candidates(
                sdir,
                &[
                    probe
                        .home
                        .clone()
                        .map(PathBuf::from)
                        .unwrap_or(home.clone()),
                    home,
                ],
            ));
        }
        for dir in dirs {
            for f in collect_files_recursive(&dir, "json") {
                let Ok(text) = std::fs::read_to_string(&f) else {
                    continue;
                };
                let Ok(obj) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let sid = obj
                    .get("sessionId")
                    .or_else(|| obj.get("session_id"))
                    .and_then(Value::as_str);
                if sid != Some(nid) && !nid.is_empty() {
                    continue;
                }
                if nid.is_empty() {
                    continue;
                }
                let pid_alive = obj
                    .get("pid")
                    .and_then(Value::as_i64)
                    .is_some_and(|p| is_pid_alive(p, &probe.proc_root));
                let sock_alive = obj
                    .get("messagingSocketPath")
                    .and_then(Value::as_str)
                    .is_some_and(|p| Path::new(p).exists());
                if pid_alive && sock_alive {
                    return true;
                }
            }
        }
        return false;
    }
    if nid.is_empty() || nid == "?" || nid == "—" {
        return false;
    }
    let proc_root = &probe.proc_root;
    match ltype {
        "codexProc" => codex_process_alive(nid, proc_root),
        "procFdDb" => proc_fd_db_alive(spec, nid, probe),
        "sqlitePresence" => sqlite_presence_alive(spec, nid, probe),
        "piProc" => proc_cmdline_alive(
            nid,
            proc_root,
            &Regex::new(r"(?:^|[\s/])pi(?:\s|$)|pi-coding-agent").expect("static pi regex"),
        ),
        "kimiProc" => proc_cmdline_alive(
            nid,
            proc_root,
            &Regex::new(r"(?:^|[\s/])kimi(?:\s|$)")
                .expect("static kimi regex"),
        ),
        _ => false,
    }
}

/// JS `nativeProcessAlive` codexProc branch: managed-daemon and
/// launcher-wrapper processes never count; a private app-server
/// counts only when it holds the session fd AND (a live client
/// remote uri matches its listen uri, or its parent is a live
/// codex client whose parent is a shell/launcher).
fn codex_process_alive(nid: &str, proc_root: &Path) -> bool {
    let proc_map = snapshot_proc_tree(proc_root);
    let word_codex = Regex::new(r"\bcodex\b").expect("static");
    let word_app_server = Regex::new(r"\bapp-server\b").expect("static");
    let mut live_remote_uris: HashSet<String> = HashSet::new();
    let mut live_client_ppids: HashSet<i64> = HashSet::new();
    let mut private_matches: Vec<(i64, Option<i64>, String)> = Vec::new();
    for (pid, (ppid, _comm, tokens)) in &proc_map {
        let cmdline = tokens.join(" ");
        if !tokens.iter().any(|t| is_codex_binary_token(t)) && !word_codex.is_match(&cmdline) {
            continue;
        }
        // Managed daemon (`codex app-server --managed-daemon`) is a
        // host keeper, never a foreground survivor.
        if is_codex_managed_daemon_tokens(tokens)
            || tokens.iter().any(|t| t.eq_ignore_ascii_case("--managed-daemon"))
        {
            continue;
        }
        if is_codex_app_server_tokens(tokens) || word_app_server.is_match(&cmdline) {
            let Some(listen_uri) = extract_flag_socket_uri(tokens, "--listen") else {
                continue;
            };
            if fd_holds_codex_session(*pid, proc_root, nid) {
                private_matches.push((*pid, *ppid, listen_uri));
            }
            continue;
        }
        if tokens
            .iter()
            .any(|t| proc_basename(t).starts_with("codex-pane-launch"))
        {
            continue;
        }
        if cmdline.contains(nid) || fd_holds_codex_session(*pid, proc_root, nid) {
            return true;
        }
        if let Some(remote) = extract_flag_socket_uri(tokens, "--remote") {
            live_remote_uris.insert(remote);
        }
        if let Some(parent) = ppid.filter(|p| *p > 1) {
            live_client_ppids.insert(parent);
        }
    }
    for (_pid, ppid, listen_uri) in &private_matches {
        if live_remote_uris.contains(listen_uri) {
            return true;
        }
        if let Some(parent_pid) = ppid.filter(|p| *p > 1)
            && live_client_ppids.contains(&parent_pid)
        {
            let (tokens, comm) = match proc_map.get(&parent_pid) {
                Some((_, comm, tokens)) => (tokens.clone(), comm.clone()),
                None => (
                    proc_cmdline_tokens(parent_pid, proc_root),
                    proc_stat_info(parent_pid, proc_root)
                        .map(|(c, _)| c)
                        .unwrap_or_default(),
                ),
            };
            if is_shell_or_launcher_parent(&tokens, &comm) {
                return true;
            }
        }
    }
    false
}

/// JS `nativeProcessAlive` procFdDb branch (agy): any live pid whose
/// fd links (realpath-compared) to `<conversationsDir>/<id>.db`.
/// Engines without a per-session conversations dir (opencode's
/// shared sqlite db) therefore never match here, exactly like JS.
fn proc_fd_db_alive(spec: &seat_env::EngineSpecLite, nid: &str, probe: &NativeProbe) -> bool {
    let Some(store) = spec.session_store.as_ref() else {
        return false;
    };
    let Some(cd) = store.get("conversationsDir").and_then(Value::as_str) else {
        return false;
    };
    let homes = native_probe_homes(probe);
    let mut db_reals: HashSet<PathBuf> = HashSet::new();
    for cand in expand_home_candidates(cd, &homes) {
        let raw = cand.join(format!("{nid}.db"));
        db_reals.insert(std::fs::canonicalize(&raw).unwrap_or(raw));
    }
    if db_reals.is_empty() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(&probe.proc_root) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i64>() else {
            continue;
        };
        if !is_pid_alive(pid, &probe.proc_root) {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Ok(target_real) = std::fs::canonicalize(&target) else {
                continue;
            };
            if db_reals.contains(&target_real) {
                return true;
            }
        }
    }
    false
}

/// JS `nativeProcessAlive` sqlitePresence branch (zcode): a
/// presence row for the session whose pid is alive.
fn sqlite_presence_alive(spec: &seat_env::EngineSpecLite, nid: &str, probe: &NativeProbe) -> bool {
    let Some(liv) = spec.liveness.as_ref() else {
        return false;
    };
    let db_raw = liv
        .get("dbPath")
        .and_then(Value::as_str)
        .or_else(|| {
            spec.session_store
                .as_ref()
                .and_then(|s| s.get("dbPath"))
                .and_then(Value::as_str)
        });
    let (Some(db_raw), Some(tbl), Some(s_col), Some(p_col)) = (
        db_raw,
        liv.get("table").and_then(Value::as_str).and_then(safe_sqlite_ident),
        liv.get("sessionCol")
            .and_then(Value::as_str)
            .and_then(safe_sqlite_ident),
        liv.get("pidCol")
            .and_then(Value::as_str)
            .and_then(safe_sqlite_ident),
    ) else {
        return false;
    };
    let homes = native_probe_homes(probe);
    let sql = format!("SELECT {p_col} AS pid FROM {tbl} WHERE {s_col} = ?1");
    for db_path in expand_home_candidates(db_raw, &homes) {
        let Some(conn) = codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path) else {
            continue;
        };
        let Ok(mut stmt) = conn.prepare(&sql) else {
            continue;
        };
        let rows = stmt.query_map([nid], |row| row.get::<_, i64>(0));
        let Ok(rows) = rows else {
            continue;
        };
        for row in rows.flatten() {
            if is_pid_alive(row, &probe.proc_root) {
                return true;
            }
        }
    }
    false
}

/// JS `nativeProcessAlive` piProc/kimiProc branches: whole-word
/// engine token in the cmdline plus (cmdline contains the native id
/// or an fd holds its `.jsonl` file).
fn proc_cmdline_alive(nid: &str, proc_root: &Path, engine_re: &Regex) -> bool {
    let map = snapshot_proc_tree(proc_root);
    for (pid, (_, _, tokens)) in &map {
        let cmdline = tokens.join(" ");
        if !engine_re.is_match(&cmdline) {
            continue;
        }
        if cmdline.contains(nid) {
            return true;
        }
        let Ok(fds) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let t = target.to_string_lossy();
            if t.contains(nid) && t.ends_with(".jsonl") {
                return true;
            }
        }
    }
    false
}

/// JS `nativeCwd(engine, nativeId)`: the session's real working
/// directory read back from its store — claude projects jsonl,
/// codex rollout first line, sqlite `cwdCol` (opencode/zcode),
/// pi/omp session first line, kimi `state.json` then index
/// `workDir`. Never a project-root fallback; `None` lets the
/// caller apply its own precedence (member home, then root).
pub fn native_cwd(engine: Option<&str>, native_id: Option<&str>) -> Option<String> {
    native_cwd_with_probe(engine, native_id, None)
}

/// [`native_cwd`] with explicit probe homes (isolated account homes
/// first), as wired by [`HealContext`] during revive.
pub fn native_cwd_with_probe(
    engine: Option<&str>,
    native_id: Option<&str>,
    probe: Option<&NativeProbe>,
) -> Option<String> {
    let nid = native_id.filter(|n| !n.is_empty() && *n != "?" && *n != "—")?;
    let spec = seat_env::get_engine_spec(engine.unwrap_or(""))?;
    let store = spec.session_store.clone()?;
    let homes: Vec<PathBuf> = match probe {
        Some(p) => native_probe_homes(p),
        None => vec![crate::test_guard::home_dir_path(None)],
    };
    match store.get("type").and_then(Value::as_str) {
        Some("codexRollout") => {
            let sd = store.get("sessionsDir").and_then(Value::as_str)?;
            for dir in expand_home_candidates(sd, &homes) {
                if let Some(f) = find_codex_rollout_in_dir(&dir, nid)
                    && let Ok(text) = std::fs::read_to_string(&f)
                    && let Some(first) = text.lines().next()
                    && let Ok(obj) = serde_json::from_str::<Value>(first)
                    && let Some(cwd) = obj.pointer("/payload/cwd").and_then(Value::as_str)
                {
                    return Some(cwd.to_string());
                }
            }
            None
        }
        Some("claudeJson") => {
            let pd = store.get("projectsDir").and_then(Value::as_str)?;
            for dir in expand_home_candidates(pd, &homes) {
                let Ok(projects) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for proj in projects.flatten() {
                    let f = proj.path().join(format!("{nid}.jsonl"));
                    if f.exists()
                        && let Ok(text) = std::fs::read_to_string(&f)
                        && let Some(first) = text.lines().next()
                        && let Ok(obj) = serde_json::from_str::<Value>(first)
                        && let Some(cwd) = obj.get("cwd").and_then(Value::as_str)
                    {
                        return Some(cwd.to_string());
                    }
                }
            }
            None
        }
        Some("sqlite") => {
            let db_raw = store.get("dbPath").and_then(Value::as_str)?;
            let (Some(tbl), Some(id_col), Some(cwd_col)) = (
                store
                    .get("table")
                    .and_then(Value::as_str)
                    .and_then(safe_sqlite_ident),
                store
                    .get("idCol")
                    .and_then(Value::as_str)
                    .and_then(safe_sqlite_ident),
                store
                    .get("cwdCol")
                    .and_then(Value::as_str)
                    .and_then(safe_sqlite_ident),
            ) else {
                return None;
            };
            let sql = format!("SELECT {cwd_col} AS cwd FROM {tbl} WHERE {id_col} = ?1 LIMIT 1");
            for db_path in expand_home_candidates(db_raw, &homes) {
                let Some(conn) =
                    codinghub_engines::sqlite_ro::open_sqlite_readonly(&db_path)
                else {
                    continue;
                };
                if let Ok(cwd) = conn.query_row(&sql, [nid], |row| row.get::<_, String>(0))
                    && !cwd.is_empty()
                {
                    return Some(cwd);
                }
            }
            None
        }
        Some("piSessions") => {
            let sd = store.get("sessionsDir").and_then(Value::as_str)?;
            for dir in expand_home_candidates(sd, &homes) {
                for f in collect_pi_sessions(&dir) {
                    if !f.to_string_lossy().contains(nid)
                        && pi_session_id_from_file(&f).as_deref() != Some(nid)
                    {
                        continue;
                    }
                    let Ok(text) = std::fs::read_to_string(&f) else {
                        continue;
                    };
                    let Some(first) = text.lines().next() else {
                        continue;
                    };
                    let head: &str = first.get(..first.len().min(4096)).unwrap_or(first);
                    if let Ok(obj) = serde_json::from_str::<Value>(head.trim())
                        && let Some(cwd) = obj.get("cwd").and_then(Value::as_str)
                        && !cwd.is_empty()
                    {
                        return Some(cwd.to_string());
                    }
                }
            }
            None
        }
        Some("kimiWire") => {
            let sd = store.get("sessionsDir").and_then(Value::as_str)?;
            for dir in expand_home_candidates(sd, &homes) {
                for sess_dir in find_kimi_session_dirs(&dir, nid) {
                    let state = sess_dir.join("state.json");
                    if let Ok(text) = std::fs::read_to_string(&state)
                        && let Ok(obj) = serde_json::from_str::<Value>(&text)
                        && let Some(cwd) = obj.get("cwd").and_then(Value::as_str)
                        && !cwd.is_empty()
                    {
                        return Some(cwd.to_string());
                    }
                }
            }
            for (sid, sdir, work_dir) in kimi_index_rows(&store, &homes) {
                if (sid == nid || sdir.contains(nid))
                    && let Some(wd) = work_dir.filter(|w| !w.is_empty())
                {
                    return Some(wd);
                }
            }
            None
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Host account environment transforms (rotate.mjs subset)
// ---------------------------------------------------------------------------

const CLAUDE_SUGGESTION_ENV_ASSIGN: &str = "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false";
const CLAUDE_SUGGESTION_SETTINGS_ARGS: &str = "--settings '{\"promptSuggestionEnabled\":false}'";
const AGY_HOST_ENV_PREFIX: &str = "env -u AGY_CLI_FORCE_FILE_TOKEN_STORAGE -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus";
const AGY_HOST_FILE_TOKEN_ENV_PREFIX: &str = "env -u AGY_CLI_DISABLE_AUTO_UPDATE -u SSH_CONNECTION -u SSH_CLIENT -u SSH_TTY AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=unix:path=$XDG_RUNTIME_DIR/bus";

fn agy_sub_env_prefix(agy_home: &str) -> String {
    format!(
        "env HOME={} AGY_SHIM_BYPASS=1 AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 DBUS_SESSION_BUS_ADDRESS=disabled: AGY_CLI_DISABLE_AUTO_UPDATE=true",
        shell_single_quote(agy_home)
    )
}

/// JS rotate.mjs `readAgyDefaultHome({dataDir, hostHome, env})`.
pub fn read_agy_default_home(
    data_dir: Option<&Path>,
    host_home: &Path,
    env: &HashMap<String, String>,
) -> Option<PathBuf> {
    let dir = data_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            env.get("AGENT_PANEL_DATA_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| host_home.join(".agent-panel"));
    let text = std::fs::read_to_string(dir.join("antigravity-default-home")).ok()?;
    let first = text.lines().next().unwrap_or("").trim().to_string();
    if first.is_empty() || !Path::new(&first).is_absolute() {
        return None;
    }
    let p = PathBuf::from(&first);
    if p.is_dir() { Some(p) } else { None }
}

fn same_home_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let ra = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let rb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ra == rb || ra == b || a == rb
}

/// JS rotate.mjs `rebuildAgyLaunchCommand(cmd, agyHome, hostHome)`.
pub fn rebuild_agy_launch_command(cmd: &str, agy_home: Option<&str>, host_home: &Path) -> String {
    let Some(label) = agy_home.map(str::trim).filter(|s| !s.is_empty()) else {
        return cmd.to_string();
    };
    let is_host = same_home_dir(Path::new(label), host_home);
    if !is_host {
        return format!("{} {cmd}", agy_sub_env_prefix(label));
    }
    if has_host_agy_file_token(host_home) {
        format!("{AGY_HOST_FILE_TOKEN_ENV_PREFIX} {cmd}")
    } else {
        format!("{AGY_HOST_ENV_PREFIX} {cmd}")
    }
}

/// JS rotate.mjs `wrapClaudeNoSuggestionCommand(cmd)`.
pub fn wrap_claude_no_suggestion_command(cmd: &str) -> String {
    format!("{CLAUDE_SUGGESTION_ENV_ASSIGN} {cmd} {CLAUDE_SUGGESTION_SETTINGS_ARGS}")
}

/// JS rotate.mjs `prefixClaudeNoSuggestionCommand(cmd)`.
pub fn prefix_claude_no_suggestion_command(cmd: &str) -> String {
    format!("{CLAUDE_SUGGESTION_ENV_ASSIGN} {cmd}")
}

fn prepend_shims_path(cmd: &str, shims_dir: Option<&Path>) -> String {
    match shims_dir {
        Some(dir) if dir.is_dir() => {
            format!(
                "PATH={}:$PATH {cmd}",
                shell_single_quote(&dir.to_string_lossy())
            )
        }
        _ => cmd.to_string(),
    }
}

/// JS rotate.mjs `applyHostAccountEnvironment(cmd, engine, opts)`,
/// with the deploy shims dir resolved from the explicit override /
/// `CODINGHUB_DEPLOY_SHIMS_DIR` / `$CODINGHUB_PREFIX/share/codinghub/shims`
/// (install prefix) / `$HOME/.local/share/codinghub/shims` (install)
/// / `<project>/shims` (last-resort project-local fallback, C1464 §9).
pub fn apply_host_account_environment(
    cmd: &str,
    engine: Option<&str>,
    host_home: &Path,
    shims_dir: Option<&Path>,
    env: &HashMap<String, String>,
    project_root: Option<&Path>,
) -> String {
    // C1464 §9: install-dir shims win over project-local ones —
    // search order is explicit override → env → install prefix →
    // user install → project `<root>/shims` last (never project
    // first, so a stale project shim cannot shadow the install).
    let resolved_shims = shims_dir
        .map(Path::to_path_buf)
        .or_else(|| {
            env.get("CODINGHUB_DEPLOY_SHIMS_DIR")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
        })
        .or_else(|| {
            env.get("CODINGHUB_PREFIX")
                .filter(|s| !s.trim().is_empty())
                .map(|prefix| {
                    PathBuf::from(prefix)
                        .join("share")
                        .join("codinghub")
                        .join("shims")
                })
                .filter(|p| p.is_dir())
        })
        .or_else(|| {
            let cand = host_home
                .join(".local")
                .join("share")
                .join("codinghub")
                .join("shims");
            cand.is_dir().then_some(cand)
        })
        .or_else(|| project_root.map(|r| r.join("shims")).filter(|p| p.is_dir()));
    match engine {
        Some("agy") => {
            let pointer = read_agy_default_home(None, host_home, env);
            if let Some(pointer) = &pointer
                && !same_home_dir(pointer, host_home)
            {
                let rebuilt =
                    rebuild_agy_launch_command(cmd, Some(&pointer.to_string_lossy()), host_home);
                if rebuilt != cmd {
                    return rebuilt;
                }
            }
            if has_host_agy_file_token(host_home) {
                return rebuild_agy_launch_command(
                    cmd,
                    Some(&host_home.to_string_lossy()),
                    host_home,
                );
            }
            prepend_shims_path(cmd, resolved_shims.as_deref())
        }
        Some("claude" | "codex" | "kimi" | "grok") => {
            prepend_shims_path(cmd, resolved_shims.as_deref())
        }
        _ => cmd.to_string(),
    }
}

fn pane_env_prefix(engine: Option<&str>) -> String {
    let Some(spec) = seat_env::get_engine_spec(engine.unwrap_or("")) else {
        return String::new();
    };
    if spec.pane_launcher.is_none() {
        return String::new();
    }
    format!(
        "CODINGHUB_PANE_FULL_ACCESS_FLAGS={}",
        shell_single_quote(&spec.full_access_flags.join(" "))
    )
}

/// Whether `key` is a bare `CLAUDE_CODE_SUBAGENT_MODEL` or `CLAUDE_CODE_SUBAGENT_MODEL_*`.
pub fn is_claude_subagent_model_env_key(key: &str) -> bool {
    key == "CLAUDE_CODE_SUBAGENT_MODEL" || key.starts_with("CLAUDE_CODE_SUBAGENT_MODEL_")
}

/// Sorted deduped bare/prefix subagent env keys present in `env`.
pub fn claude_subagent_model_env_keys(env: &HashMap<String, String>) -> Vec<String> {
    let mut keys: Vec<String> = env.keys().filter(|k| is_claude_subagent_model_env_key(k)).cloned().collect();
    keys.sort(); keys.dedup(); keys
}

/// Remove residual `CLAUDE_CODE_SUBAGENT_MODEL*` assignments and add `env -u`
/// unsets so old-shell values never reach a revived/rotated engine.
pub fn apply_claude_subagent_model_env_cleanup(cmd: &str, env_keys: &[String]) -> String {
    let mut names = env_keys.to_vec();
    let mut cleaned = cmd.to_string();
    if let Ok(re) = regex::Regex::new(r#"(?:^|\s)(CLAUDE_CODE_SUBAGENT_MODEL(?:_[A-Za-z0-9_]*)?)=(?:'[^']*'|"[^"]*"|\S+)"#) {
        cleaned = re.replace_all(&cleaned, |c: &regex::Captures| { if let Some(m) = c.get(1) { names.push(m.as_str().to_string()); } String::new() }).into_owned();
    }
    names.retain(|k| is_claude_subagent_model_env_key(k)); names.sort(); names.dedup();
    if names.is_empty() { return cmd.to_string(); }
    let flags: Vec<String> = names.iter().map(|k| format!("-u {k}")).collect();
    let re_env = regex::Regex::new(r"(^|\s)(env)(\s|$)").expect("env regex");
    if let Some(m) = re_env.find(&cleaned) {
        let pos = m.start() + m.as_str().find("env").expect("env token") + 3;
        let mut out = cleaned; out.insert_str(pos, &format!(" {}", flags.join(" "))); out
    } else {
        format!("unset {}; {}", names.join(" "), cleaned.trim_start())
    }
}

fn record_seat_runtime_once(ctx: &HealContext, role: &str, env: &HashMap<String, String>) {
    let home = ctx.home_resolved(env).to_string_lossy().to_string();
    let probe_member: crate::seat_runtime::ProbeMemberFn = Arc::new(move |_, p| crate::seat_runtime::ProbeOverrides {
        home: Some(p.home.clone().or_else(|| Some(home.clone()))), ..Default::default()
    });
    let opts = crate::seat_runtime::PollOptions {
        env: Some(env.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
        home_dir: Some(ctx.home_resolved(env)), proc_root: Some(ctx.proc_root.clone()),
        terminal_io: Some(ctx.terminal_io.clone()), get_terminal: ctx.get_terminal.clone(), probe_member: Some(probe_member), ..Default::default()
    };
    let result = crate::seat_runtime::poll_project_seat_runtime(&ctx.root, &opts);
    if !result.ok { ctx.log(&format!("{role} 席位模型补记失败（忽略）"), &result.error.unwrap_or_default()); }
}

fn wrap_pane_launch_command(
    engine: Option<&str>,
    cmd: &str,
    pane_launcher: Option<&Path>,
) -> String {
    let Some(spec) = seat_env::get_engine_spec(engine.unwrap_or("")) else {
        return cmd.to_string();
    };
    let Some(launcher_name) = &spec.pane_launcher else {
        return cmd.to_string();
    };
    let Some(launcher_path) = pane_launcher else {
        return cmd.to_string();
    };
    let first_tok = split_exec_line_tokens(cmd.trim_start())
        .into_iter()
        .next()
        .unwrap_or_default();
    let base = launcher_name.rsplit('/').next().unwrap_or(launcher_name);
    let launcher_s = launcher_path.to_string_lossy().to_string();
    let is_match = first_tok == launcher_s
        || first_tok == *launcher_name
        || first_tok.rsplit('/').next() == Some(base)
        || first_tok.ends_with(&format!("/{base}"))
        || first_tok.ends_with(launcher_name.as_str());
    if is_match {
        cmd.to_string()
    } else {
        format!("{} {}", shell_single_quote(&launcher_s), cmd.trim_start())
    }
}

// ---------------------------------------------------------------------------
// mail inject apply/materialize (engines.mjs subset)
// ---------------------------------------------------------------------------

fn merge_mail_json(base: &Value, overlay: &Value) -> Value {
    match (base, overlay) {
        (Value::Array(a), Value::Array(b)) => {
            let mut out = a.clone();
            for item in b {
                if !out.contains(item) {
                    out.push(item.clone());
                }
            }
            Value::Array(out)
        }
        (Value::Object(a), Value::Object(b)) => {
            let mut out = a.clone();
            for (k, v) in b {
                match out.get(k).cloned() {
                    Some(existing) => {
                        out.insert(k.clone(), merge_mail_json(&existing, v));
                    }
                    None => {
                        out.insert(k.clone(), v.clone());
                    }
                }
            }
            Value::Object(out)
        }
        (_, overlay) => overlay.clone(),
    }
}

fn parse_settings_word(word: &str) -> Option<Value> {
    let direct: Value = serde_json::from_str(word).ok()?;
    direct.is_object().then_some(direct)
}

/// JS `unquoteMailShellWord`: chunkwise shell unquoting — single
/// quotes (incl. the `'\''` splice), double quotes with backslash
/// escapes, and bare backslash escapes anywhere in the word.
fn unquote_shell_word(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\'' {
            i += 1;
            while i < chars.len() && chars[i] != '\'' {
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }
        if ch == '"' {
            i += 1;
            while i < chars.len() && chars[i] != '"' {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    out.push(chars[i]);
                    i += 1;
                    continue;
                }
                out.push(chars[i]);
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// End of the shell word starting at `start` (JS
/// `MAIL_SHELL_WORD_RE_SRC` chunks: bare runs, `\x` escapes,
/// single-quoted and double-quoted segments). `None` when no word
/// chunk matches at `start`.
fn scan_shell_word_end(cmd: &str, start: usize) -> Option<usize> {
    let bytes = cmd.as_bytes();
    let mut idx = start;
    let mut consumed = false;
    while idx < bytes.len() {
        match bytes[idx] {
            b'\'' => {
                let Some(close) = cmd[idx + 1..].find('\'') else {
                    break;
                };
                idx = idx + 1 + close + 1;
                consumed = true;
            }
            b'"' => {
                let mut j = idx + 1;
                let mut closed = false;
                while j < bytes.len() {
                    if bytes[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'"' {
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if !closed {
                    break;
                }
                idx = j + 1;
                consumed = true;
            }
            b'\\' => {
                if idx + 1 >= bytes.len() {
                    break;
                }
                idx += 2;
                consumed = true;
            }
            b if (b as char).is_whitespace() => break,
            _ => {
                idx += cmd[idx..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                consumed = true;
            }
        }
    }
    consumed.then_some(idx)
}

/// Try every `--settings` token form anchored at `pos` (JS
/// `findMailSettingsTokens`: space form with bare/quoted flag,
/// `--settings=<word>`, and the quoted-equals forms
/// `'--settings=<word>'` / `"--settings=<word>"`).
fn try_settings_token_at(cmd: &str, pos: usize) -> Option<(usize, usize, String)> {
    let rest = &cmd[pos..];
    // Quoted-equals, single-quoted whole token.
    if let Some(content_and_tail) = rest.strip_prefix("'--settings=") {
        let close = content_and_tail.find('\'')?;
        let content = &content_and_tail[..close];
        let end = pos + "'--settings=".len() + close + 1;
        return Some((pos, end, format!("'{content}'")));
    }
    // Quoted-equals, double-quoted whole token (escapes preserved).
    if let Some(content_and_tail) = rest.strip_prefix("\"--settings=") {
        let bytes = content_and_tail.as_bytes();
        let mut j = 0usize;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                j += 2;
                continue;
            }
            if bytes[j] == b'"' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            return None;
        }
        let content = &content_and_tail[..j];
        let end = pos + "\"--settings=".len() + j + 1;
        return Some((pos, end, format!("\"{content}\"")));
    }
    // Equals form.
    if let Some(word_and_tail) = rest.strip_prefix("--settings=") {
        let word_start = pos + "--settings=".len();
        let end = scan_shell_word_end(cmd, word_start)?;
        return Some((pos, end, word_and_tail[..end - word_start].to_string()));
    }
    // Space form (bare or quoted flag).
    let flag_len = if rest.starts_with("--settings") {
        "--settings".len()
    } else if rest.starts_with("'--settings'") {
        "'--settings'".len()
    } else if rest.starts_with("\"--settings\"") {
        "\"--settings\"".len()
    } else {
        return None;
    };
    let mut j = pos + flag_len;
    let bytes = cmd.as_bytes();
    let ws_start = j;
    while j < bytes.len() && (bytes[j] as char).is_whitespace() {
        j += 1;
    }
    if j == ws_start {
        return None;
    }
    let end = scan_shell_word_end(cmd, j)?;
    Some((pos, end, cmd[j..end].to_string()))
}

/// Find `--settings <word>` / `--settings=<word>` tokens in a shell
/// command in every quoting form. Returns (start, end, word) spans.
fn find_mail_settings_tokens(cmd: &str) -> Vec<(usize, usize, String)> {
    let mut hits = Vec::new();
    let mut pos = 0usize;
    while pos < cmd.len() {
        let at_boundary = pos == 0
            || cmd[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_whitespace());
        if at_boundary && let Some(hit) = try_settings_token_at(cmd, pos) {
            pos = hit.1;
            hits.push(hit);
            continue;
        }
        pos += cmd[pos..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(1);
    }
    hits
}

fn strip_mail_forbidden_flags(cmd: &str, flags: &[String]) -> String {
    // JS strips `(^|\s)(flag|'flag'|"flag")(?=\s|$)` (keeping the
    // leading whitespace). The Rust regex crate has no look-ahead,
    // so the bounded-token removal is done by direct scanning: a
    // form matches only at start/after whitespace and only when
    // followed by whitespace/end.
    fn strip_bounded(input: &str, forms: &[String]) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        'outer: while !rest.is_empty() {
            for form in forms {
                if rest.starts_with(form.as_str()) {
                    let after = &rest[form.len()..];
                    if after.is_empty() || after.starts_with(char::is_whitespace) {
                        rest = after;
                        continue 'outer;
                    }
                }
            }
            let ch_len = rest.chars().next().expect("non-empty").len_utf8();
            out.push_str(&rest[..ch_len]);
            rest = &rest[ch_len..];
        }
        out
    }
    let mut out = cmd.to_string();
    for raw in flags {
        let flag = raw.trim();
        if flag.is_empty() {
            continue;
        }
        // Boundary guard: only strip token-start occurrences (the
        // preceding char in the running output must be whitespace
        // or start-of-string). Scanning is done per segment between
        // whitespace runs to keep that invariant exact.
        let forms = vec![flag.to_string(), format!("'{flag}'"), format!("\"{flag}\"")];
        let mut rebuilt = String::with_capacity(out.len());
        let mut segment_start = 0usize;
        let bytes = out.as_bytes();
        let mut idx = 0usize;
        while idx <= bytes.len() {
            if idx == bytes.len() || (bytes[idx] as char).is_whitespace() {
                let segment = &out[segment_start..idx];
                rebuilt.push_str(&strip_bounded(segment, &forms));
                if idx < bytes.len() {
                    // copy the single whitespace byte (ASCII in shell
                    // commands; multi-byte whitespace splits segment
                    // start at a char boundary either way)
                    let ch = out[idx..].chars().next().expect("ws");
                    rebuilt.push(ch);
                    segment_start = idx + ch.len_utf8();
                    idx = segment_start;
                    continue;
                }
                break;
            }
            idx += 1;
        }
        out = rebuilt;
        if flag == "--no-extensions" {
            // Also strip whole `--no-extensions=<word>` tokens (three
            // quoting forms), segment by segment.
            let mut segment_start = 0usize;
            let bytes = out.as_bytes();
            let mut rebuilt2 = String::with_capacity(out.len());
            let mut idx = 0usize;
            while idx <= bytes.len() {
                if idx == bytes.len() || (bytes[idx] as char).is_whitespace() {
                    let segment = &out[segment_start..idx];
                    let is_no_ext = segment.starts_with("--no-extensions=")
                        || segment.starts_with("'--no-extensions=")
                        || segment.starts_with("\"--no-extensions=");
                    if !is_no_ext {
                        rebuilt2.push_str(segment);
                    }
                    if idx < bytes.len() {
                        let ch = out[idx..].chars().next().expect("ws");
                        rebuilt2.push(ch);
                        segment_start = idx + ch.len_utf8();
                        idx = segment_start;
                        continue;
                    }
                    break;
                }
                idx += 1;
            }
            out = rebuilt2;
        }
    }
    out
}

/// JS `applyMailInjectToCommand` (settings deep-merge + env prefix +
/// argv append) over every `--settings` quoting form.
pub fn apply_mail_inject_to_command(cmd: &str, plan: &codinghub_engines::MailInjectPlan) -> String {
    if cmd.trim().is_empty() {
        return cmd.to_string();
    }
    let mut out = if plan.strip_flags.is_empty() {
        cmd.to_string()
    } else {
        strip_mail_forbidden_flags(cmd, &plan.strip_flags)
    };
    let mut append_tokens: Vec<String> = Vec::new();
    let mut inject_settings: Vec<String> = Vec::new();
    let skip_remote = split_exec_line_tokens(&out).iter().any(|t| {
        let t = t.trim_matches(';');
        proc_basename(t) == "codex-pane-launch.sh"
            || t == "--remote"
            || t.starts_with("--remote=")
    });
    let mut i = 0;
    while i < plan.argv.len() {
        let token = &plan.argv[i];
        if skip_remote && token == "--remote" {
            i += 2;
            continue;
        }
        if skip_remote && token.starts_with("--remote=") {
            i += 1;
            continue;
        }
        if token == "--settings" {
            if i + 1 < plan.argv.len() {
                inject_settings.push(plan.argv[i + 1].clone());
                i += 1;
            }
        } else if let Some(v) = token.strip_prefix("--settings=") {
            inject_settings.push(v.to_string());
        } else {
            append_tokens.push(token.clone());
        }
        i += 1;
    }
    if !inject_settings.is_empty() {
        let inject_objects: Vec<Value> = inject_settings
            .iter()
            .filter_map(|w| {
                parse_settings_word(w).or_else(|| parse_settings_word(&unquote_shell_word(w)))
            })
            .collect();
        let inject_merged = if inject_objects.is_empty() {
            None
        } else {
            inject_objects
                .iter()
                .fold(Value::Object(Map::new()), |acc, cur| {
                    merge_mail_json(&acc, cur)
                })
                .as_object()
                .cloned()
        };
        let hits = find_mail_settings_tokens(&out);
        let base_objects: Vec<Value> = hits
            .iter()
            .filter_map(|(_, _, w)| {
                parse_settings_word(w).or_else(|| parse_settings_word(&unquote_shell_word(w)))
            })
            .collect();
        if let Some(inject_merged) = inject_merged {
            if !hits.is_empty() && base_objects.len() == hits.len() {
                let base_merged = base_objects
                    .iter()
                    .fold(Value::Object(Map::new()), |acc, cur| {
                        merge_mail_json(&acc, cur)
                    });
                let merged = merge_mail_json(&Value::Object(inject_merged), &base_merged);
                let settings_token =
                    format!("--settings {}", shell_single_quote(&merged.to_string()));
                for (idx, (start, end, _)) in hits.iter().enumerate().rev() {
                    let replacement = if idx == 0 {
                        settings_token.clone()
                    } else {
                        String::new()
                    };
                    out = format!("{}{}{}", &out[..*start], replacement, &out[*end..]);
                }
            } else {
                out = format!(
                    "{out} --settings {}",
                    shell_single_quote(&Value::Object(inject_merged).to_string())
                );
            }
        } else {
            for setting in &inject_settings {
                out = format!("{out} --settings {}", shell_single_quote(setting));
            }
        }
    }
    if !append_tokens.is_empty() {
        out = format!(
            "{out} {}",
            append_tokens
                .iter()
                .map(|t| shell_single_quote(t))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    if !plan.env.is_empty() {
        let prefix = plan
            .env
            .iter()
            .map(|(k, v)| format!("{k}={}", shell_single_quote(v)))
            .collect::<Vec<_>>()
            .join(" ");
        const P: &str = "export PATH=\"$HOME/.local/bin:$PATH\"; ";
        out = match out.strip_prefix(P) { Some(rest) => format!("{P}{prefix} {rest}"), None => format!("{prefix} {out}") };
    }
    out
}

fn write_file_with_mode(target: &Path, content: &str, mode: u32) -> Result<(), String> {
    let parent = target.parent().unwrap_or(Path::new("."));
    let tmp = parent.join(format!(
        ".{}.tmp-{}-{}",
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into()),
        std::process::id(),
        traits::random_hex(8)
    ));
    let write = (|| -> Result<(), String> {
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(mode);
            let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
            f.write_all(content.as_bytes()).map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        {
            std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
        }
        std::fs::rename(&tmp, target).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(target, std::fs::Permissions::from_mode(mode));
        }
        Ok(())
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write
}

/// JS `materializeMailInjectFiles(files, cwd)`: escape-checked,
/// deduped, mode-preserving atomic writes. Returns written targets;
/// a path escape is an error (JS throws; heal catches upstream).
pub fn materialize_mail_inject_files(
    files: &[codinghub_engines::MailInjectFile],
    cwd: &Path,
) -> Result<Vec<PathBuf>, String> {
    let root = traits::resolve_absolute(cwd);
    let mut written: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for file in files {
        let rel = file.path.trim();
        if rel.is_empty() {
            continue;
        }
        let target = traits::resolve_absolute(&root.join(rel));
        if target == root || !target.starts_with(&root) {
            return Err(format!("mail_inject_path_escape:{rel}"));
        }
        if !seen.insert(target.clone()) {
            continue;
        }
        let mode = if file.mode > 0 { file.mode } else { 0o644 };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        write_file_with_mode(&target, &file.content, mode)?;
        written.push(target);
    }
    Ok(written)
}

// ---------------------------------------------------------------------------
// healMember / recycleMember context
// ---------------------------------------------------------------------------

/// Log sink (JS `onLog(eventName, detail)`).
pub type OnLogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;
/// Observation provider (JS `hcGet`).
pub type GetTerminalFn = Arc<dyn Fn(&str) -> Option<TerminalObservation> + Send + Sync>;
/// Corpse-scan terminal lister (JS `hc ls --all`).
pub type ListCorpsesFn = Arc<dyn Fn() -> Vec<CorpseTerminal> + Send + Sync>;
/// Runtime resolver (JS `resolveResumeRuntimeConfig` seam).
pub type ResolveRuntimeFn = Arc<
    dyn Fn(&str, &ReviveRuntimeProbe, &HashMap<String, String>) -> RuntimeOverride + Send + Sync,
>;

/// Probe handed to an injected runtime resolver.
#[derive(Debug, Clone, Default)]
pub struct ReviveRuntimeProbe {
    /// Native session id.
    pub native_id: Option<String>,
    /// Foreground argv tokens.
    pub fg_argv: Vec<String>,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Terminal pid.
    pub term_pid: Option<i64>,
    /// Working directory.
    pub cwd: Option<String>,
    /// Home candidate.
    pub home: Option<String>,
    /// Claude config dir candidate.
    pub config_dir: Option<PathBuf>,
    /// Session jsonl path candidate.
    pub jsonl_path: Option<PathBuf>,
    /// Screen text.
    pub screen_text: String,
    /// Proc root.
    pub proc_root: PathBuf,
}

/// omp config snapshot (JS `captureOmpConfigSnapshot` shape, reduced).
#[derive(Debug, Clone, PartialEq)]
pub struct OmpSnapshot {
    /// Resolved config path.
    pub config_path: String,
    /// Whether the file existed at capture.
    pub existed: bool,
    /// File bytes (base64 in JS; raw bytes here).
    pub content: Option<Vec<u8>>,
    /// SHA-256 hex of the captured bytes.
    pub sha256: Option<String>,
    /// File mode (`0o777` mask).
    pub mode: Option<u32>,
    /// Capture error text, when any.
    pub error: Option<String>,
}

/// omp snapshot capture seam (JS `deps.captureOmpConfigSnapshot`).
pub type CaptureOmpFn = Arc<dyn Fn(Option<&str>, Option<&str>) -> OmpSnapshot + Send + Sync>;
/// omp snapshot restore outcome (JS `{ok?, changed?, error?}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmpRestoreOutcome {
    /// Whether the restore succeeded.
    pub ok: bool,
    /// Whether the file changed back.
    pub changed: bool,
    /// Failure text.
    pub error: Option<String>,
}
/// omp snapshot restore seam (JS `deps.restoreOmpConfigSnapshot`).
pub type RestoreOmpFn =
    Arc<dyn Fn(&OmpSnapshot) -> Result<OmpRestoreOutcome, String> + Send + Sync>;

fn default_capture_omp(config_path: Option<&str>, home: Option<&str>) -> OmpSnapshot {
    let resolved = codinghub_engines::resolve_omp_config_path(
        None,
        home.map(Path::new),
        config_path.map(Path::new),
    );
    use sha2::Digest;
    let mut snap = OmpSnapshot {
        config_path: resolved.clone(),
        existed: false,
        content: None,
        sha256: None,
        mode: None,
        error: None,
    };
    match std::fs::metadata(&resolved) {
        Ok(st) => {
            if !st.is_file() {
                snap.error = Some("config.yml 不是普通文件".to_string());
                return snap;
            }
            match std::fs::read(&resolved) {
                Ok(bytes) => {
                    snap.sha256 = Some(format!("{:x}", sha2::Sha256::digest(&bytes)));
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        snap.mode = Some(st.permissions().mode() & 0o777);
                    }
                    snap.existed = true;
                    snap.content = Some(bytes);
                    snap
                }
                Err(e) => {
                    snap.error = Some(e.to_string());
                    snap
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => snap,
        Err(e) => {
            snap.error = Some(e.to_string());
            snap
        }
    }
}

fn default_restore_omp(snap: &OmpSnapshot) -> Result<OmpRestoreOutcome, String> {
    use sha2::Digest;
    if snap.config_path.is_empty() {
        return Ok(OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some("无效的 omp 配置快照".to_string()),
        });
    }
    if let Some(err) = &snap.error {
        return Ok(OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some(err.clone()),
        });
    }
    let path = PathBuf::from(&snap.config_path);
    let current = std::fs::read(&path).ok();
    if !snap.existed {
        if current.is_some() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
            return Ok(OmpRestoreOutcome {
                ok: true,
                changed: true,
                error: None,
            });
        }
        return Ok(OmpRestoreOutcome {
            ok: true,
            changed: false,
            error: None,
        });
    }
    let Some(want_sha) = &snap.sha256 else {
        return Ok(OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some("快照缺少原文件 SHA-256".to_string()),
        });
    };
    let Some(content) = &snap.content else {
        return Ok(OmpRestoreOutcome {
            ok: false,
            changed: false,
            error: Some("快照缺少原文件内容".to_string()),
        });
    };
    let cur_sha = current
        .as_ref()
        .map(|b| format!("{:x}", sha2::Sha256::digest(b)));
    if cur_sha.as_deref() != Some(want_sha.as_str()) {
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            ".config.yml.restore-{}-{}",
            std::process::id(),
            traits::now_ms()
        ));
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true)
                .create_new(true)
                .mode(snap.mode.unwrap_or(0o600));
            let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
            f.write_all(content).map_err(|e| e.to_string())?;
        }
        #[cfg(not(unix))]
        std::fs::write(&tmp, content).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })?;
        return Ok(OmpRestoreOutcome {
            ok: true,
            changed: true,
            error: None,
        });
    }
    Ok(OmpRestoreOutcome {
        ok: true,
        changed: false,
        error: None,
    })
}

/// Mail-inject command transform seam (JS `applyMailInjectToCommand` override).
pub type MailInjectTransformFn =
    Arc<dyn Fn(&str, &codinghub_engines::MailInjectPlan) -> String + Send + Sync>;
/// Respawn notification hook type (JS mail.mjs reset seam).
pub type RespawnNotifyFn = Arc<dyn Fn(&Path, &str, i64) + Send + Sync>;
/// Pane-launcher resolver seam (JS `resolvePaneLauncher`).
pub type PaneLauncherResolverFn = Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// Shared heal/recycle context (JS `ctx` + `ctx.deps` seams).
#[derive(Clone)]
pub struct HealContext {
    /// Project root.
    pub root: PathBuf,
    /// All local members (corpse-scan exclusion source).
    pub members: Vec<RosterMember>,
    /// Pre-parsed roster when the caller already has one.
    pub roster: Option<Roster>,
    /// Full-access launch (`fullAccess`, default true).
    pub full_access: bool,
    /// Used corpse addresses shared across a batch (JS `usedCorpses`).
    pub used_corpses: Arc<Mutex<HashSet<String>>>,
    /// Log sink.
    pub on_log: OnLogFn,
    /// Skip the paused check (JS `ignoreHold`).
    pub ignore_hold: bool,
    /// Skip the revive lock (JS `skipLock`).
    pub skip_lock: bool,
    /// Watchdog takeover retry allowance (JS `allowRotatingRetry`).
    pub allow_rotating_retry: bool,
    /// Environment map (`None` = per-call process snapshot).
    pub env: Option<HashMap<String, String>>,
    /// Home dir override.
    pub home_dir: Option<PathBuf>,
    /// Proc root (default `/proc`).
    pub proc_root: PathBuf,
    /// Terminal gateway for send/start/stop/read (required).
    pub terminal_io: Arc<dyn TerminalIo>,
    /// Observation provider (JS `hcGet`).
    pub get_terminal: Option<GetTerminalFn>,
    /// Corpse-scan lister (JS `hc ls --all`); absent falls back to
    /// the terminal gateway's list.
    pub list_corpses: Option<ListCorpsesFn>,
    /// Label setter (JS `hc label`).
    pub set_label: Option<seat_env::SetLabelFn>,
    /// Keys sender (draft clear + post-resume keys).
    pub send_keys: Option<SendKeysFn>,
    /// PTY reset override (JS rotate `resetShellPty` deps).
    pub reset_pty: Option<ResetPtyFn>,
    /// Sleep override (JS `Atomics.wait`); tests inject instant.
    pub sleep_ms: Option<SleepFn>,
    /// Persisted seat-env rows when the caller has them (watchdog).
    pub seat_envs: Option<Vec<SeatEnv>>,
    /// Seat-env refresh switch (JS `ctx.seatEnvSync`).
    pub seat_env_sync: Option<bool>,
    /// Pre-resolved resume runtime (JS `ctx.resumeRuntime`).
    pub resume_runtime: Option<RuntimeOverride>,
    /// Runtime resolver override.
    pub resolve_runtime: Option<ResolveRuntimeFn>,
    /// Native-file probe override.
    pub native_file_exists: Option<NativeFileExistsFn>,
    /// Native-process probe override.
    pub native_process_alive: Option<NativeProcessAliveFn>,
    /// Native-cwd resolver override.
    pub native_cwd: Option<NativeCwdFn>,
    /// Keyring probe override.
    pub probe_keyring_locked: Option<ProbeKeyringFn>,
    /// omp capture override.
    pub capture_omp_snapshot: Option<CaptureOmpFn>,
    /// omp restore override.
    pub restore_omp_snapshot: Option<RestoreOmpFn>,
    /// omp guard testable switch (JS `ctx.ompConfigGuard`).
    pub omp_config_guard: Option<bool>,
    /// Explicit mail-inject plan (JS `ctx.mailInject` when given).
    pub mail_inject: Option<codinghub_engines::MailInjectPlan>,
    /// Mail-inject transform override.
    pub mail_inject_transform: Option<MailInjectTransformFn>,
    /// Auto-assemble mail inject at all (JS `ctx.enableMailInject !== false`).
    pub enable_mail_inject: Option<bool>,
    /// Respawn notification reset hook (JS mail.mjs
    /// `resetSeatNotificationsOnSessionChange`; supplied by the mail
    /// assembly, silent no-op when absent).
    pub on_respawn_notify: Option<RespawnNotifyFn>,
    /// Rotate settings for the lifecycle probe.
    pub rotate_settings: Option<RotateSettings>,
    /// Deploy shims dir override.
    pub shims_dir: Option<PathBuf>,
    /// Pane-launcher resolver override.
    pub pane_launcher_resolver: Option<PaneLauncherResolverFn>,
}

impl HealContext {
    /// Fully wired heal context: the terminal gateway is a required
    /// argument, and the library-internal probes default to their
    /// real implementations — busctl keyring probe, omp
    /// capture/restore, and label/keys through the gateway. Native
    /// file/process/cwd probes fall back to this crate's real
    /// implementations at the call sites when left `None`.
    pub fn new(terminal_io: Arc<dyn TerminalIo>, full_access: bool) -> Self {
        let label_io = terminal_io.clone();
        let keys_io = terminal_io.clone();
        Self {
            root: PathBuf::new(),
            members: Vec::new(),
            roster: None,
            full_access,
            used_corpses: Arc::new(Mutex::new(HashSet::new())),
            on_log: Arc::new(|_, _| {}),
            ignore_hold: false,
            skip_lock: false,
            allow_rotating_retry: false,
            env: None,
            home_dir: None,
            proc_root: PathBuf::from("/proc"),
            terminal_io,
            get_terminal: None,
            list_corpses: None,
            set_label: Some(Arc::new(move |term: &str, key: &str, value: &str| {
                match label_io.set_label(term, key, value) {
                    Ok(()) => LabelSetResult::success(),
                    Err(e) => LabelSetResult::failure(&e.message),
                }
            })),
            send_keys: Some(Arc::new(move |term: &str, key: &str| {
                let _ = keys_io.send_keys(term, key);
            })),
            reset_pty: None,
            sleep_ms: None,
            seat_envs: None,
            seat_env_sync: None,
            resume_runtime: None,
            resolve_runtime: None,
            native_file_exists: None,
            native_process_alive: None,
            native_cwd: None,
            probe_keyring_locked: Some(Arc::new(default_probe_agy_keyring_locked)),
            // C1475 §4.6: omp capture/restore seams stay `None`
            // by default — `Some(..)` means the caller injected
            // them (JS `typeof deps.captureOmpConfigSnapshot ===
            // 'function'` testable-guard signal). The real default
            // implementations are used at the call sites whenever
            // the guard is enabled without an injection.
            capture_omp_snapshot: None,
            restore_omp_snapshot: None,
            omp_config_guard: None,
            mail_inject: None,
            mail_inject_transform: None,
            enable_mail_inject: None,
            on_respawn_notify: None,
            rotate_settings: None,
            shims_dir: None,
            pane_launcher_resolver: None,
        }
    }

    /// Whether a caller injected a custom `hc` observation seam
    /// (JS `ctx.hc`): gates the omp guard and mail-inject
    /// auto-assembly exactly like the JS `!ctx?.hc` checks. The
    /// mandatory `TerminalIo` gateway alone does not count.
    fn has_injected_hc(&self) -> bool {
        self.get_terminal.is_some() || self.list_corpses.is_some()
    }
}

impl HealContext {
    /// Environment map for this operation.
    pub fn env_map(&self) -> HashMap<String, String> {
        match &self.env {
            Some(env) => env.clone(),
            None => crate::test_guard::process_env(),
        }
    }
    fn home_resolved(&self, env: &HashMap<String, String>) -> PathBuf {
        self.home_dir
            .clone()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| crate::test_guard::home_dir_path(Some(env)))
    }
    fn log(&self, event: &str, detail: &str) {
        (self.on_log)(event, detail);
    }
    fn sleep(&self, ms: i64) {
        sleep_for(&self.sleep_ms, ms);
    }
    pub(crate) fn get_terminal(&self, root: &Path, term: &str) -> Option<TerminalObservation> {
        if let Some(get) = &self.get_terminal {
            return get(term);
        }
        // Direct single-terminal fetch first (JS `hc get`); the list
        // is only a fallback for backends without a get channel.
        if let Ok(Some(snap)) = self.terminal_io.get_terminal(term) {
            let mut obs = crate::watchdog::observation_from_snapshot(Some(&snap));
            if obs.state.is_none() {
                obs.state = Some(if snap.live {
                    "live".to_string()
                } else {
                    "dead".to_string()
                });
            }
            return Some(obs);
        }
        let snapshots = self.terminal_io.list_terminals(root).ok()?;
        let snap = snapshots.iter().find(|s| {
            s.hc_term == term
                || s.address.as_deref() == Some(term)
                || s.name.as_deref() == Some(term)
        })?;
        let mut obs = crate::watchdog::observation_from_snapshot(Some(snap));
        if obs.state.is_none() {
            obs.state = Some(if snap.live {
                "live".to_string()
            } else {
                "dead".to_string()
            });
        }
        Some(obs)
    }
    fn list_corpses(&self, root: &Path) -> Vec<CorpseTerminal> {
        if let Some(list) = &self.list_corpses {
            return list();
        }
        let Ok(snapshots) = self.terminal_io.list_terminals(root) else {
            return Vec::new();
        };
        snapshots
            .into_iter()
            .map(|s| CorpseTerminal {
                name: s.name.clone(),
                address: s.address.clone().or(Some(s.hc_term.clone())),
                cwd: s
                    .cwd
                    .as_ref()
                    .map(|p| p.to_string_lossy().to_string())
                    .or_else(|| s.env.get("PWD").cloned()),
                state: Some(if s.live {
                    "live".to_string()
                } else {
                    s.state.clone().unwrap_or_else(|| "dead".to_string())
                }),
                fg_argv: if !s.fg_argv.is_empty() {
                    s.fg_argv.join(" ")
                } else {
                    s.argv.join(" ")
                },
                labels: {
                    let mut labels = s.labels.clone();
                    for (k, v) in &s.env {
                        if let Some(stripped) = k.strip_prefix("label.") {
                            labels.entry(stripped.to_string()).or_insert_with(|| v.clone());
                        }
                    }
                    labels
                },
            })
            .collect()
    }
    fn set_label(&self, term: &str, key: &str, value: &str) -> LabelSetResult {
        match &self.set_label {
            Some(set) => set(term, key, value),
            None => LabelSetResult::failure("label setter not configured"),
        }
    }
    fn lifecycle_state(&self, role: &str, labels: &BTreeMap<String, String>) -> Option<String> {
        let settings = effective_rotate_settings(
            self.rotate_settings.as_ref(),
            &self.env_map(),
        );
        member_lifecycle_state_with(
            Some(&self.root),
            Some(role),
            labels,
            &settings,
            traits::now_ms(),
            &self.proc_root,
        )
    }
    fn resolve_runtime(
        &self,
        engine: &str,
        probe: &ReviveRuntimeProbe,
        env: &HashMap<String, String>,
    ) -> RuntimeOverride {
        if let Some(resolve) = &self.resolve_runtime {
            return resolve(engine, probe, env);
        }
        let env_btree: BTreeMap<String, String> =
            env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let result = codinghub_engines::resolve_resume_runtime_config(
            engine,
            &codinghub_engines::ResumeRuntimeProbe {
                fg_pid: probe.fg_pid.and_then(|p| u32::try_from(p).ok()),
                term_pid: probe.term_pid.and_then(|p| u32::try_from(p).ok()),
                fg_argv: probe.fg_argv.clone(),
                screen_text: Some(probe.screen_text.clone()),
                config_dir: probe.config_dir.clone(),
                home: probe.home.as_deref().map(PathBuf::from),
                proc_root: Some(probe.proc_root.clone()),
                env: Some(env_btree),
                session_id: probe.native_id.clone(),
                cwd: Some(probe.cwd.as_deref().map(PathBuf::from).filter(|p| p.join("work/runtime/seat-runtime.json").exists()).unwrap_or_else(|| self.root.clone())),
                jsonl_path: probe.jsonl_path.clone(),
                read_settings: true,
                ..Default::default()
            },
        );
        RuntimeOverride::from(&result)
    }
    fn native_file(&self, engine: Option<&str>, native: Option<&str>, probe: &NativeProbe) -> bool {
        match &self.native_file_exists {
            Some(f) => f(engine.unwrap_or(""), native, probe),
            None => native_file_exists(engine, native, probe),
        }
    }
    fn native_alive(
        &self,
        engine: Option<&str>,
        native: Option<&str>,
        probe: &NativeProbe,
    ) -> bool {
        match &self.native_process_alive {
            Some(f) => f(engine.unwrap_or(""), native, probe),
            None => native_process_alive(engine, native, probe),
        }
    }
    fn native_cwd_resolve_with_probe(
        &self,
        engine: Option<&str>,
        native: Option<&str>,
        probe: &NativeProbe,
    ) -> Option<String> {
        match &self.native_cwd {
            Some(f) => f(engine.unwrap_or(""), native),
            None => native_cwd_with_probe(engine, native, Some(probe)),
        }
    }
}

/// Heal/recycle outcome (JS `{ok, reason, detail, term?}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HealOutcome {
    /// Whether the seat came back.
    pub ok: bool,
    /// JS `reason` tag.
    pub reason: String,
    /// Human-readable detail.
    pub detail: String,
    /// Resulting terminal id when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub term: Option<String>,
}

fn resolve_persisted_seat_env(obs: &ReviveMemberObs, ctx: &HealContext) -> Option<SeatEnv> {
    let name = if !obs.member.name.is_empty() {
        obs.member.name.clone()
    } else {
        obs.member.role.clone()
    };
    if name.is_empty() {
        return None;
    }
    let env = ctx.env_map();
    let home = ctx.home_resolved(&env);
    let source = match &ctx.seat_envs {
        Some(list) => seat_env::PersistedSeatEnvSource::SeatEnvs(list.clone()),
        None => seat_env::PersistedSeatEnvSource::Root(ctx.root.clone()),
    };
    seat_env::find_persisted_seat_env(
        &source,
        Some(&name),
        obs.member.engine.as_deref(),
        obs.member.native_id.as_deref(),
        &home,
        &env,
    )
}

fn seat_env_refresh_enabled(ctx: &HealContext, env: &HashMap<String, String>) -> bool {
    if let Some(v) = ctx.seat_env_sync {
        return v;
    }
    !env.contains_key("HC_BIN") && !crate::test_guard::is_test_mode(Some(env))
}

fn refresh_seat_env_after_respawn(
    ctx: &HealContext,
    role: &str,
    engine: Option<&str>,
    native_id: Option<&str>,
    term: &str,
    persisted: Option<&SeatEnv>,
) {
    let env = ctx.env_map();
    if !seat_env_refresh_enabled(ctx, &env) {
        return;
    }
    let Some(engine) = engine.filter(|e| !e.is_empty()) else {
        return;
    };
    let home = ctx.home_resolved(&env);
    let info = ctx.get_terminal(&ctx.root, term);
    let member = RosterMember {
        role: role.to_string(),
        name: role.to_string(),
        engine: Some(engine.to_string()),
        native_id: native_id.map(str::to_string),
        ..Default::default()
    };
    let probe_opts = seat_env::ProbeOptions {
        home_dir: Some(home.clone()),
        proc_root: Some(ctx.proc_root.clone()),
        read_proc_env_var: None,
    };
    let mut entry = info
        .as_ref()
        .and_then(|g| seat_env::probe_live_seat_env(&member, g, &probe_opts, &env));
    if let Some(e) = &mut entry
        && e.account_home.is_none()
        && e.instance_dir.is_none()
        && let Some(p) = persisted
    {
        e.account_home = p.account_home.clone();
        e.instance_dir = p.instance_dir.clone();
    }
    let entry = match entry {
        Some(e) => e,
        None => match persisted {
            Some(p) => seat_env::ProbedSeatEnv {
                name: role.to_string(),
                engine: engine.to_string(),
                native_id: native_id
                    .map(str::to_string)
                    .unwrap_or_else(|| "—".to_string()),
                account_home: p.account_home.clone(),
                instance_dir: p.instance_dir.clone(),
            },
            None => return,
        },
    };
    match roster::upsert_roster_seat_env_with_env(
        &ctx.root,
        &[SeatEnv::from(entry)],
        &roster::UpsertSeatEnvOptions {
            home_dir: Some(home),
        },
        &env,
    ) {
        Ok(res) => {
            if res.changed {
                ctx.log(
                    &format!("{role} 席位环境回写"),
                    &format!("{} 条（{engine}）", res.count),
                );
            }
        }
        Err(e) => {
            let msg = e.to_string();
            let cut: String = msg.chars().take(160).collect();
            ctx.log(&format!("{role} 席位环境刷新失败"), &cut);
        }
    }
}

fn is_api_dedicated_account_home(dir: Option<&str>) -> bool {
    match dir {
        Some(d) if !d.is_empty() => {
            let trimmed = d.trim_end_matches(['/', '\\']);
            Path::new(trimmed)
                .file_name()
                .is_some_and(|n| n == "account-api")
        }
        _ => false,
    }
}

fn slice_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// JS omp guard enable condition (revive.mjs:1003-1007):
/// `(!HC_BIN && !ctx.hc) || testableGuard`, where testable means an
/// explicit guard switch or a caller-injected capture seam. The
/// library's own default capture (installed at the call site when
/// `capture_omp_snapshot` is `None`) never counts as testable, so
/// the guard is not permanently on (C1475 §4.6).
pub fn omp_guard_enabled(
    omp_config_guard: Option<bool>,
    has_injected_capture: bool,
    env_has_hc_bin: bool,
    has_injected_hc: bool,
) -> bool {
    omp_config_guard == Some(true)
        || has_injected_capture
        || (!env_has_hc_bin && !has_injected_hc)
}

struct OmpGuard {
    snapshot: Option<OmpSnapshot>,
    enabled: bool,
    path: Option<String>,
    home: Option<String>,
}

impl OmpGuard {
    fn restore(&mut self, ctx: &HealContext, role: &str) {
        let Some(snap) = self.snapshot.take() else {
            return;
        };
        let restore_fn: RestoreOmpFn = match &ctx.restore_omp_snapshot {
            Some(f) => f.clone(),
            None => Arc::new(default_restore_omp),
        };
        match restore_fn(&snap) {
            Ok(res) if !res.ok => {
                let msg = res.error.clone().unwrap_or_else(|| "unknown".to_string());
                ctx.log(
                    &format!("{role} omp config.yml 还原失败"),
                    &slice_chars(&msg, 160),
                );
            }
            Ok(res) if res.changed => {
                ctx.log(
                    &format!("{role} omp config.yml 已还原"),
                    "用户默认模型未被 --model 改写",
                );
            }
            Ok(_) => {}
            Err(e) => {
                ctx.log(
                    &format!("{role} omp config.yml 还原失败"),
                    &slice_chars(&e, 160),
                );
            }
        }
    }
    fn capture(&mut self, ctx: &HealContext, role: &str, lock: &mut ReviveLock) {
        lock.renew();
        if !self.enabled || self.snapshot.is_some() {
            return;
        }
        let capture_fn: CaptureOmpFn = match &ctx.capture_omp_snapshot {
            Some(f) => f.clone(),
            None => Arc::new(default_capture_omp),
        };
        let snap = capture_fn(self.path.as_deref(), self.home.as_deref());
        if let Some(err) = &snap.error {
            ctx.log(
                &format!("{role} omp config.yml 快照失败（降级继续）"),
                &slice_chars(err, 160),
            );
        }
        self.snapshot = Some(snap);
    }
}

/// JS `verifyEngineStartup` (internal): poll until the engine is
/// observably up; idle-shell fallback inspects the pane text.
fn verify_engine_startup(
    term: &str,
    obs: &ReviveMemberObs,
    probe: &NativeProbe,
    ctx: &HealContext,
) -> Result<(), String> {
    let env = ctx.env_map();
    let max_polls: i64 = env
        .get("REVIVE_STARTUP_POLLS")
        .and_then(|s| crate::traits::js_parse_number_string(s))
        .map(|v| v as i64)
        .unwrap_or(32);
    let poll_ms: i64 = env
        .get("REVIVE_STARTUP_POLL_MS")
        .and_then(|s| crate::traits::js_parse_number_string(s))
        .map(|v| v as i64)
        .unwrap_or(250);
    let mut agy_fg_wait_ms: i64 = 0;
    for _ in 0..max_polls {
        let g = ctx.get_terminal(&ctx.root, term);
        let (error, state, status_present, status_state, fg) = match &g {
            Some(g) => (
                g.error,
                g.state.clone(),
                g.status_present,
                g.status_state.clone(),
                g.fg_argv.join(" "),
            ),
            None => (true, None, false, None, String::new()),
        };
        if error || state.as_deref() != Some("live") {
            return Err(format!(
                "终端 {term} 在拉起期间退出（{}）",
                if error {
                    "error".to_string()
                } else {
                    state.unwrap_or_else(|| "dead".to_string())
                }
            ));
        }
        if let Some(obs_g) = g.as_ref() {
            if revive_probe::is_trust_block_status(obs_g.status_state.as_deref(), &obs_g.status_msg) {
                return Err(BLOCKED_DIR_TRUST_REASON.to_string());
            }
            if obs.engine() == Some("agy") {
                let screen = obs_g.screen.clone().unwrap_or_else(|| {
                    crate::seat_runtime::read_terminal_screen_text(Some(term), Some(ctx.terminal_io.as_ref()))
                });
                if revive_probe::is_trust_block_observation(obs.engine(), Some(obs_g), &screen) {
                    return Err(BLOCKED_DIR_TRUST_REASON.to_string());
                }
            }
        }
        if obs.engine() == Some("agy") {
            if status_present && status_state.as_deref() != Some("blocked") { return Ok(()); }
            if seat_env::is_engine_argv(&fg) || ctx.native_alive(obs.engine(), obs.native_id(), probe) {
                agy_fg_wait_ms += poll_ms.max(250);
                if agy_fg_wait_ms >= 5_000 { return Ok(()); }
            }
        } else if status_present
            || seat_env::is_engine_argv(&fg)
            || ctx.native_alive(obs.engine(), obs.native_id(), probe)
        {
            return Ok(());
        }
        if poll_ms > 0 {
            ctx.sleep(poll_ms);
        }
    }
    let g = ctx.get_terminal(&ctx.root, term);
    let (error, state, fg) = match &g {
        Some(g) => (g.error, g.state.clone(), g.fg_argv.join(" ")),
        None => (true, None, String::new()),
    };
    if error || state.as_deref() != Some("live") {
        return Err(format!(
            "终端 {term} 已失联（{}）",
            if error {
                "error".to_string()
            } else {
                state.unwrap_or_else(|| "dead".to_string())
            }
        ));
    }
    if seat_env::is_idle_shell(&fg) {
        let raw = crate::seat_runtime::read_terminal_screen_text(
            Some(term),
            Some(ctx.terminal_io.as_ref()),
        );
        let clean = crate::watchdog::strip_ansi(&raw);
        let clean = clean.trim();
        let lines: Vec<&str> = clean.lines().collect();
        let start = lines.len().saturating_sub(2);
        let tail = lines[start..].join(" ");
        return Err(format!(
            "resume 命令执行失败并退回空闲 shell（{}）",
            if tail.is_empty() {
                "引擎未上线".to_string()
            } else {
                slice_chars(&tail, 80)
            }
        ));
    }
    Ok(())
}

fn agy_transcript_path(probe: &NativeProbe, native_id: &str) -> Option<PathBuf> {
    let nid = native_id.trim();
    if nid.is_empty() || matches!(nid, "?" | "—") { return None; }
    let host = probe.host_home.clone().unwrap_or_else(|| PathBuf::from(crate::test_guard::home_dir_path(None)));
    let rel = Path::new(".gemini/antigravity-cli/brain").join(nid).join(".system_generated/logs/transcript_full.jsonl");
    let cands: Vec<PathBuf> = [probe.agy_home.clone(), probe.home.clone(), Some(host.to_string_lossy().to_string())].into_iter().flatten().filter(|h| !h.trim().is_empty()).map(|h| PathBuf::from(h).join(&rel)).collect();
    cands.iter().find(|p| p.exists()).cloned().or_else(|| cands.into_iter().next())
}

fn agy_send_and_read_model(term: &str, prompt: &str, transcript: Option<&Path>, ctx: &HealContext) -> Option<String> {
    let pre_len = transcript.and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
    let _ = ctx.terminal_io.write_terminal(term, prompt); let _ = ctx.terminal_io.send_keys(term, "enter");
    let path = transcript.filter(|p| p.exists())?;
    let start = usize::try_from(pre_len).ok()?;
    for i in 0..60 {
        let bytes = std::fs::read(path).ok()?;
        if bytes.len() > start {
            let text = String::from_utf8_lossy(&bytes[start..]);
            let mut model = None;
            for line in text.lines() {
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                if v.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
                    && let Some(m) = v.get("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty())
                { model = Some(m.to_string()); }
            }
            if model.is_some() { return model; }
        }
        if i < 59 { ctx.sleep(250); }
    }
    None
}

fn agy_wait_ready(term: &str, ctx: &HealContext, env: &HashMap<String, String>) {
    let r = wait_for_engine_ready(term, "agy", &WaitReadyOptions {
        get_terminal: ctx.get_terminal.clone(), terminal_io: Some(ctx.terminal_io.clone()), project_root: Some(ctx.root.clone()),
        sleep_ms: ctx.sleep_ms.clone(), env: Some(env.clone()), ..Default::default()
    });
    if r.ready && !crate::test_guard::is_test_mode(Some(env)) { ctx.sleep(4_500); }
}

fn restart_agy_process(term: &str, launch_cmd: &str, obs: &ReviveMemberObs, probe: &NativeProbe, ctx: &HealContext, env: &HashMap<String, String>) {
    if let Some(g) = ctx.get_terminal(&ctx.root, term)
        && let Some(pid) = g.fg_pid.filter(|p| *p > 1 && *p != std::process::id() as i64 && Some(*p) != g.pid)
        && !crate::test_guard::is_test_mode(Some(env))
    {
        let _ = crate::rotate::default_signal_pid(pid, "SIGTERM");
        ctx.sleep(500);
    }
    let sent = send_shell_command_clean(term, launch_cmd, ctx.terminal_io.as_ref(), &SendShellOptions {
        env: Some(env.clone()), proc_root: Some(ctx.proc_root.clone()), reset_pty: ctx.reset_pty.clone(), send_keys: ctx.send_keys.clone(), require_no_live_agent: false, ..Default::default()
    });
    if sent.status != 0 { let _ = ctx.terminal_io.write_terminal(term, launch_cmd); }
    agy_wait_ready(term, ctx, env);
    let _ = verify_engine_startup(term, obs, probe, ctx);
}

fn report_agy_model_degraded(role: &str, term: &str, model: &str, ctx: &HealContext) {
    ctx.log(&format!("{role} agy 布防后模型退化"), &format!("term={term} model={model}（已自动重启 1 次仍退化）"));
    let req = crate::rotate::lock::EnqueueMailReq {
        from: role.to_string(), to: "leader".to_string(), mail_type: Some("revive_alert".to_string()), system: true, system_code: Some("revive_alert".to_string()),
        signed: format!("{role} agy 复活布防首句后模型退化为 {model}（gemini-pro-orchestrator），已自动终止并按 launch_cmd 重启 1 次仍退化；请人工介入检查模型交接。"), ..Default::default()
    };
    match crate::rotate::lock::enqueue_mail_record(&ctx.root, &req) {
        Ok(_) => { let _ = crate::rotate::lock::kick_mail_file(&ctx.root, "leader"); }
        Err(e) => ctx.log(&format!("{role} 报 leader 失败"), &slice_chars(&e, 160)),
    }
}

fn deliver_agy_watch_prompt(term: &str, role: &str, launch_cmd: &str, prompt: &str, obs: &ReviveMemberObs, probe: &NativeProbe, ctx: &HealContext, env: &HashMap<String, String>) {
    agy_wait_ready(term, ctx, env);
    let path = obs.native_id().and_then(|nid| agy_transcript_path(probe, nid));
    let Some(first) = agy_send_and_read_model(term, prompt, path.as_deref(), ctx) else { return; };
    if !first.starts_with("gemini-pro-orchestrator") { return; }
    ctx.log(&format!("{role} agy 布防后模型退化"), &format!("term={term} model={first}，自动重启 1 次"));
    restart_agy_process(term, launch_cmd, obs, probe, ctx, env);
    let Some(second) = agy_send_and_read_model(term, prompt, path.as_deref(), ctx) else { return; };
    if second.starts_with("gemini-pro-orchestrator") { report_agy_model_degraded(role, term, &second, ctx); }
}

fn post_resume_keys(engine: Option<&str>, term: &str, ctx: &HealContext) {
    let Some(spec) = seat_env::get_engine_spec(engine.unwrap_or("")) else {
        return;
    };
    if spec.post_resume_keys.is_empty() {
        return;
    }
    if spec.post_resume_wait_ms > 0 {
        ctx.sleep(spec.post_resume_wait_ms);
    }
    // Post-resume keys (e.g. codex `down`+`enter`) must be sent:
    // through the injected keys seam when given, otherwise directly
    // through the terminal gateway (JS `hc keys` after resume).
    for k in &spec.post_resume_keys {
        match &ctx.send_keys {
            Some(keys) => keys(term, k),
            None => {
                let _ = ctx.terminal_io.send_keys(term, k);
            }
        }
    }
}

/// JS `healMember(o, ctx)`: safe single-seat self-heal revive.
/// Returns `Err` only for the test-guard throw (`assertWritableRoot`
/// runs before the JS try block); every other JS early-return maps
/// to an [`HealOutcome`]. The revive lock is released and the omp
/// guard restored on every path (JS `finally`).
pub fn heal_member(obs: &ReviveMemberObs, ctx: &HealContext) -> Result<HealOutcome, CoreRpcError> {
    let env = ctx.env_map();
    crate::test_guard::assert_writable_root_with_env(&ctx.root, "revive", &env)?;
    let role = obs.role().to_string();
    if !ctx.ignore_hold && roster::is_member_paused(Some(&ctx.root), &obs.member) {
        return Ok(HealOutcome {
            ok: false,
            reason: "paused".to_string(),
            detail: format!("成员 {role} 处于暂停监控态（roster ⏸ 或 work/status/{role}.hold）"),
            term: None,
        });
    }
    let lifecycle_before = ctx.lifecycle_state(&role, &obs.g.labels);
    if lifecycle_before.as_deref() == Some("rotating") && !ctx.allow_rotating_retry {
        return Ok(HealOutcome {
            ok: false,
            reason: "rotating".to_string(),
            detail: "当前处于 rotating 新生中，禁止重启/恢复席位（待新会话 --complete 解标，或按 D-014 分级介入规则处理）".to_string(),
            term: None,
        });
    }
    let keep_lifecycle = lifecycle_before.as_deref() == Some("rotating_blocked")
        || (lifecycle_before.as_deref() == Some("rotating") && ctx.allow_rotating_retry);
    let mut lock = if ctx.skip_lock {
        ReviveLock {
            acquired: true,
            holder_pid: None,
            lock_dir: None,
            owner_file: None,
            pid: std::process::id() as i64,
            token: None,
            start_time: None,
            released: true,
        }
    } else {
        acquire_revive_lock(Some(&ctx.root), Some(&role), 180_000)
    };
    if !lock.acquired {
        return Ok(HealOutcome {
            ok: false,
            reason: "locked".to_string(),
            detail: format!(
                "另一进程（pid={}）正在复活 {role}，跳过并发重拉",
                lock.holder_pid
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "?".to_string())
            ),
            term: None,
        });
    }
    let mut omp = OmpGuard {
        snapshot: None,
        enabled: false,
        path: None,
        home: None,
    };
    let outcome = heal_member_inner(
        obs,
        ctx,
        &env,
        &lifecycle_before,
        keep_lifecycle,
        &mut lock,
        &mut omp,
    );
    omp.restore(ctx, &role);
    lock.release();
    Ok(outcome)
}

fn heal_member_inner(
    obs: &ReviveMemberObs,
    ctx: &HealContext,
    env: &HashMap<String, String>,
    lifecycle_before: &Option<String>,
    keep_lifecycle: bool,
    lock: &mut ReviveLock,
    omp: &mut OmpGuard,
) -> HealOutcome {
    let role = obs.role().to_string();
    if let Some(own_term) = obs.hc_term().filter(|t| !t.is_empty())
        && let Some(out) = own_pane_guard_outcome(probe_fresh_own_pane(ctx, own_term), &role, own_term, ctx)
    {
        return out;
    }
    let engine = obs.engine().map(str::to_string);
    let native_id = obs.native_id().map(str::to_string);
    let persisted = resolve_persisted_seat_env(obs, ctx);
    // Effective roster for the disable-native probe.
    let effective_roster: Option<Roster> = ctx.roster.clone().or_else(|| {
        let p = ctx.root.join("ledger").join("roster.md");
        std::fs::read_to_string(p).ok().map(|text| {
            roster::parse_roster_content_with_env(
                &text,
                &roster::ParseRosterOptions {
                    include_human: true,
                    home_dir: Some(ctx.home_resolved(env)),
                    ..Default::default()
                },
                env,
            )
        })
    });
    let disable_native = has_enabled_subcli_for_member(
        effective_roster.as_ref(),
        if !obs.member.name.is_empty() {
            &obs.member.name
        } else {
            &role
        },
    );
    let mut base_tokens = resume_argv_tokens(
        engine.as_deref(),
        native_id.as_deref(),
        ctx.full_access,
        disable_native,
    );
    let raw_base_argv = resume_argv(
        engine.as_deref(),
        native_id.as_deref(),
        ctx.full_access,
        disable_native,
    );
    let iso_obs = IsolatedObs {
        engine: engine.clone(),
        native_id: native_id.clone(),
        labels: obs.g.labels.clone(),
        // C1475 §1.5: pass the real terminal argv — the isolated
        // resolver scans `argv + fg_argv` for `run-session.sh`,
        // and an empty argv hid scripts only present on the main
        // process line.
        argv: obs.g.argv.join(" "),
        fg_argv: obs.g.fg_argv.join(" "),
    };
    let mut iso = resolve_isolated_revive_command(&iso_obs, raw_base_argv, persisted.as_ref());
    let host_home_for_env = ctx.home_resolved(env);
    let zero_copy = seat_env::resolve_seat_account_home(&seat_env::ResolveSeatAccountHomeParams {
        engine: engine.clone(),
        labels: obs.g.labels.clone(),
        proc_config_dir: None,
        persisted_seat_env: persisted.clone(),
        isolated: iso.isolated,
        host_home: Some(host_home_for_env.clone()),
    });
    if let Some(dir) = &zero_copy
        && !Path::new(dir).exists()
    {
        let detail = format!("席位账号目录 {dir} 不存在，禁止回退宿主原生环境，停止复活");
        ctx.log(&format!("{role} 账号目录缺失（拒绝复活）"), &detail);
        return HealOutcome {
            ok: false,
            reason: "account_home_missing".into(),
            detail,
            term: None,
        };
    }
    if let Some(dir) = &zero_copy
        && engine.as_deref() == Some("codex")
    {
        let pm = check_codex_provider_mismatch(
            engine.as_deref(),
            native_id.as_deref(),
            dir,
            &host_home_for_env,
        );
        if !pm.ok {
            let detail = pm.detail.unwrap_or_default();
            ctx.log(&format!("{role} Codex 供应商不一致（拒绝复活）"), &detail);
            return HealOutcome {
                ok: false,
                reason: "provider_mismatch".into(),
                detail,
                term: None,
            };
        }
    }
    let api_dedicated = is_api_dedicated_account_home(zero_copy.as_deref());
    let claude_iso_dir: Option<PathBuf> = match &iso.instance_dir {
        Some(dir) => {
            let cand = PathBuf::from(dir).join("claude");
            if cand.exists() {
                Some(cand)
            } else {
                Some(PathBuf::from(dir))
            }
        }
        None => zero_copy.as_deref().map(PathBuf::from),
    };
    let agy_home_label = obs
        .g
        .labels
        .get("codinghub.agy_home")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| {
            if engine.as_deref() == Some("agy") && !iso.isolated {
                persisted.as_ref().and_then(|p| p.account_home.clone())
            } else {
                None
            }
        });
    let home_probe = obs
        .member
        .home
        .clone()
        .filter(|h| !h.is_empty() && h != "—");
    let mut restored_labels: BTreeMap<String, String> = BTreeMap::new();
    if let Some(v) = &agy_home_label {
        restored_labels.insert("codinghub.agy_home".to_string(), v.clone());
    }
    if iso.isolated
        && let Some(dir) = &iso.instance_dir
    {
        restored_labels.insert("agent_panel.instance_dir".to_string(), dir.clone());
    }
    if let Some(dir) = &zero_copy {
        restored_labels.insert("agent_panel.account_home".to_string(), dir.clone());
    }
    let native_probe = revive_probe::build_native_probe(
        engine.as_deref(),
        env,
        obs.g.fg_pid.or(obs.g.pid),
        zero_copy.as_deref(),
        claude_iso_dir.clone(),
        agy_home_label.clone(),
        home_probe.clone(),
        &host_home_for_env,
        &ctx.proc_root,
    );
    let has_scoped_native = (engine.as_deref() == Some("codex")
        && zero_copy.as_ref().is_some_and(|dir| {
            find_codex_rollout_in_dir(
                &Path::new(dir).join("sessions"),
                native_id.as_deref().unwrap_or(""),
            )
            .is_some()
        }))
        || ctx.native_file(engine.as_deref(), native_id.as_deref(), &native_probe);
    let mut cold_start_old_id: Option<String> = None;
    if !iso.isolated && !has_scoped_native {
        match revive_probe::classify_missing_native_session(
            &ctx.root, &role, engine.as_deref(), native_id.as_deref(), &native_probe,
        ) {
            MissingNativeDisposition::Broken { reason, detail } => {
                return HealOutcome { ok: false, reason: reason.into(), detail, term: None };
            }
            MissingNativeDisposition::ColdStartZeroTurn { old_native_id } => {
                ctx.log(&format!("{role} 0-turn 冷启动"), &format!("旧 native_id={old_native_id} 无 transcript 且无 promptedAt，剥离 resume 参数同终端重拉"));
                if let Some(tokens) = &base_tokens {
                    let stripped = revive_probe::strip_resume_args_for_cold_start(tokens, &old_native_id);
                    iso.cmd = Some(format_resume_tokens(&stripped));
                    base_tokens = Some(stripped);
                }
                cold_start_old_id = Some(old_native_id);
            }
        }
    }
    if ctx.native_alive(engine.as_deref(), native_id.as_deref(), &native_probe) {
        return HealOutcome {
            ok: false,
            reason: "survivor".into(),
            detail:
                "不自动重拉（防双进程分叉）——人工收编（initializer 入职）或杀后由下个 tick 复活"
                    .into(),
            term: None,
        };
    }
    if iso.isolated
        && let Some(script) = &iso.script_path
    {
        let sync = sync_run_session_disable_flags(engine.as_deref(), script, disable_native);
        if !sync.ok {
            ctx.log(
                &format!("{role} 隔离脚本同步硬关参数失败"),
                sync.reason.as_deref().unwrap_or("未知错误"),
            );
        }
    }
    let cwd_string: String = home_probe
        .clone()
        .or_else(|| {
            ctx.native_cwd_resolve_with_probe(engine.as_deref(), native_id.as_deref(), &native_probe)
        })
        .unwrap_or_else(|| ctx.root.to_string_lossy().to_string());
    let cwd_path = PathBuf::from(&cwd_string);

    let mut runtime_res: Option<RuntimeOverride> = if api_dedicated {
        None
    } else {
        obs.resume_runtime
            .clone()
            .or_else(|| ctx.resume_runtime.clone())
    };
    if !iso.isolated && !api_dedicated && runtime_res.is_none() {
        let screen_text = if !obs.g.error && obs.g.state.as_deref() == Some("live") {
            crate::seat_runtime::read_terminal_screen_text(
                obs.hc_term(),
                Some(ctx.terminal_io.as_ref()),
            )
        } else {
            String::new()
        };
        let probe = ReviveRuntimeProbe {
            native_id: native_id.clone(),
            fg_argv: obs.g.fg_argv.clone(),
            fg_pid: obs.g.fg_pid,
            term_pid: obs.g.pid,
            cwd: Some(cwd_string.clone()),
            home: agy_home_label.clone().or_else(|| home_probe.clone()),
            config_dir: claude_iso_dir.clone(),
            jsonl_path: None,
            screen_text,
            proc_root: ctx.proc_root.clone(),
        };
        runtime_res = Some(ctx.resolve_runtime(engine.as_deref().unwrap_or(""), &probe, env));
    }
    if !iso.isolated
        && !api_dedicated
        && let Some(runtime) = &runtime_res
    {
        if !runtime.extra_args.is_empty() {
            if let Some(tokens) = &base_tokens
                && !tokens.is_empty()
            {
                let merged = codinghub_engines::apply_resume_runtime_to_tokens(
                    engine.as_deref().unwrap_or(""),
                    tokens,
                    &runtime.to_engines_result(engine.as_deref().unwrap_or("")),
                );
                iso.cmd = Some(format_resume_tokens(&merged));
            }
            ctx.log(
                &format!("{role} 续接保留模型/档位"),
                &format!(
                    "{} {}",
                    engine.as_deref().unwrap_or(""),
                    runtime.extra_args.join(" ")
                ),
            );
        } else {
            ctx.log(
                &format!("{role} 续接未追加模型/档位（按原样）"),
                runtime.reason.as_deref().unwrap_or("unreadable"),
            );
        }
    } else if !iso.isolated && api_dedicated {
        ctx.log(
            &format!("{role} API 专用副本续接（省略模型/档位）"),
            zero_copy.as_deref().unwrap_or(""),
        );
    }
    if !iso.isolated && runtime_res.as_ref().is_some_and(|r| r.preserve_config_yml) {
        // JS: `(!HC_BIN && !ctx.hc) || testableGuard` — the mandatory
        // TerminalIo gateway is the transport, not an injected hc.
        // `capture_omp_snapshot.is_some()` now means caller-injected
        // (the default context leaves it `None`).
        omp.enabled = omp_guard_enabled(
            ctx.omp_config_guard,
            ctx.capture_omp_snapshot.is_some(),
            env.contains_key("HC_BIN"),
            ctx.has_injected_hc(),
        );
        omp.path = runtime_res.as_ref().and_then(|r| r.omp_config_path.clone());
        omp.home = agy_home_label.clone().or_else(|| home_probe.clone());
    }
    let mut pane_wrapped = false;
    if !iso.isolated
        && engine.as_deref() == Some("codex")
        && let Some(cmd) = &iso.cmd
    {
        let launcher = match &ctx.pane_launcher_resolver {
            Some(f) => f("codex"),
            None => default_pane_launcher("codex", &ctx.root, &host_home_for_env),
        };
        if launcher.is_some() {
            pane_wrapped = true;
        }
        let wrapped = wrap_pane_launch_command(engine.as_deref(), cmd, launcher.as_deref());
        iso.cmd = Some(wrapped);
    }
    let Some(mut argv2) = iso.cmd.clone() else {
        return HealOutcome {
            ok: false,
            reason: "bad_engine".into(),
            detail: format!("不支持的引擎: {}", engine.as_deref().unwrap_or("null")),
            term: None,
        };
    };
    if engine.as_deref() == Some("agy") && !iso.isolated {
        let host_home = ctx.home_resolved(env);
        let same_host = |p: &str| same_home_dir(Path::new(p), &host_home);
        let mut use_host_default = match &agy_home_label {
            None => true,
            Some(label) => same_host(label),
        };
        if agy_home_label.is_none()
            && let Some(pointer) = read_agy_default_home(None, &host_home, env)
            && !same_home_dir(&pointer, &host_home)
        {
            use_host_default = false;
        }
        if use_host_default {
            let _ = maybe_clear_stale_agy_keyring_cache(
                Some(&host_home),
                ctx.probe_keyring_locked.as_ref(),
                Some(&|e: &str, d: &str| ctx.log(e, d)),
            );
        }
    }
    if engine.as_deref() == Some("claude") {
        argv2 = if iso.isolated {
            prefix_claude_no_suggestion_command(&argv2)
        } else {
            wrap_claude_no_suggestion_command(&argv2)
        };
        if !iso.isolated {
            argv2 = apply_host_account_environment(
                &argv2,
                engine.as_deref(),
                &host_home_for_env,
                ctx.shims_dir.as_deref(),
                env,
                Some(&ctx.root),
            );
        }
    } else if engine.as_deref() == Some("agy") && !iso.isolated {
        argv2 = match &agy_home_label {
            Some(label) => rebuild_agy_launch_command(&argv2, Some(label), &host_home_for_env),
            None => apply_host_account_environment(
                &argv2,
                engine.as_deref(),
                &host_home_for_env,
                ctx.shims_dir.as_deref(),
                env,
                Some(&ctx.root),
            ),
        };
    } else if !iso.isolated {
        argv2 = apply_host_account_environment(
            &argv2,
            engine.as_deref(),
            &host_home_for_env,
            ctx.shims_dir.as_deref(),
            env,
            Some(&ctx.root),
        );
    }
    if !iso.isolated
        && let Some(dir) = &zero_copy
        && let Some(cfg_var) = engine.as_deref().and_then(seat_env::engine_config_dir_env)
    {
        {
            let bypass = format!(
                "{}_SHIM_BYPASS",
                cfg_var.trim_end_matches("_HOME").trim_end_matches("_DIR")
            );
            let bypass = match engine.as_deref() {
                Some("claude") => "CLAUDE_SHIM_BYPASS".to_string(),
                Some("codex") => "CODEX_SHIM_BYPASS".to_string(),
                Some("kimi") => "KIMI_SHIM_BYPASS".to_string(),
                Some("grok") => "GROK_SHIM_BYPASS".to_string(),
                _ => bypass,
            };
            argv2 = format!(
                "env {cfg_var}={} {bypass}=1 {argv2}",
                shell_single_quote(dir)
            );
        }
    }
    let pane_env = pane_env_prefix(engine.as_deref());
    if !pane_env.is_empty() {
        argv2 = format!("{pane_env} {argv2}");
    }
    // T855 (I-562): ensure ~/.local/bin is in PATH and use `exec env` in bare
    // shells when safe (handles leading KEY=VAL env assignments without bash
    // `exec: KEY=VAL: not found` errors).
    let trimmed_cmd = argv2.trim_start();
    if !trimmed_cmd.starts_with("export PATH=") && !trimmed_cmd.starts_with("exec ") {
        let mut in_sq = false;
        let mut in_dq = false;
        let mut esc = false;
        let mut has_shell_op = false;
        for ch in trimmed_cmd.chars() {
            if esc {
                esc = false;
                continue;
            }
            match ch {
                '\\' if !in_sq => esc = true,
                '\'' if !in_dq => in_sq = !in_sq,
                '"' if !in_sq => in_dq = !in_dq,
                ';' | '|' | '&' | '(' | ')' if !in_sq && !in_dq => {
                    has_shell_op = true;
                    break;
                }
                _ => {}
            }
        }
        let first_tok = trimmed_cmd.split_whitespace().next().unwrap_or("");
        let is_builtin = matches!(first_tok, "unset" | "export" | "cd" | "source" | ".");
        argv2 = if !has_shell_op && !is_builtin {
            format!("export PATH=\"$HOME/.local/bin:$PATH\"; exec env {trimmed_cmd}")
        } else {
            format!("export PATH=\"$HOME/.local/bin:$PATH\"; {trimmed_cmd}")
        };
    }
    // Mail inject (JS: explicit ctx.mailInject wins; auto-assembly
    // only for non-isolated host launches without an injected hc).
    let mut mail_plan: Option<codinghub_engines::MailInjectPlan> = ctx.mail_inject.clone();
    if mail_plan.is_none()
        && !iso.isolated
        && !env.contains_key("HC_BIN")
        && ctx.enable_mail_inject != Some(false)
        && !ctx.has_injected_hc()
        && let Some(eng) = engine.as_deref()
    {
        mail_plan = codinghub_engines::assemble_mail_channel_inject(
            eng,
            "revive",
            &codinghub_engines::MailInjectOptions {
                seat_key: Some(role.clone()),
                project_root: Some(ctx.root.clone()),
                cwd: Some(cwd_path.clone()),
                pane_wrapped,
                ..Default::default()
            },
        )
        .inspect_err(|e| {
            ctx.log(
                &format!("{role} 邮局通道注入失败（降级继续）"),
                &slice_chars(&e.to_string(), 200),
            );
        })
        .ok();
    }
    if let Some(plan) = &mail_plan {
        match materialize_mail_inject_files(&plan.files, &cwd_path) {
            Ok(written) => {
                if !written.is_empty() {
                    let names: Vec<String> = written
                        .iter()
                        .map(|p| p.to_string_lossy().to_string())
                        .collect();
                    ctx.log(
                        &format!("{role} 邮局注入文件落盘"),
                        &format!("{} 个：{}", written.len(), names.join(", ")),
                    );
                }
                argv2 = match &ctx.mail_inject_transform {
                    Some(t) => t(&argv2, plan),
                    None => apply_mail_inject_to_command(&argv2, plan),
                };
            }
            Err(e) => {
                ctx.log(
                    &format!("{role} 邮局通道注入失败（降级继续）"),
                    &slice_chars(&e, 200),
                );
            }
        }
    }
    let subagent_env_keys = claude_subagent_model_env_keys(env);
    if !subagent_env_keys.is_empty() { argv2 = apply_claude_subagent_model_env_cleanup(&argv2, &subagent_env_keys); }
    let agy_watch_prompt = (!iso.isolated && engine.as_deref() == Some("agy"))
        .then(|| mail_plan.as_ref().and_then(|p| codinghub_engines::mail_inject::build_agy_watch_restart_prompt(&p.env)))
        .flatten();

    // Label inheritance sources (JS 源0/1/3).
    let mut inherit: Option<BTreeMap<String, String>> = if let Some(space) = obs
        .member
        .space
        .as_ref()
        .filter(|s| !s.is_empty() && *s != "—")
    {
        let mut m = BTreeMap::new();
        m.insert("herdr.space".to_string(), space.clone());
        m.insert(
            "ovis.workspace".to_string(),
            ctx.root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        );
        m.insert(
            "herdr.tab".to_string(),
            format!("ovis-{}", traits::random_hex(32)),
        );
        m.insert("ovis.tab".to_string(), role.clone());
        Some(m)
    } else if obs.g.labels.contains_key("ovis.workspace") || obs.g.labels.contains_key("ovis.tab") {
        Some(obs.g.labels.clone())
    } else {
        None
    };
    let terminals = ctx.list_corpses(&ctx.root);
    let mut corpse_addr: Option<String> = None;
    let mut corpse_name: Option<String> = None;
    let mut corpse_labels: Option<BTreeMap<String, String>> = None;
    {
        let other_terms: HashSet<String> = ctx
            .members
            .iter()
            .filter(|m| m.role != role)
            .map(|m| m.hc_term.clone().unwrap_or_default())
            .collect();
        let used: HashSet<String> = ctx.used_corpses.lock().expect("usedCorpses").clone();
        let get_detail = |addr: &str| -> Option<CorpseTerminalDetail> {
            ctx.get_terminal(&ctx.root, addr)
                .map(|g| CorpseTerminalDetail {
                    error: g.error,
                    fg_argv: g.fg_argv.join(" "),
                    labels: g.labels.clone(),
                })
        };
        if let Some(picked) = select_owned_corpse_shell(
            &terminals,
            Some(&role),
            obs.hc_term(),
            Some(&cwd_string),
            &other_terms,
            &used,
            &get_detail,
        ) {
            corpse_addr = picked.terminal.address.clone();
            corpse_name = picked.terminal.name.clone();
            if !picked.labels.is_empty() {
                corpse_labels = Some(picked.labels.clone());
            }
        }
    }
    if inherit.is_none()
        && let Some(labels) = &corpse_labels
    {
        inherit = Some(labels.clone());
    }
    if inherit.is_none() {
        for t in &terminals {
            if t.cwd.as_deref() != Some(&cwd_string) {
                continue;
            }
            let Some(addr) = t.address.as_deref().or(t.name.as_deref()) else {
                continue;
            };
            let Some(g) = ctx.get_terminal(&ctx.root, addr) else {
                continue;
            };
            if let Some(space) = g.labels.get("herdr.space") {
                let mut m = BTreeMap::new();
                m.insert("herdr.space".to_string(), space.clone());
                m.insert(
                    "ovis.workspace".to_string(),
                    g.labels.get("ovis.workspace").cloned().unwrap_or_else(|| {
                        ctx.root
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    }),
                );
                m.insert(
                    "herdr.tab".to_string(),
                    format!("ovis-{}", traits::random_hex(32)),
                );
                m.insert("ovis.tab".to_string(), role.clone());
                inherit = Some(m);
                break;
            }
        }
    }

    let assert_lifecycle = |ctx: &HealContext, term: &str| {
        if keep_lifecycle && let Some(state) = lifecycle_before {
            let _ = ctx.set_label(term, "codinghub.lifecycle", state);
        }
    };

    // Corpse-shell reuse first (inTurn re-check against races).
    if let Some(corpse_addr) = corpse_addr.clone() {
        ctx.used_corpses
            .lock()
            .expect("usedCorpses")
            .insert(corpse_addr.clone());
        let g3 = ctx.get_terminal(&ctx.root, &corpse_addr);
        let is_own_corpse = obs
            .hc_term()
            .is_some_and(|t| t == corpse_addr.as_str() || corpse_name.as_deref() == Some(t));
        match inspect_obs_agent_state(g3.as_ref(), &corpse_addr, &ctx.proc_root) {
            c3 if is_own_corpse
                && matches!(c3, PaneAgentCheck::LiveAgent(_) | PaneAgentCheck::Uncertain(_)) =>
            {
                if let Some(out) = own_pane_guard_outcome(c3, &role, &corpse_addr, ctx) {
                    return out;
                }
            }
            PaneAgentCheck::LiveAgent(err) | PaneAgentCheck::Uncertain(err) => {
                ctx.log(&format!("{role} 壳复用放弃"), &err);
            }
            PaneAgentCheck::Dead => {
                ctx.log(
                    &format!("{role} 壳复用放弃"),
                    &format!("窗格 {corpse_addr} 非存活态"),
                );
            }
            PaneAgentCheck::IdleShell => {
            omp.capture(ctx, &role, lock);
            let send = send_shell_command_clean(
                &corpse_addr,
                &argv2,
                ctx.terminal_io.as_ref(),
                &SendShellOptions {
                    shell_pid: g3.as_ref().and_then(|g| g.pid),
                    env: Some(env.clone()),
                    proc_root: Some(ctx.proc_root.clone()),
                    reset_pty: ctx.reset_pty.clone(),
                    send_keys: ctx.send_keys.clone(),
                    require_no_live_agent: ctx.get_terminal.is_none(),
                    ..Default::default()
                },
            );
            if send.status == 0 {
                post_resume_keys(engine.as_deref(), &corpse_addr, ctx);
                let check = verify_engine_startup(&corpse_addr, obs, &native_probe, ctx);
                omp.restore(ctx, &role);
                if check.is_ok() {
                    if let Some(prompt) = &agy_watch_prompt {
                        deliver_agy_watch_prompt(&corpse_addr, &role, &argv2, prompt, obs, &native_probe, ctx, env);
                    }
                    ctx.log(
                        &format!("{role} 壳复用复活"),
                        &format!("hc send → {corpse_addr}：{}", slice_chars(&argv2, 60)),
                    );
                    let actual = corpse_name.clone().unwrap_or_else(|| corpse_addr.clone());
                    if Some(actual.as_str()) != obs.hc_term() {
                        let w = update_roster_hc_term_detailed(&ctx.root, &role, obs.hc_term(), &actual, env, &|e, d| ctx.log(e, d));
                        if w != RosterWriteOutcome::Ok {
                            let cas = w == RosterWriteOutcome::CasConflict;
                            return HealOutcome {
                                ok: false,
                                reason: if cas { "roster_cas_conflict" } else { "roster_rewrite_failed" }.into(),
                                detail: format!("hc send → {corpse_addr}（{actual}）：{}", if cas { "roster CAS 冲突让路，未记已恢复" } else { "roster 回写失败，未记已恢复" }),
                                term: Some(actual),
                            };
                        }
                    }
                    record_seat_runtime_once(ctx, &role, env);
                    assert_lifecycle(ctx, &actual);
                    for (k, v) in &restored_labels {
                        let _ = ctx.set_label(&actual, k, v);
                    }
                    let respawn_nid = if cold_start_old_id.is_some() { Some("?") } else { native_id.as_deref() };
                    if let Some(old_id) = cold_start_old_id.as_deref() {
                        cas_reset_roster_native_id_unknown(&ctx.root, &role, old_id, env);
                    }
                    notify_respawn(ctx, &role);
                    refresh_seat_env_after_respawn(
                        ctx,
                        &role,
                        engine.as_deref(),
                        respawn_nid,
                        &actual,
                        persisted.as_ref(),
                    );
                    return HealOutcome {
                        ok: true,
                        reason: "healed_reuse".into(),
                        detail: format!("{corpse_addr} ({actual})"),
                        term: Some(actual),
                    };
                }
                if let Err(e) = &check && e == BLOCKED_DIR_TRUST_REASON {
                    ctx.log(&format!("{role} 壳复用卡在未信任目录确认"), &format!("{corpse_addr}：{e}"));
                    return HealOutcome {
                        ok: false,
                        reason: BLOCKED_DIR_TRUST_REASON.into(),
                        detail: format!("{role} 卡在未信任目录确认画面：{corpse_addr}"),
                        term: Some(corpse_name.clone().unwrap_or_else(|| corpse_addr.clone())),
                    };
                }
                ctx.log(
                    &format!("{role} 壳复用拉起失败"),
                    check.err().as_deref().unwrap_or(""),
                );
            }
            // C1685: re-check fresh pane state right before stop_terminal; only stop if confirmed IdleShell or Dead.
            if let Some(out) =
                own_pane_guard_outcome(probe_fresh_own_pane(ctx, &corpse_addr), &role, &corpse_addr, ctx)
            {
                return out;
            }
            let _ = ctx.terminal_io.stop_terminal(&corpse_addr);
        }
        }
    }

    // Official model: keep shell + wait ready + send resume line is
    // realized by the terminal gateway's start (new shell, preserved
    // labels) followed by the same clean send.
    let mut orig_for_labels = obs.g.labels.clone();
    for (k, v) in &restored_labels {
        // C1464 §5 (revive.mjs:1199): restored labels **overwrite**
        // the stale terminal labels — the reverse order would
        // resume into an expired account dir.
        orig_for_labels.insert(k.clone(), v.clone());
    }
    // Labels, cwd and keep travel with the shell at creation
    // (JS `hc run --bg --cwd … --keep --label …`), never patched in
    // afterwards.
    let preserved_labels = build_preserved_labels(inherit.as_ref(), &orig_for_labels);

    if !obs.g.error
        && let Some(term) = obs.hc_term().filter(|t| !t.is_empty())
    {
        if let Some(out) = own_pane_guard_outcome(probe_fresh_own_pane(ctx, term), &role, term, ctx) {
            return out;
        }
        let _ = ctx.terminal_io.stop_terminal(term);
    }
    let new_name_initial = if Regex::new(r"(?i)^[a-z][a-z0-9_.-]{0,31}$")
        .map(|re| re.is_match(&role))
        .unwrap_or(false)
    {
        role.clone()
    } else {
        obs.hc_term().unwrap_or("").to_string()
    };
    let mut new_name = new_name_initial;
    let start_once = |ctx: &HealContext, name: &str| -> StartOutcome {
        let req = TerminalStartRequest {
            project_root: ctx.root.clone(),
            role: name.to_string(),
            hc_term: Some(name.to_string()),
            engine: engine.clone(),
            recycle: false,
            cwd: Some(cwd_path.clone()),
            labels: preserved_labels.clone(),
            keep: true,
            ..Default::default()
        };
        match ctx.terminal_io.start_terminal(&req) {
            Ok(outcome) => {
                let addr = outcome
                    .terminal
                    .as_ref()
                    .and_then(|t| t.address.clone().or(Some(t.hc_term.clone())));
                let terminal_name = outcome.terminal.as_ref().and_then(|t| t.name.clone());
                let status = if outcome.exit_code == 0 {
                    0
                } else {
                    outcome.exit_code
                };
                let addr = addr.or_else(|| {
                    serde_json::from_str::<Value>(&outcome.stdout)
                        .ok()
                        .and_then(|v| v.get("address").and_then(Value::as_str).map(str::to_string))
                });
                StartOutcome {
                    status,
                    out: outcome.stdout,
                    err: outcome.stderr,
                    addr,
                    terminal_name,
                }
            }
            Err(e) => StartOutcome {
                status: e.exit_code.max(1),
                out: String::new(),
                err: e.message.clone(),
                addr: None,
                terminal_name: None,
            },
        }
    };
    let mut started = start_once(ctx, &new_name);
    if started.status != 0 && format!("{}{}", started.out, started.err).contains("name_taken") {
        let base = ctx
            .root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let slug: String = base
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
            .collect();
        let slug = if slug.is_empty() {
            "proj".to_string()
        } else {
            slice_chars(&slug, 24)
        };
        new_name = slice_chars(&format!("{slug}-{new_name}"), 32);
        started = start_once(ctx, &new_name);
    }
    let mut ok = started.status == 0;
    let addr_label = started.addr.clone().unwrap_or_else(|| new_name.clone());
    if ok && let Some(addr) = &started.addr {
        ctx.used_corpses
            .lock()
            .expect("usedCorpses")
            .insert(addr.clone());
    }
    let mut shell_pid: Option<i64> = None;
    if ok {
        let mut last_check = PaneAgentCheck::Uncertain(format!("新终端 {addr_label} 等待空闲 shell 超时"));
        for _ in 0..12 {
            let g = ctx.get_terminal(&ctx.root, &addr_label);
            if let Some(g) = &g { shell_pid = g.pid; }
            last_check = inspect_obs_agent_state(g.as_ref(), &addr_label, &ctx.proc_root);
            if matches!(last_check, PaneAgentCheck::IdleShell) { break; }
            ctx.sleep(400);
        }
        if ctx.get_terminal.is_none() && !matches!(last_check, PaneAgentCheck::IdleShell) {
            ok = false;
            let detail = match last_check { PaneAgentCheck::LiveAgent(m) | PaneAgentCheck::Uncertain(m) => m, _ => format!("新终端 {addr_label} 非存活态") };
            ctx.log(&format!("{role} 新终端未就绪，拒绝发送命令"), &detail);
        }
    }
    if ok {
        omp.capture(ctx, &role, lock);
        let send = send_shell_command_clean(
            &addr_label,
            &argv2,
            ctx.terminal_io.as_ref(),
            &SendShellOptions {
                shell_pid,
                env: Some(env.clone()),
                proc_root: Some(ctx.proc_root.clone()),
                reset_pty: ctx.reset_pty.clone(),
                send_keys: ctx.send_keys.clone(),
                require_no_live_agent: ctx.get_terminal.is_none(),
                ..Default::default()
            },
        );
        ok = send.status == 0;
        if !ok {
            ctx.log(
                &format!("{role} 打行失败"),
                &format!(
                    "send → {addr_label} ｜ err: {}",
                    slice_chars(
                        if send.err.is_empty() {
                            &send.out
                        } else {
                            &send.err
                        },
                        100
                    )
                ),
            );
        }
    }
    if ok {
        post_resume_keys(engine.as_deref(), &addr_label, ctx);
    }
    let mut startup_err = String::new();
    if ok {
        match verify_engine_startup(&addr_label, obs, &native_probe, ctx) {
            Ok(()) => {
                omp.restore(ctx, &role);
                if let Some(prompt) = &agy_watch_prompt {
                    deliver_agy_watch_prompt(&addr_label, &role, &argv2, prompt, obs, &native_probe, ctx, env);
                }
            }
            Err(detail) => {
                omp.restore(ctx, &role);
                ok = false;
                startup_err = detail;
            }
        }
    }
    let detail = format!(
        "shell {addr_label} + {}{}",
        slice_chars(&argv2, 60),
        if ok {
            String::new()
        } else {
            format!(
                " ｜ err: {}",
                if !startup_err.is_empty() {
                    startup_err.clone()
                } else {
                    slice_chars(
                        if !started.err.is_empty() {
                            &started.err
                        } else {
                            &started.out
                        },
                        120,
                    )
                }
            )
        }
    );
    ctx.log(
        &format!(
            "{role} {}",
            if ok {
                "自愈复活（官方模型）"
            } else {
                "复活失败"
            }
        ),
        &detail,
    );
    let created_term = started.terminal_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let final_term = created_term.map(str::to_string).unwrap_or_else(|| new_name.clone());
    let mut roster_write = RosterWriteOutcome::Ok;
    let target_term = if ok { Some(final_term.as_str()) } else if startup_err == BLOCKED_DIR_TRUST_REASON { created_term } else { None };
    if let Some(t) = target_term && Some(t) != obs.hc_term() {
        roster_write = update_roster_hc_term_detailed(&ctx.root, &role, obs.hc_term(), t, env, &|e, d| ctx.log(e, d));
    }
    // C1464 §10: a failed roster rewrite is never booked as a
    // successful recovery — the shell may be up, but the mapping
    // the watchdog trusts is stale, so the outcome stays failed.
    if roster_write != RosterWriteOutcome::Ok {
        let cas = roster_write == RosterWriteOutcome::CasConflict;
        if let Some(ct) = created_term && Some(ct) != obs.hc_term() {
            let _ = ctx.terminal_io.stop_terminal(ct);
        } else {
            ctx.log(
                &format!("{role} roster 回写失败且归属不明"),
                &format!("未强停终端（created_term={created_term:?} obs={:?}）", obs.hc_term()),
            );
        }
        return HealOutcome {
            ok: false,
            reason: if cas { "roster_cas_conflict" } else { "roster_rewrite_failed" }.into(),
            detail: format!("{detail}；{}", if cas { "roster CAS 冲突让路，未记已恢复" } else { "roster 回写失败，未记已恢复" }),
            term: Some(final_term),
        };
    }
    if ok {
        record_seat_runtime_once(ctx, &role, env);
        assert_lifecycle(ctx, &final_term);
        let respawn_nid = if cold_start_old_id.is_some() { Some("?") } else { native_id.as_deref() };
        if let Some(old_id) = cold_start_old_id.as_deref() {
            cas_reset_roster_native_id_unknown(&ctx.root, &role, old_id, env);
        }
        notify_respawn(ctx, &role);
        refresh_seat_env_after_respawn(
            ctx,
            &role,
            engine.as_deref(),
            respawn_nid,
            &final_term,
            persisted.as_ref(),
        );
    }
    let out_reason = if ok {
        "healed_new"
    } else if startup_err == BLOCKED_DIR_TRUST_REASON {
        BLOCKED_DIR_TRUST_REASON
    } else {
        "down"
    };
    HealOutcome {
        ok,
        reason: out_reason.into(),
        detail,
        term: Some(final_term),
    }
}

fn cas_reset_roster_native_id_unknown(root: &Path, role: &str, old_id: &str, env: &HashMap<String, String>) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("ledger").join("roster.md")) else { return false };
    let parsed = roster::parse_roster_content_with_env(&text, &roster::ParseRosterOptions::default(), env);
    let matches_old = parsed.members.iter().any(|m| (m.role == role || m.name == role) && m.native_id.as_deref() == Some(old_id));
    if !matches_old { return false; }
    let patch = RosterMemberPatch { native_id: Some("?".into()), ..Default::default() };
    matches!(roster::update_roster_member_with_env(root, role, &patch, |_, _| {}, env), Ok(r) if r.ok)
}

struct StartOutcome {
    status: i32,
    out: String,
    err: String,
    addr: Option<String>,
    terminal_name: Option<String>,
}

fn notify_respawn(ctx: &HealContext, role: &str) {
    let before_ms = traits::now_ms();
    if let Some(hook) = &ctx.on_respawn_notify {
        hook(&ctx.root, role, before_ms);
        return;
    }
    // Default (JS `resetSeatNotificationsAfterRespawn`): reset the
    // seat's unread-notification state so the respawned session
    // re-alerts on queued mail. Session-scoped letters are kept
    // (revive reuses the same native session); mail failures never
    // block the revive.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::rotate::lock::reset_seat_notifications_on_respawn(
            &ctx.root,
            role,
            before_ms,
        )
    }));
}

fn default_pane_launcher(engine: &str, root: &Path, host_home: &Path) -> Option<PathBuf> {
    let spec = seat_env::get_engine_spec(engine)?;
    let launcher = spec.pane_launcher.as_ref()?;
    if launcher.contains("..") {
        return None;
    }
    if launcher.starts_with('/') {
        let p = PathBuf::from(launcher);
        return p.exists().then_some(p);
    }
    // JS `resolvePaneLauncher`: primary = beside the active
    // `engines.json` registry, fallback = the install scripts dir.
    // C1464 §9: install locations are searched before project-local
    // ones (`<root>/scripts` / `<root>` are last-resort fallbacks).
    let mut candidates: Vec<PathBuf> = Vec::new();
    let empty = Path::new("");
    if let Some(registry) = codinghub_engines::resolve_engines_json_path(empty, empty)
        && let Some(dir) = registry.parent()
    {
        candidates.push(dir.join(launcher));
    }
    if let Some(scripts_dir) =
        codinghub_engines::resolve_scripts_dir(None, None, Some(host_home))
    {
        candidates.push(scripts_dir.join(launcher));
    }
    candidates.push(
        host_home
            .join(".local/share/codinghub/scripts")
            .join(launcher),
    );
    candidates.push(root.join("scripts").join(launcher));
    candidates.push(root.join(launcher));
    candidates.into_iter().find(|cand| cand.exists())
}

/// Recycle context (JS `recycleMember` ctx): heal context plus the
/// force switch and core-state getter seams.
#[derive(Clone)]
pub struct RecycleContext {
    /// Heal context reused for the respawn half.
    pub heal: HealContext,
    /// Force past the busy gate (JS `--force`).
    pub force: bool,
    /// Core in-memory seat-state source (required, C1464 §2: replaces
    /// the former default-`None` `core_seat_state_getter` seam).
    pub seat_state_source: Arc<dyn crate::traits::SeatStateSource>,
    /// Core-state timeout override (JS `ctx.coreStateTimeoutMs`).
    pub core_state_timeout_ms: Option<i64>,
}

/// JS `recycleMember(o, ctx)` (async in JS due to the core query;
/// synchronous here with the injected getter): validates the scoped
/// native file, applies the recycle gate unless forced, captures
/// the pre-kill runtime, stops the terminal, then heals the dead
/// observation through [`heal_member`].
pub fn recycle_member(
    obs: &ReviveMemberObs,
    ctx: &RecycleContext,
) -> Result<HealOutcome, CoreRpcError> {
    let heal_ctx = &ctx.heal;
    let env = heal_ctx.env_map();
    crate::test_guard::assert_writable_root_with_env(&heal_ctx.root, "revive", &env)?;
    let role = obs.role().to_string();
    let engine = obs.engine().map(str::to_string);
    let native_id = obs.native_id().map(str::to_string);
    let persisted = resolve_persisted_seat_env(obs, heal_ctx);
    let iso_obs = IsolatedObs {
        engine: engine.clone(),
        native_id: native_id.clone(),
        labels: obs.g.labels.clone(),
        // C1475 §1.5: real argv (see heal_member_inner).
        argv: obs.g.argv.join(" "),
        fg_argv: obs.g.fg_argv.join(" "),
    };
    let iso_probe = resolve_isolated_revive_command(&iso_obs, None, persisted.as_ref());
    let host_home_for_env = heal_ctx.home_resolved(&env);
    let zero_copy = seat_env::resolve_seat_account_home(&seat_env::ResolveSeatAccountHomeParams {
        engine: engine.clone(),
        labels: obs.g.labels.clone(),
        proc_config_dir: None,
        persisted_seat_env: persisted.clone(),
        isolated: iso_probe.isolated,
        host_home: Some(host_home_for_env.clone()),
    });
    if let Some(dir) = &zero_copy
        && !Path::new(dir).exists()
    {
        let detail = format!("席位账号目录 {dir} 不存在，禁止回退宿主原生环境，停止回收复活");
        heal_ctx.log(&format!("{role} 账号目录缺失（拒绝回收）"), &detail);
        return Ok(HealOutcome {
            ok: false,
            reason: "account_home_missing".into(),
            detail,
            term: None,
        });
    }
    if let Some(dir) = &zero_copy
        && engine.as_deref() == Some("codex")
    {
        let pm = check_codex_provider_mismatch(
            engine.as_deref(),
            native_id.as_deref(),
            dir,
            &host_home_for_env,
        );
        if !pm.ok {
            let detail = pm.detail.unwrap_or_default();
            heal_ctx.log(&format!("{role} Codex 供应商不一致（拒绝回收）"), &detail);
            return Ok(HealOutcome {
                ok: false,
                reason: "provider_mismatch".into(),
                detail,
                term: None,
            });
        }
    }
    let api_dedicated = is_api_dedicated_account_home(zero_copy.as_deref());
    let claude_iso_dir: Option<PathBuf> = match &iso_probe.instance_dir {
        Some(dir) => {
            let cand = PathBuf::from(dir).join("claude");
            if cand.exists() {
                Some(cand)
            } else {
                Some(PathBuf::from(dir))
            }
        }
        None => zero_copy.as_deref().map(PathBuf::from),
    };
    let codex_home_probe = if engine.as_deref() == Some("codex") {
        zero_copy.clone()
    } else {
        None
    };
    let kimi_home_probe = if engine.as_deref() == Some("kimi") {
        zero_copy.clone()
    } else {
        None
    };
    let grok_home_probe = if engine.as_deref() == Some("grok") {
        zero_copy.clone()
    } else {
        None
    };
    let agy_home_label = if !iso_probe.isolated && engine.as_deref() == Some("agy") {
        obs.g
            .labels
            .get("codinghub.agy_home")
            .filter(|s| !s.is_empty())
            .cloned()
            .or_else(|| persisted.as_ref().and_then(|p| p.account_home.clone()))
    } else {
        obs.g
            .labels
            .get("codinghub.agy_home")
            .filter(|s| !s.is_empty())
            .cloned()
    };
    let native_probe = NativeProbe {
        claude_config_dir: claude_iso_dir.clone(),
        codex_home: codex_home_probe.clone(),
        kimi_home: kimi_home_probe.clone(),
        grok_home: grok_home_probe.clone(),
        agy_home: agy_home_label.clone(),
        home: obs.member.home.clone(),
        host_home: Some(host_home_for_env.clone()),
        proc_root: heal_ctx.proc_root.clone(),
    };
    let has_scoped = (engine.as_deref() == Some("codex")
        && zero_copy.as_ref().is_some_and(|dir| {
            find_codex_rollout_in_dir(
                &Path::new(dir).join("sessions"),
                native_id.as_deref().unwrap_or(""),
            )
            .is_some()
        }))
        || heal_ctx.native_file(engine.as_deref(), native_id.as_deref(), &native_probe);
    if !has_scoped {
        let nid_disp = native_id.clone().unwrap_or_else(|| "null".to_string());
        return Ok(HealOutcome {
            ok: false,
            reason: "broken".into(),
            detail: format!(
                "roster 原生id {}… 在盘上找不到，拒绝销毁",
                slice_chars(&nid_disp, 8)
            ),
            term: None,
        });
    }
    if !ctx.force {
        let mode = revive_core_state_mode(&env);
        let core_state = if mode == "core" {
            query_core_seat_state_for_revive(
                &obs.member,
                ctx.seat_state_source.as_ref(),
                &heal_ctx.root,
                &env,
                ctx.core_state_timeout_ms,
            )
        } else {
            None
        };
        let legacy = is_member_busy_for_recycle(obs, None, heal_ctx.terminal_io.as_ref());
        let gate = evaluate_recycle_core_gate(core_state.as_ref(), Some(&legacy), mode);
        if !gate.allow {
            return Ok(HealOutcome {
                ok: false,
                reason: "busy".into(),
                detail: format!(
                    "成员不可回收（{}），拒绝对活跃或未知回合强杀；空闲后再回收或加 --force",
                    gate.why
                ),
                term: None,
            });
        }
    }
    let mut saved_labels = if obs.g.labels.is_empty() {
        None
    } else {
        Some(obs.g.labels.clone())
    };
    if agy_home_label.is_some()
        || zero_copy.is_some()
        || (iso_probe.isolated && persisted.as_ref().is_some_and(|p| p.instance_dir.is_some()))
    {
        let map = saved_labels.get_or_insert_with(BTreeMap::new);
        if let Some(label) = &agy_home_label
            && !map.contains_key("codinghub.agy_home")
        {
            map.insert("codinghub.agy_home".to_string(), label.clone());
        }
        if let Some(dir) = &zero_copy {
            map.insert("agent_panel.account_home".to_string(), dir.clone());
        }
        if iso_probe.isolated
            && let Some(p) = &persisted
            && let Some(dir) = &p.instance_dir
            && !map.contains_key("agent_panel.instance_dir")
        {
            map.insert("agent_panel.instance_dir".to_string(), dir.clone());
        }
    }
    let saved_pid = obs.g.fg_pid.or(obs.g.pid);
    let mut resume_runtime: Option<RuntimeOverride> = None;
    if !api_dedicated {
        let pre_kill_screen = if !obs.g.error && obs.g.state.as_deref() == Some("live") {
            crate::seat_runtime::read_terminal_screen_text(
                obs.hc_term(),
                Some(heal_ctx.terminal_io.as_ref()),
            )
        } else {
            String::new()
        };
        let cwd = obs
            .member
            .home
            .clone()
            .filter(|h| !h.is_empty() && h != "—")
            .or_else(|| {
                heal_ctx.native_cwd_resolve_with_probe(
                    engine.as_deref(),
                    native_id.as_deref(),
                    &native_probe,
                )
            })
            .unwrap_or_else(|| heal_ctx.root.to_string_lossy().to_string());
        let probe = ReviveRuntimeProbe {
            native_id: native_id.clone(),
            fg_argv: obs.g.fg_argv.clone(),
            fg_pid: obs.g.fg_pid,
            term_pid: obs.g.pid,
            cwd: Some(cwd),
            home: agy_home_label.clone().or_else(|| obs.member.home.clone()),
            config_dir: claude_iso_dir.clone(),
            jsonl_path: None,
            screen_text: pre_kill_screen,
            proc_root: heal_ctx.proc_root.clone(),
        };
        resume_runtime =
            Some(heal_ctx.resolve_runtime(engine.as_deref().unwrap_or(""), &probe, &env));
    }
    if !obs.g.error {
        heal_ctx.log(
            &format!("{role} 减负回收"),
            &format!(
                "关闭 {}（释放 RSS 后原位 --resume {}…）",
                obs.hc_term().unwrap_or(""),
                slice_chars(native_id.as_deref().unwrap_or("null"), 12)
            ),
        );
        if let Some(term) = obs.hc_term().filter(|t| !t.is_empty()) {
            let _ = heal_ctx.terminal_io.stop_terminal(term);
        }
        if let Some(pid) = saved_pid {
            for _ in 0..10 {
                if !is_pid_alive(pid, &heal_ctx.proc_root) {
                    break;
                }
                heal_ctx.sleep(200);
            }
        }
    }
    let mut dead = obs.clone();
    dead.g.error = true;
    dead.g.state = Some("dead".to_string());
    dead.g.labels = saved_labels.unwrap_or_default();
    dead.resume_runtime = resume_runtime;
    heal_member(&dead, heal_ctx)
}

#[cfg(test)]
mod s4_tests {
    use super::*;
    use codinghub_rpc_types::CoreRpcError;

    struct S4Io;
    impl TerminalIo for S4Io {
        fn list_terminals(&self, _: &Path) -> Result<Vec<crate::traits::TerminalSnapshot>, CoreRpcError> { Ok(vec![]) }
        fn get_terminal(&self, _: &str) -> Result<Option<crate::traits::TerminalSnapshot>, CoreRpcError> { Ok(None) }
        fn read_terminal(&self, _: &str) -> Result<String, CoreRpcError> { Ok(String::new()) }
        fn write_terminal(&self, _: &str, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
        fn start_terminal(&self, _: &crate::traits::TerminalStartRequest) -> Result<crate::traits::TerminalStartOutcome, CoreRpcError> { Ok(Default::default()) }
        fn stop_terminal(&self, _: &str) -> Result<(), CoreRpcError> { Ok(()) }
    }

    #[test]
    fn s4_revive_strips_subagent_model_env_vars() {
        let mut env = HashMap::new();
        env.insert("CLAUDE_CODE_SUBAGENT_MODEL".to_string(), "old".to_string());
        env.insert("CLAUDE_CODE_SUBAGENT_MODEL_HAIKU".to_string(), "h".to_string());
        env.insert("KEEP_ME".to_string(), "1".to_string());
        let keys = claude_subagent_model_env_keys(&env);
        assert_eq!(keys, vec!["CLAUDE_CODE_SUBAGENT_MODEL".to_string(), "CLAUDE_CODE_SUBAGENT_MODEL_HAIKU".to_string()]);
        let cmd = "env -u CLAUDE_CONFIG_DIR CLAUDE_CODE_SUBAGENT_MODEL=old CLAUDE_CODE_SUBAGENT_MODEL_HAIKU='x y' claude --model m";
        let cleaned = apply_claude_subagent_model_env_cleanup(cmd, &keys);
        assert!(!cleaned.contains("CLAUDE_CODE_SUBAGENT_MODEL="));
        assert!(!cleaned.contains("CLAUDE_CODE_SUBAGENT_MODEL_HAIKU='x y'"));
        assert!(cleaned.contains("-u CLAUDE_CODE_SUBAGENT_MODEL"));
        assert!(cleaned.contains("-u CLAUDE_CODE_SUBAGENT_MODEL_HAIKU"));
        let no_env = apply_claude_subagent_model_env_cleanup("CLAUDE_CODE_SUBAGENT_MODEL=old claude", &keys);
        assert!(no_env.starts_with("unset CLAUDE_CODE_SUBAGENT_MODEL CLAUDE_CODE_SUBAGENT_MODEL_HAIKU;"));
        assert!(env.contains_key("KEEP_ME"));
    }

    #[test]
    fn s4_revive_key_node_records_seat_runtime_best_effort() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(root.join("ledger")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(root.join("ledger/roster.md"), "mode: M\n# roster\n\n## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | local | — | |\n| leader | leader | claude | t-leader | sid-r1 | — | — | local | 在岗 | |\n").unwrap();
        let mut env = HashMap::new();
        env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        env.insert("HOME".to_string(), home.to_string_lossy().to_string());
        let mut ctx = HealContext::new(Arc::new(S4Io), true);
        ctx.root = root.clone();
        ctx.env = Some(env.clone());
        ctx.get_terminal = Some(Arc::new(|_| Some(crate::watchdog::TerminalObservation {
            state: Some("live".to_string()), fg_argv: vec!["claude".to_string()], ..Default::default()
        })));
        record_seat_runtime_once(&ctx, "leader", &env);
        let members = crate::seat_runtime::read_seat_runtime_members(&root);
        assert_eq!(members.get("leader").and_then(|m| crate::seat_runtime::member_scalar(&m.native_id)), Some("sid-r1"));
        // failure is swallowed and logged, never propagated
        let logs = Arc::new(Mutex::new(Vec::new()));
        let logs_c = Arc::clone(&logs);
        ctx.root = tmp.path().join("missing-project");
        ctx.on_log = Arc::new(move |e, d| logs_c.lock().unwrap().push(format!("{e}:{d}")));
        record_seat_runtime_once(&ctx, "leader", &env);
        assert!(logs.lock().unwrap().iter().any(|l| l.contains("席位模型补记失败")));
    }
}
