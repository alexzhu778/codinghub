//! 1:1 port of `scripts/seat-runtime.mjs` (Stage 185 T832 M2 block 3).
//!
//! JS → Rust mapping (every JS export):
//!
//! | JS (`seat-runtime.mjs`) | Rust (`seat_runtime`) |
//! |---|---|
//! | `getSeatRuntimePath` | [`get_seat_runtime_path`] |
//! | `readSeatRuntimeMembers` | [`read_seat_runtime_members`] |
//! | `mergeMemberRuntime` | [`merge_member_runtime`] (+ `merge_member_runtime_value`) |
//! | `readTerminalScreenText` | [`read_terminal_screen_text`] |
//! | `pollProjectSeatRuntime` | [`poll_project_seat_runtime`] |
//! | `pollAllProjectsSeatRuntime` | [`poll_all_projects_seat_runtime`] |
//!
//! Internal JS helpers ported: `cleanText`/`cleanScalar` ([`clean_text`]/
//! [`clean_scalar`]), `sanitizeRuntimeEntry` ([`sanitize_runtime_entry`]),
//! `resolveProbeForMember` ([`resolve_probe_for_member`]),
//! `writeSeatRuntimeAtomic` ([`write_seat_runtime_atomic`]).
//!
//! Terminal reads go through the crate's only terminal trait
//! ([`crate::traits::TerminalIo`]) — never a hard-coded `hc` subprocess.
//! The JS `hcGet` observation seam is the injectable
//! `get_terminal` closure in [`PollOptions`] (same pattern as watchdog
//! block 2's `WatchdogDeps::get_observation`); when absent it falls back
//! to [`TerminalIo::list_terminals`]. Runtime resolution
//! (`resolveResumeRuntimeConfig` in JS) defaults to the already-ported
//! `codinghub-engines::resolve_resume_runtime_config` and may be
//! overridden through `PollOptions::resolve_runtime` (JS
//! `opts.resolveRuntimeImpl`). Persistence is the exact
//! `work/runtime/seat-runtime.json` shape (`{updatedAt, members}`,
//! string-or-null scalars) written atomically via tmp-file + rename.

use codinghub_project::roster::{self, Roster, RosterMember};
use codinghub_rpc_types::{SeatRuntimeFile, SeatRuntimeMember};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::traits::{self, TerminalIo};
use crate::watchdog::TerminalObservation;

/// JS `PLACEHOLDER_TOKENS` (`new Set(['—', '-', '–', ''])`); the empty
/// string is handled by the trim check in [`clean_text`].
pub const PLACEHOLDER_TOKENS: &[&str] = &["—", "-", "–", ""];

/// JS `cleanText(raw)`: non-string -> `None`; trimmed empty or a
/// placeholder token -> `None`; else the trimmed text.
pub fn clean_text(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() || PLACEHOLDER_TOKENS.contains(&text) {
        return None;
    }
    Some(text.to_string())
}

/// JS `cleanScalar(raw)` string arm.
pub fn clean_scalar_str(raw: Option<&str>) -> Option<String> {
    clean_text(raw)
}

/// JS `cleanScalar(raw)` over a JSON value: string -> [`clean_text`];
/// finite number -> its JS `String(number)`; anything else -> `None`.
pub fn clean_scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => clean_text(Some(s)),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|f| {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                // JS String(number) switches to exponent notation at
                // extreme magnitudes; Rust's `{}` matches for the
                // ordinary magnitudes seat-runtime values take.
                format!("{f}")
            }
        }),
        _ => None,
    }
}

/// Inner scalar of a [`SeatRuntimeMember`] double-option field.
pub fn member_scalar(field: &Option<Option<String>>) -> Option<&str> {
    field.as_ref().and_then(|v| v.as_deref())
}

/// Build a sanitized member entry from already-cleaned scalars.
pub fn runtime_member(
    model: Option<String>,
    effort: Option<String>,
    read_at: Option<String>,
    native_id: Option<String>,
) -> SeatRuntimeMember {
    SeatRuntimeMember {
        model: Some(model),
        effort: Some(effort),
        read_at: Some(read_at),
        native_id: Some(native_id),
        extra: Default::default(),
    }
}

/// JS `getSeatRuntimePath(projectRoot)`:
/// `join(resolve(String(projectRoot ?? '')), work/runtime/seat-runtime.json)`.
pub fn get_seat_runtime_path(project_root: &Path) -> PathBuf {
    traits::resolve_absolute(project_root)
        .join("work")
        .join("runtime")
        .join("seat-runtime.json")
}

fn with_screen_extra(mut m: SeatRuntimeMember, sm: Option<String>, se: Option<String>) -> SeatRuntimeMember {
    m.extra.shift_remove("screenModel");
    m.extra.shift_remove("screenEffort");
    if let Some(model) = sm {
        if !codinghub_engines::resume_runtime::is_agy_orchestrator_model(&model) && let Some(e) = se {
            m.extra.insert("screenEffort".into(), Value::String(e));
        }
        m.extra.insert("screenModel".into(), Value::String(model));
    }
    m
}

/// JS `sanitizeRuntimeEntry(raw)` over a JSON value: null unless `raw`
/// is a plain object; each of model/effort/readAt/nativeId cleaned via
/// `cleanScalar`.
pub fn sanitize_runtime_entry(raw: &Value) -> Option<SeatRuntimeMember> {
    if !raw.is_object() { return None; }
    if let Some(m) = Some(runtime_member(
        clean_scalar(&raw["model"]),
        clean_scalar(&raw["effort"]),
        clean_scalar(&raw["readAt"]),
        clean_scalar(&raw["nativeId"]),
    )) {
        return Some(with_screen_extra(m, clean_scalar(&raw["screenModel"]), clean_scalar(&raw["screenEffort"])));
    }
    None
}

/// JS `sanitizeRuntimeEntry` over an already-typed entry (re-cleaning is
/// idempotent for sanitized values).
pub fn sanitize_runtime_member(member: &SeatRuntimeMember) -> SeatRuntimeMember {
    with_screen_extra(
        runtime_member(
            clean_scalar_str(member_scalar(&member.model)),
            clean_scalar_str(member_scalar(&member.effort)),
            clean_scalar_str(member_scalar(&member.read_at)),
            clean_scalar_str(member_scalar(&member.native_id)),
        ),
        member.extra.get("screenModel").and_then(clean_scalar),
        member.extra.get("screenEffort").and_then(clean_scalar),
    )
}

/// JS `readSeatRuntimeMembers(projectRoot)`: parse the persisted file's
/// `members` map, sanitizing every entry; missing/corrupt file (or a
/// non-object `members`) yields an empty map. Never errors.
pub fn read_seat_runtime_members(project_root: &Path) -> BTreeMap<String, SeatRuntimeMember> {
    let mut out = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(get_seat_runtime_path(project_root)) else {
        return out;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let members = parsed
        .get("members")
        .filter(|m| m.is_object())
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    if let Value::Object(map) = members {
        for (name, raw) in map {
            if let Some(entry) = sanitize_runtime_entry(&raw) {
                out.insert(name, entry);
            }
        }
    }
    out
}

/// Fresh per-turn runtime scalars (JS `fresh = {model, effort}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FreshRuntime {
    /// Fresh model (string-or-null after cleaning).
    pub model: Option<String>,
    /// Fresh thinking effort (string-or-null after cleaning).
    pub effort: Option<String>,
}

/// JS `mergeMemberRuntime({prev, currentNativeId, fresh, nowIso})`
/// (typed form). Semantics, exactly as JS:
/// - any fresh model/effort -> `readAt = nowIso`, missing item kept from
///   prev only when the native id is unchanged;
/// - all fresh empty + same native id -> prev entry verbatim;
/// - native id changed (or no prev) + all fresh empty -> all null
///   except `nativeId = currentNativeId`.
pub fn merge_member_runtime(
    prev: Option<&SeatRuntimeMember>,
    current_native_id: Option<&str>,
    fresh: Option<&FreshRuntime>,
    now_iso: Option<&str>,
) -> SeatRuntimeMember {
    let current_native = clean_text(current_native_id);
    let prev_entry = prev.map(sanitize_runtime_member);
    let fresh_model = fresh.and_then(|f| clean_text(f.model.as_deref()));
    let fresh_effort = fresh.and_then(|f| clean_text(f.effort.as_deref()));
    let read_at_now = clean_text(now_iso);
    let same_native = prev_entry
        .as_ref()
        .is_some_and(|p| member_scalar(&p.native_id) == current_native.as_deref());

    if fresh_model.is_some() || fresh_effort.is_some() {
        let prev_ref = prev_entry.as_ref();
        let next_model = fresh_model.or_else(|| same_native.then(|| prev_ref.and_then(|p| member_scalar(&p.model).map(str::to_string))).flatten());
        let next_effort = (!next_model.as_deref().is_some_and(codinghub_engines::resume_runtime::is_agy_orchestrator_model))
            .then(|| fresh_effort.or_else(|| same_native.then(|| prev_ref.and_then(|p| member_scalar(&p.effort).map(str::to_string))).flatten())).flatten();
        let out = runtime_member(next_model, next_effort, read_at_now, current_native);
        return if same_native && let Some(p) = prev_ref {
            with_screen_extra(out, p.extra.get("screenModel").and_then(clean_scalar), p.extra.get("screenEffort").and_then(clean_scalar))
        } else { out };
    }
    if same_native {
        return prev_entry.expect("same_native implies prev present");
    }
    runtime_member(None, None, None, current_native)
}

/// JS `mergeMemberRuntime` over raw JSON values (the exact JS input
/// shapes, including numeric scalars accepted by `cleanScalar`).
pub fn merge_member_runtime_value(
    prev: Option<&Value>,
    current_native_id: Option<&Value>,
    fresh: Option<&Value>,
    now_iso: Option<&Value>,
) -> SeatRuntimeMember {
    let prev_entry = prev.and_then(sanitize_runtime_entry);
    let typed_prev = prev_entry;
    let current_native = current_native_id.and_then(clean_scalar);
    let fresh_typed = FreshRuntime {
        model: fresh.and_then(|f| f.get("model")).and_then(clean_scalar),
        effort: fresh.and_then(|f| f.get("effort")).and_then(clean_scalar),
    };
    let now_string;
    let now_ref = match now_iso {
        Some(v) => {
            now_string = clean_scalar(v);
            now_string.as_deref()
        }
        None => None,
    };
    merge_member_runtime(
        typed_prev.as_ref(),
        current_native.as_deref(),
        Some(&fresh_typed),
        now_ref,
    )
}

/// Extract screen text from a raw `hc read --json` payload (JS inner
/// JSON-parse step of `readTerminalScreenText`): a JSON object with a
/// string `text` field yields that text; anything else (plain text,
/// non-string text) is returned unchanged.
pub fn screen_text_from_raw(raw: &str) -> String {
    match serde_json::from_str::<Value>(raw) {
        Ok(v) => match v.get("text") {
            Some(Value::String(s)) => s.clone(),
            _ => raw.to_string(),
        },
        Err(_) => raw.to_string(),
    }
}

/// JS `readTerminalScreenText(term, opts)` with the default `hc`
/// replaced by the injected [`TerminalIo`] (JS `opts.hcImpl`). Empty
/// term, missing gateway, backend error — all yield `""`, exactly like
/// the JS failure-silent contract. Sends nothing to the terminal.
pub fn read_terminal_screen_text(
    term: Option<&str>,
    terminal_io: Option<&dyn TerminalIo>,
) -> String {
    let Some(term) = term.filter(|t| !t.is_empty()) else {
        return String::new();
    };
    let Some(io) = terminal_io else {
        return String::new();
    };
    match io.read_terminal(term) {
        Ok(raw) => screen_text_from_raw(&raw),
        Err(_) => String::new(),
    }
}

/// Resolved runtime config for one live member (JS `resolveImpl(...)`
/// return reduced to the two scalars seat-runtime consumes).
pub type RuntimeResolverFn = Arc<dyn Fn(&str, &SeatRuntimeProbe) -> FreshRuntime + Send + Sync>;

/// Observation provider (JS `hcGetImpl`): terminal id -> observation.
pub type GetTerminalFn = Arc<dyn Fn(&str) -> Option<TerminalObservation> + Send + Sync>;

/// Screen reader override (JS `opts.readScreenImpl`).
pub type ReadScreenFn = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Probe override hook type (JS `opts.probeMember`).
pub type ProbeMemberFn =
    Arc<dyn Fn(&RosterMember, &SeatRuntimeProbe) -> ProbeOverrides + Send + Sync>;

/// Probe override (JS `opts.probeMember`): may replace individual probe
/// fields after the live probe is built; `None` fields keep the probe.
#[derive(Debug, Clone, Default)]
pub struct ProbeOverrides {
    /// Overridden foreground argv.
    pub fg_argv: Option<Vec<String>>,
    /// Overridden foreground pid.
    pub fg_pid: Option<Option<i64>>,
    /// Overridden terminal pid.
    pub term_pid: Option<Option<i64>>,
    /// Overridden cwd.
    pub cwd: Option<Option<String>>,
    /// Overridden home.
    pub home: Option<Option<String>>,
    /// Overridden claude config dir.
    pub config_dir: Option<Option<PathBuf>>,
    /// Overridden jsonl path.
    pub jsonl_path: Option<Option<PathBuf>>,
    /// Overridden screen text.
    pub screen_text: Option<String>,
    /// Overridden proc root.
    pub proc_root: Option<PathBuf>,
}

/// Per-member probe result (JS `resolveProbeForMember` object).
#[derive(Debug, Clone, Default)]
pub struct SeatRuntimeProbe {
    /// Member name.
    pub name: Option<String>,
    /// Member engine.
    pub engine: Option<String>,
    /// Member native session id.
    pub native_id: Option<String>,
    /// Member hc terminal.
    pub hc_term: Option<String>,
    /// Whether the terminal is live.
    pub live: bool,
    /// Foreground argv tokens (`undefined` in JS when not live).
    pub fg_argv: Vec<String>,
    /// Whether `fgArgv` was present at all (JS `!== undefined`).
    pub fg_argv_present: bool,
    /// Foreground pid.
    pub fg_pid: Option<i64>,
    /// Terminal (shell) pid.
    pub term_pid: Option<i64>,
    /// Terminal cwd.
    pub cwd: Option<String>,
    /// Resolved home for runtime extraction.
    pub home: Option<String>,
    /// Resolved claude config dir.
    pub config_dir: Option<PathBuf>,
    /// Session jsonl path (only via probe override in JS).
    pub jsonl_path: Option<PathBuf>,
    /// Read screen text.
    pub screen_text: String,
    /// Proc root override (probeMember seam).
    pub proc_root: Option<PathBuf>,
}

/// Options for [`poll_project_seat_runtime`] (JS `opts`).
#[derive(Clone, Default)]
pub struct PollOptions {
    /// Environment map for the test guard / roster parse / runtime
    /// probe (`None` = process environment snapshot taken per call).
    pub env: Option<BTreeMap<String, String>>,
    /// Home dir for roster tilde expansion (`None` = `$HOME`).
    pub home_dir: Option<PathBuf>,
    /// `/proc` root override (JS `opts.procRoot`, default `"/proc"`).
    pub proc_root: Option<PathBuf>,
    /// Fixed `updatedAt` ISO string for deterministic polls
    /// (JS `opts.now` Date/number/string forms).
    pub now_iso: Option<String>,
    /// Terminal gateway used when no `get_terminal`/`read_screen`
    /// closures are injected.
    pub terminal_io: Option<Arc<dyn TerminalIo>>,
    /// Observation provider (JS `hcGetImpl`/`hcGet`).
    pub get_terminal: Option<GetTerminalFn>,
    /// Screen reader (JS `readScreenImpl`).
    pub read_screen: Option<ReadScreenFn>,
    /// Runtime resolver (`None` = `codinghub-engines` port).
    pub resolve_runtime: Option<RuntimeResolverFn>,
    /// Probe override hook (JS `opts.probeMember`).
    pub probe_member: Option<ProbeMemberFn>,
}

impl PollOptions {
    fn env_map(&self) -> std::collections::HashMap<String, String> {
        match &self.env {
            Some(map) => map.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            None => crate::test_guard::process_env(),
        }
    }

    fn get_terminal(&self, root: &Path, term: &str) -> Option<TerminalObservation> {
        if let Some(get) = &self.get_terminal {
            return get(term);
        }
        let io = self.terminal_io.as_ref()?;
        if let Ok(Some(snap)) = io.get_terminal(term) {
            return Some(crate::watchdog::observation_from_snapshot(Some(&snap)));
        }
        // Fallback observation built from the terminal list (the final
        // assembly injects a full hcGet-backed provider; the list
        // snapshot carries live/state/fgPid/native identity).
        let snapshots = io.list_terminals(root).ok()?;
        let snap = snapshots.iter().find(|s| {
            s.hc_term == term
                || s.address.as_deref() == Some(term)
                || s.name.as_deref() == Some(term)
        })?;
        Some(crate::watchdog::observation_from_snapshot(Some(snap)))
    }

    fn read_screen(&self, term: &str) -> String {
        if let Some(read) = &self.read_screen {
            return read(term);
        }
        read_terminal_screen_text(Some(term), self.terminal_io.as_deref())
    }
}

/// JS `resolveProbeForMember(member, roster, opts, hcGetImpl, readScreenImpl)`.
pub fn resolve_probe_for_member(
    root: &Path,
    member: &RosterMember,
    roster: &Roster,
    opts: &PollOptions,
) -> SeatRuntimeProbe {
    let name = clean_text(Some(&member.name)).or_else(|| clean_text(Some(&member.role)));
    let engine = clean_text(member.engine.as_deref());
    let native_id = clean_text(member.native_id.as_deref());
    let hc_term = clean_text(member.hc_term.as_deref());
    let mut probe = SeatRuntimeProbe {
        name: name.clone(),
        engine: engine.clone(),
        native_id: native_id.clone(),
        hc_term: hc_term.clone(),
        live: false,
        fg_argv: Vec::new(),
        fg_argv_present: false,
        fg_pid: None,
        term_pid: None,
        cwd: None,
        home: None,
        config_dir: None,
        jsonl_path: None,
        screen_text: String::new(),
        proc_root: None,
    };
    // The whole live-probe body is failure-silent in JS (outer catch
    // leaves the empty probe); replicate by construction.
    let info = hc_term.as_deref().and_then(|t| opts.get_terminal(root, t));
    let live = info
        .as_ref()
        .is_some_and(|g| !g.error && g.state.as_deref() == Some("live"));
    probe.live = live;
    let labels: BTreeMap<String, String> = if live {
        info.as_ref().map(|g| g.labels.clone()).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    // First persisted seat-env row matching name, with engine/nativeId
    // strictness when both sides give a value (JS find callback).
    let seat_env = roster.seat_envs.iter().find(|s| {
        if clean_text(Some(&s.name)) != name {
            return false;
        }
        if let Some(eng) = &engine
            && let Some(seng) = clean_text(Some(&s.engine))
            && seng != *eng
        {
            return false;
        }
        if let Some(nid) = &native_id
            && let Some(sn) = clean_text(Some(&s.native_id))
            && sn != *nid
        {
            return false;
        }
        true
    });
    if live {
        let g = info.as_ref().expect("live implies info");
        probe.fg_argv = g.fg_argv.clone();
        probe.fg_argv_present = true;
        probe.fg_pid = g.fg_pid.filter(|p| *p > 0);
        probe.term_pid = g.pid.filter(|p| *p > 0);
        probe.cwd = clean_text(g.cwd.as_deref());
        probe.screen_text = hc_term
            .as_deref()
            .map(|t| opts.read_screen(t))
            .unwrap_or_default();
    }
    let agy_home_label = if engine.as_deref() == Some("agy") {
        labels
            .get("codinghub.agy_home")
            .and_then(|v| clean_text(Some(v)))
    } else {
        None
    };
    probe.home = agy_home_label
        .or_else(|| seat_env.and_then(|s| clean_text(s.account_home.as_deref())))
        .or_else(|| clean_text(member.home.as_deref()));
    let instance_dir = clean_text(labels.get("agent_panel.instance_dir").map(String::as_str))
        .or_else(|| seat_env.and_then(|s| clean_text(s.instance_dir.as_deref())));
    if let (Some(dir), true) = (&instance_dir, engine.as_deref() == Some("claude")) {
        let claude_dir = PathBuf::from(dir).join("claude");
        if claude_dir.exists() {
            probe.config_dir = Some(claude_dir);
        }
    }
    // Test-fixture / caller injection seam (JS opts.probeMember).
    if let Some(hook) = &opts.probe_member {
        let extra = hook(member, &probe);
        if let Some(v) = extra.fg_argv {
            probe.fg_argv = v;
            probe.fg_argv_present = true;
        }
        if let Some(v) = extra.fg_pid {
            probe.fg_pid = v;
        }
        if let Some(v) = extra.term_pid {
            probe.term_pid = v;
        }
        if let Some(v) = extra.cwd {
            probe.cwd = v;
        }
        if let Some(v) = extra.home {
            probe.home = v;
        }
        if let Some(v) = extra.config_dir {
            probe.config_dir = v;
        }
        if let Some(v) = extra.jsonl_path {
            probe.jsonl_path = v;
        }
        if let Some(v) = extra.screen_text {
            probe.screen_text = v;
        }
        if let Some(v) = extra.proc_root {
            probe.proc_root = Some(v);
        }
    }
    probe
}

/// Default runtime resolution through the ported engines crate
/// (JS `resolveResumeRuntimeConfig(engine, {...})` reduced to
/// model/effort). Reads only the probe's fake-or-real proc root paths.
fn default_resolve_runtime(
    root: &Path,
    engine: &str,
    probe: &SeatRuntimeProbe,
    opts: &PollOptions,
) -> FreshRuntime {
    let env: BTreeMap<String, String> = opts.env_map().into_iter().collect();
    let result = codinghub_engines::resolve_resume_runtime_config(
        engine,
        &codinghub_engines::ResumeRuntimeProbe {
            fg_pid: probe.fg_pid.and_then(|p| u32::try_from(p).ok()),
            term_pid: probe.term_pid.and_then(|p| u32::try_from(p).ok()),
            fg_argv: probe.fg_argv.clone(),
            fg_argv_text: if probe.fg_argv_present && probe.fg_argv.is_empty() {
                Some(String::new())
            } else {
                None
            },
            screen_text: Some(probe.screen_text.clone()),
            config_dir: probe.config_dir.clone(),
            home: probe.home.as_deref().map(PathBuf::from),
            proc_root: Some(
                probe
                    .proc_root
                    .clone()
                    .or_else(|| opts.proc_root.clone())
                    .unwrap_or_else(|| PathBuf::from("/proc")),
            ),
            env: Some(env),
            session_id: probe.native_id.clone(),
            cwd: probe.cwd.as_deref().map(PathBuf::from).filter(|p| p.join("work/runtime/seat-runtime.json").exists()).or_else(|| Some(root.to_path_buf())),
            jsonl_path: probe.jsonl_path.clone(),
            read_settings: true,
            ..Default::default()
        },
    );
    FreshRuntime {
        model: result.model,
        effort: result.effort,
    }
}

/// JS `writeSeatRuntimeAtomic(projectRoot, payload)`: same-directory
/// tmp file + rename, content `JSON.stringify(payload, null, 2) + \n`.
pub fn write_seat_runtime_atomic(
    project_root: &Path,
    payload: &SeatRuntimeFile,
) -> Result<PathBuf, String> {
    let target = get_seat_runtime_path(project_root);
    let true_root = traits::resolve_absolute(project_root);
    let dir = target
        .parent()
        .expect("seat-runtime path has parent")
        .to_path_buf();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(
        ".seat-runtime.json.tmp-{}-{}",
        std::process::id(),
        traits::now_ms()
    ));
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(payload).map_err(|e| e.to_string())?
    );
    let write_result = (|| -> Result<(), String> {
        std::fs::write(&tmp, &body).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let _ = true_root;
    write_result.map(|()| target)
}

/// Per-project poll result (JS `pollProjectSeatRuntime` return object).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PollProjectResult {
    /// Whether the poll succeeded.
    pub ok: bool,
    /// Resolved project root (JS keeps `null` only pre-try).
    pub project_root: Option<String>,
    /// Poll timestamp (ISO string).
    pub updated_at: Option<String>,
    /// Number of member entries written.
    pub count: usize,
    /// Whether the members map changed vs the persisted file.
    pub changed: bool,
    /// Per-member runtime entries.
    pub members: BTreeMap<String, SeatRuntimeMember>,
    /// Error message when `ok` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// JS `pollProjectSeatRuntime(projectRoot, opts)`: never errors;
/// failures land in `error` with `ok: false`. A dead terminal is
/// treated as "nothing read" (C626 #5) — previous values and their
/// `readAt` survive; a changed native id voids them.
pub fn poll_project_seat_runtime(project_root: &Path, opts: &PollOptions) -> PollProjectResult {
    let mut result = PollProjectResult::default();
    let run = (|| -> Result<(), String> {
        let root = traits::resolve_absolute(project_root);
        result.project_root = Some(root.to_string_lossy().to_string());
        let env = opts.env_map();
        crate::test_guard::assert_writable_root_with_env(&root, "pollProjectSeatRuntime", &env)
            .map_err(|e| e.to_string())?;
        let roster_path = root.join("ledger").join("roster.md");
        let roster_text = std::fs::read_to_string(&roster_path).map_err(|e| e.to_string())?;
        let home_dir = opts
            .home_dir
            .clone()
            .unwrap_or_else(|| crate::test_guard::home_dir_path(Some(&env)));
        let roster = roster::parse_roster_content_with_env(
            &roster_text,
            &roster::ParseRosterOptions {
                include_human: true,
                require_engine: false,
                home_dir: Some(home_dir),
                ..Default::default()
            },
            &env,
        );
        let now_iso = opts
            .now_iso
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| traits::millis_to_iso(traits::now_ms()));
        result.updated_at = Some(now_iso.clone());

        let prev_members = read_seat_runtime_members(&root);
        let mut next_members: BTreeMap<String, SeatRuntimeMember> = BTreeMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        for member in &roster.members {
            let name = clean_text(Some(&member.name)).or_else(|| clean_text(Some(&member.role)));
            let Some(name) = name.filter(|n| n != "human") else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            let engine = clean_text(member.engine.as_deref());
            let current_native_id = clean_scalar_str(member.native_id.as_deref());
            let (mut fresh, mut live_screen) = (FreshRuntime::default(), None);
            if let Some(engine) = &engine {
                // Probe + resolution failures degrade to an empty read
                // (JS inner try/catch) while the member still merges.
                let probe = resolve_probe_for_member(&root, member, &roster, opts);
                if probe.live {
                    if engine == "agy" && !probe.screen_text.trim().is_empty() {
                        let scr = codinghub_engines::extract_screen_model_effort(engine, &probe.screen_text);
                        live_screen = clean_text(scr.model.as_deref()).map(|m| (m, clean_text(scr.effort.as_deref())));
                    }
                    let raw = match &opts.resolve_runtime {
                        Some(resolve) => resolve(engine, &probe),
                        None => default_resolve_runtime(&root, engine, &probe, opts),
                    };
                    fresh = FreshRuntime {
                        model: clean_text(raw.model.as_deref()),
                        effort: clean_text(raw.effort.as_deref()),
                    };
                }
            }
            let merged = merge_member_runtime(prev_members.get(&name), current_native_id.as_deref(), Some(&fresh), Some(&now_iso));
            let merged = if let Some((sm, se)) = live_screen { with_screen_extra(merged, Some(sm), se) } else { merged };
            next_members.insert(name, merged);
        }
        let payload = SeatRuntimeFile {
            members: next_members
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            updated_at: Some(Some(now_iso.clone())),
            extra: Default::default(),
        };
        let changed: BTreeMap<String, SeatRuntimeMember> = payload
            .members
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let changed = changed != prev_members;
        write_seat_runtime_atomic(&root, &payload)?;
        result.ok = true;
        result.changed = changed;
        result.count = next_members.len();
        result.members = next_members;
        Ok(())
    })();
    if let Err(e) = run {
        result.error = Some(e);
    }
    result
}

/// One project's row inside [`PollAllResult`] (JS `{root, ...result}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PollAllProjectEntry {
    /// Project root directory.
    pub root: String,
    /// Whether this project's poll succeeded.
    pub ok: bool,
    /// Resolved project root echo.
    pub project_root: Option<String>,
    /// Poll timestamp.
    pub updated_at: Option<String>,
    /// Member entry count.
    pub count: usize,
    /// Whether members changed.
    pub changed: bool,
    /// Per-member entries.
    pub members: BTreeMap<String, SeatRuntimeMember>,
    /// Error text when the poll failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// JS `pollAllProjectsSeatRuntime` return object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PollAllResult {
    /// Every polled project ok.
    pub ok: bool,
    /// Any project changed.
    pub changed: bool,
    /// Total member entries across projects.
    pub count: usize,
    /// Per-project rows.
    pub projects: Vec<PollAllProjectEntry>,
    /// Aggregate error when the registry walk itself failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Options for [`poll_all_projects_seat_runtime`] (JS `opts` plus
/// `registryFile`).
#[derive(Clone, Default)]
pub struct PollAllOptions {
    /// Per-project poll options.
    pub poll: PollOptions,
    /// Registry file override (`opts.registryFile`/`registryPath`).
    pub registry_path: Option<PathBuf>,
}

/// JS `pollAllProjectsSeatRuntime(opts)`: every registered project
/// that exists and carries `ledger/roster.md` is polled in isolation;
/// one project's failure never blocks the rest.
pub fn poll_all_projects_seat_runtime(opts: &PollAllOptions) -> PollAllResult {
    let mut project_results: Vec<PollAllProjectEntry> = Vec::new();
    let env = opts.poll.env_map();
    let registry_path = opts
        .registry_path
        .clone()
        .unwrap_or_else(|| roster::get_registry_path_with_env(&env));
    for dir in roster::read_registry_project_dirs(&registry_path) {
        if !dir.exists() || !dir.join("ledger").join("roster.md").exists() {
            continue;
        }
        let r = poll_project_seat_runtime(&dir, &opts.poll);
        project_results.push(PollAllProjectEntry {
            root: dir.to_string_lossy().to_string(),
            ok: r.ok,
            project_root: r.project_root,
            updated_at: r.updated_at,
            count: r.count,
            changed: r.changed,
            members: r.members,
            error: r.error,
        });
    }
    PollAllResult {
        ok: project_results.iter().all(|p| p.ok),
        changed: project_results.iter().any(|p| p.changed),
        count: project_results.iter().map(|p| p.count).sum(),
        projects: project_results,
        error: None,
    }
}
